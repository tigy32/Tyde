#[cfg(target_arch = "wasm32")]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::bridge;
use crate::components;
use crate::dispatch::{dispatch_envelope, reset_inbound_seq_for_host};
use crate::send::{reset_seq_for_host, send_frame};
use crate::state::{
    AppMode, AppState, ConnectionStatus, HeartbeatOutcome, LocalHostId, MobileServiceAuthState,
    MobileShellError, MobileTab, PairedHostConnectionStatus, PairedHostSummary, PairingOffer,
    PairingScreen,
};
use protocol::MobileAccessErrorCode;
use protocol::{FrameKind, HeartbeatPayload};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_arch = "wasm32")]
const BACKGROUND_RECONNECT_AFTER: Duration = Duration::from_secs(15);

thread_local! {
    static SEEN_HOST_LINES: RefCell<HashSet<(LocalHostId, u64)>> =
        RefCell::new(HashSet::new());
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static PAGE_HIDDEN_SINCE_MS: Cell<Option<u64>> = const { Cell::new(None) };
}

#[component]
pub fn App() -> impl IntoView {
    let state = AppState::new();
    crate::components::settings_view::restore_appearance(&state);
    provide_context(state.clone());

    crate::bundle::restore_selection(&state);
    if crate::native::is_native() {
        crate::recovery::begin(&state);
        crate::recovery::observe(&state);
        let recovery_state = state.clone();
        spawn_local(async move {
            restore_native_document(recovery_state).await;
        });
    } else {
        spawn_local(install_event_listeners(state.clone()));
    }
    install_page_visibility_recovery(state.clone());
    install_app_mode_effect(state.clone());
    spawn_boot_pairing_handoff(state.clone());
    spawn_heartbeat_loop(state.clone());

    view! { <AppSurface /> }
}

pub async fn restore_native_document(state: AppState) {
    match crate::recovery::restore(&state).await {
        Ok(()) => {
            state.mobile_shell_error.update(|error| {
                if error
                    .as_ref()
                    .is_some_and(|error| error.code == MobileAccessErrorCode::StoreLoadFailed)
                {
                    *error = None;
                }
            });
            install_event_listeners(state).await;
        }
        Err(error) => crate::recovery::report_restore_failure(&state, error),
    }
}

#[cfg(all(feature = "ui-fixtures", debug_assertions))]
#[component]
pub fn FixtureApp() -> impl IntoView {
    let state = AppState::new();
    crate::fixtures::seed_state(&state);
    if crate::fixtures::fixture_name() == "recovery" {
        crate::fixtures::install_recovery(&state);
    }
    provide_context(state);

    view! { <AppSurface /> }
}

#[component]
pub(crate) fn AppSurface() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    crate::bundle::install(state.clone());
    crate::native::install(state.clone());
    crate::quick_launch::install(state.clone());
    mirror_theme_to_document(state.clone());
    let root = NodeRef::<leptos::html::Div>::new();
    crate::shell::install(root);
    let native_layout = Memo::new(move |previous: Option<&(bool, bool)>| {
        let mode = state.app_mode.get();
        let pairing = matches!(mode, AppMode::Pairing(_));
        let workspace = crate::native::is_native()
            && match mode {
                AppMode::Workspace | AppMode::HostPicker => true,
                AppMode::Pairing(_) => match previous {
                    Some((workspace, true)) => *workspace,
                    _ => state.active_local_host_id.get_untracked().is_some(),
                },
                AppMode::Onboarding => false,
            };
        (workspace, pairing)
    });
    let native_workspace = Memo::new(move |_| native_layout.get().0);
    view! {
        <div
            class="mobile-app tws-shell"
            node_ref=root
            data-theme=move || state.theme.get()
            data-native-host=crate::native::is_native().then_some("")
            data-native-chat-header=move || state.native_chat_header_owner.get().map(|owner| owner.to_string())
            data-native-chat-dock=move || state.native_chat_dock_owner.get().map(|owner| owner.to_string())
            data-native-root-status=move || state.native_root_status_owner.get().map(|owner| owner.to_string())
            data-mobile-fixture={
                #[cfg(all(feature = "ui-fixtures", debug_assertions))]
                { crate::fixtures::fixture_name() }
                #[cfg(not(all(feature = "ui-fixtures", debug_assertions)))]
                { String::new() }
            }
        >
            <header class="shell-empty-header" hidden />
            <footer class="shell-empty-bottom" hidden />
            // Mounted in every app mode so a paste-failed-during-pairing or
            // listener-registration failure stays visible. (Phase C HIGH 4.)
            <components::MobileShellErrorBanner />
            {crate::native::is_native().then(|| view! { <components::NativeAuthRecoverySheet /> })}
            {move || {
                // A Hosts/Back round trip must not dispose component-owned drafts.
                if native_workspace.get() {
                    return view! { <WorkspaceShell /> }.into_any();
                }
                let mode = state.app_mode.get();
                match mode {
                    AppMode::Onboarding => view! { <components::OnboardingView /> }.into_any(),
                    AppMode::Pairing(screen) => view! {
                        <components::PairingFlow screen=screen />
                    }
                    .into_any(),
                    AppMode::Workspace => view! {
                        <WorkspaceShell />
                    }
                    .into_any(),
                    AppMode::HostPicker => view! { <components::PairedHostsPicker /> }.into_any(),
                }
            }}
        </div>
    }
}

#[cfg(target_arch = "wasm32")]
fn install_page_visibility_recovery(state: AppState) {
    if crate::native::is_native() {
        return;
    }
    use wasm_bindgen::{JsCast, closure::Closure};

    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        report_shell_error(
            &state,
            MobileAccessErrorCode::Internal,
            "Failed to install foreground recovery: browser document is unavailable.".to_owned(),
        );
        return;
    };
    let document_for_callback = document.clone();
    let state_for_callback = state.clone();
    let callback = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
        let hidden = js_sys::Reflect::get(document_for_callback.as_ref(), &"hidden".into())
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if hidden {
            page_background();
            return;
        }

        page_foreground(state_for_callback.clone());
    });
    if let Err(error) = document
        .add_event_listener_with_callback("visibilitychange", callback.as_ref().unchecked_ref())
    {
        report_shell_error(
            &state,
            MobileAccessErrorCode::Internal,
            format!("Failed to install foreground recovery: {error:?}"),
        );
        return;
    }
    callback.forget();
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn page_background() {
    PAGE_HIDDEN_SINCE_MS.with(|hidden_since| hidden_since.set(Some(unix_time_ms())));
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn page_background() {}

/// Proves a connected `host`'s transport live before a Shortcut sends on it,
/// through the same probe/invalidate policy as foreground recovery. The
/// Shortcut's target need not be the active host, so it probes on its own.
/// Returns whether a fresh transport was requested; the request is applied
/// by the connection actor, so current status may still describe the old one.
#[cfg(target_arch = "wasm32")]
pub(crate) async fn revalidate_shortcut_host(state: &AppState, host: &LocalHostId) -> bool {
    let background_ms = PAGE_HIDDEN_SINCE_MS
        .with(|hidden_since| hidden_since.get())
        .map_or(0, |hidden_since| {
            unix_time_ms().saturating_sub(hidden_since)
        });
    revalidate_host_transport(
        state,
        host,
        background_ms,
        sleep,
        RevalidationTrigger::Shortcut,
    )
    .await
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn revalidate_shortcut_host(_state: &AppState, _host: &LocalHostId) -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn page_foreground(state: AppState) {
    if let Some(hidden_since) = PAGE_HIDDEN_SINCE_MS.with(|hidden_since| hidden_since.take()) {
        spawn_local(async move {
            recover_after_foreground(&state, unix_time_ms().saturating_sub(hidden_since)).await;
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn page_foreground(_state: AppState) {}

#[cfg(not(target_arch = "wasm32"))]
fn install_page_visibility_recovery(_state: AppState) {}

#[cfg(target_arch = "wasm32")]
async fn recover_after_foreground(state: &AppState, background_ms: u64) {
    recover_after_foreground_with_clock(state, background_ms, sleep).await;
}

#[cfg(target_arch = "wasm32")]
async fn recover_after_foreground_with_clock<F: Future<Output = ()>>(
    state: &AppState,
    background_ms: u64,
    probe_deadline: impl FnOnce(Duration) -> F,
) {
    let Some(host) = state.active_local_host_id.get_untracked() else {
        return;
    };
    revalidate_host_transport(
        state,
        &host,
        background_ms,
        probe_deadline,
        RevalidationTrigger::PageForeground,
    )
    .await;
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RevalidationTrigger {
    /// The visible page resumed; it abandons the probe if it is hidden again
    /// or the user switches hosts meanwhile.
    PageForeground,
    /// A Shortcut is about to send on this host, which must prove live
    /// however briefly the page was suspended.
    Shortcut,
}

#[cfg(target_arch = "wasm32")]
async fn revalidate_host_transport<F: Future<Output = ()>>(
    state: &AppState,
    host: &LocalHostId,
    background_ms: u64,
    probe_deadline: impl FnOnce(Duration) -> F,
    trigger: RevalidationTrigger,
) -> bool {
    let host = host.clone();
    if trigger == RevalidationTrigger::PageForeground
        && background_ms < BACKGROUND_RECONNECT_AFTER.as_millis() as u64
    {
        heartbeat_tick(state).await;
        return false;
    }
    let connected = state.host_connection_status(&host) == ConnectionStatus::Connected;
    // An attempt in flight or in backoff is the Shortcut caller's to await.
    if trigger == RevalidationTrigger::Shortcut && !connected {
        return false;
    }
    if connected && let Some(stream) = state.host_stream_untracked(&host) {
        let now = unix_time_ms();
        let in_flight = state
            .heartbeat_pending_since_by_host
            .with_untracked(|pending| pending.get(&host).copied());
        let expired = in_flight
            .is_some_and(|sent| now.saturating_sub(sent) >= HEARTBEAT_TIMEOUT.as_millis() as u64);
        if !expired {
            // Joining an in-flight probe keeps its timestamp, so the ack that
            // settles it is the one every prober is waiting for.
            let probe_sent_at = in_flight.unwrap_or(now);
            if in_flight.is_none() {
                state.heartbeat_pending_since_by_host.update(|pending| {
                    pending.insert(host.clone(), now);
                });
            }
            let probe_budget = state
                .heartbeat_round_trip_ms_by_host
                .with_untracked(|rtts| {
                    Duration::from_millis(rtts.get(&host).copied().unwrap_or_default())
                        .saturating_mul(4)
                        .clamp(mobile_pairing::RECONNECT_INITIAL, HEARTBEAT_TIMEOUT)
                });
            let deadline = probe_deadline(probe_budget);
            tokio::pin!(deadline);
            let watched = (state.clone(), host.clone());
            let settled = crate::quick_launch::until(move || {
                let (state, host) = &watched;
                state
                    .heartbeat_pending_since_by_host
                    .with(|pending| pending.get(host) != Some(&probe_sent_at))
                    .then_some(())
            });
            let probe = async {
                if in_flight.is_none() {
                    let payload = HeartbeatPayload {
                        client_sent_at_ms: now,
                    };
                    if send_frame(&host, stream.clone(), FrameKind::Heartbeat, &payload)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                settled.await;
            };
            tokio::select! {
                _ = &mut deadline => {},
                () = probe => {},
            }
            let page_abandoned = trigger == RevalidationTrigger::PageForeground
                && (PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.get().is_some())
                    || state.active_local_host_id.get_untracked().as_ref() != Some(&host));
            if page_abandoned || state.host_stream_untracked(&host).as_ref() != Some(&stream) {
                return false;
            }
            let outcome = state.heartbeat_settled_by_host.with_untracked(|settled| {
                settled
                    .get(&host)
                    .filter(|(sent_at, _)| *sent_at == probe_sent_at)
                    .map(|(_, outcome)| *outcome)
            });
            match outcome {
                Some(HeartbeatOutcome::Acknowledged) => return false,
                Some(HeartbeatOutcome::ReplacementRequested) => return true,
                Some(HeartbeatOutcome::SendFailed) | None => {}
            }
        }
    }
    if let Some(pending_since) = state
        .heartbeat_pending_since_by_host
        .with_untracked(|pending| pending.get(&host).copied())
    {
        state.settle_heartbeat(&host, pending_since, HeartbeatOutcome::ReplacementRequested);
    }
    state.heartbeat_round_trip_ms_by_host.update(|round_trips| {
        round_trips.remove(&host);
    });
    let reason = bridge::ConnectionInvalidation::ForegroundResume { background_ms };
    if bridge::invalidate_host_connection(&host, reason).is_err()
        && let Err(error) = bridge::connect_paired_host(&host).await
    {
        log::warn!("foreground recovery could not reconnect host {host}: {error}");
    }
    true
}

fn spawn_heartbeat_loop(state: AppState) {
    spawn_local(async move {
        loop {
            sleep(HEARTBEAT_INTERVAL).await;
            heartbeat_tick(&state).await;
        }
    });
}

async fn heartbeat_tick(state: &AppState) {
    let hosts = state.connection_statuses.with_untracked(|statuses| {
        statuses
            .iter()
            .filter_map(|(host, status)| {
                matches!(status, ConnectionStatus::Connected).then_some(host.clone())
            })
            .collect::<Vec<_>>()
    });

    for host in hosts {
        let now = unix_time_ms();
        let pending_since = state
            .heartbeat_pending_since_by_host
            .with_untracked(|pending| pending.get(&host).copied());
        if let Some(pending_since) = pending_since {
            let elapsed_ms = now.saturating_sub(pending_since);
            if elapsed_ms >= HEARTBEAT_TIMEOUT.as_millis() as u64 {
                state.settle_heartbeat(
                    &host,
                    pending_since,
                    HeartbeatOutcome::ReplacementRequested,
                );
                state.heartbeat_round_trip_ms_by_host.update(|round_trips| {
                    round_trips.remove(&host);
                });
                if let Err(error) = bridge::invalidate_host_connection(
                    &host,
                    bridge::ConnectionInvalidation::HeartbeatTimeout { elapsed_ms },
                ) {
                    log::warn!("heartbeat timeout could not invalidate host {host}: {error}");
                }
            }
            continue;
        }

        let Some(stream) = state.host_stream_untracked(&host) else {
            continue;
        };
        state.heartbeat_pending_since_by_host.update(|pending| {
            pending.insert(host.clone(), now);
        });
        let payload = HeartbeatPayload {
            client_sent_at_ms: now,
        };
        if let Err(error) = send_frame(&host, stream, FrameKind::Heartbeat, &payload).await {
            state.settle_heartbeat(&host, now, HeartbeatOutcome::SendFailed);
            log::warn!("failed to send heartbeat to host {host}: {error}");
        }
    }
}

fn unix_time_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    return js_sys::Date::now().max(0.0) as u64;

    #[cfg(not(target_arch = "wasm32"))]
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn sleep(duration: Duration) {
    tyde_time::sleep(duration).await;
}

#[component]
fn WorkspaceShell() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    view! {
        {move || {
            // No active host yet — show the picker so the user can pick or
            // pair another. The picker also handles the empty-list case.
            let active = state.active_local_host_id.get();
            if active.is_none() {
                return view! { <components::PairedHostsPicker /> }.into_any();
            }
            view! { <ActiveHostShell /> }.into_any()
        }}
    }
}

#[component]
fn ActiveHostShell() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    if crate::native::is_native() {
        return view! { <NativeWorkspace /> }.into_any();
    }
    view! {
        <components::ConnectionBanner />
        <crate::voice::MobileVoiceRuntime />
        // Host-scoped, so a new-chat submission the transport lost stays
        // recoverable wherever the user navigates — it has no agent to live
        // under, and the client will not guess one. Above the content (and so
        // above the composer) it stays reachable with the keyboard open.
        <components::PendingSubmissions />
        <div class="mobile-content">
            {move || {
                let viewing_chat = state.viewing_chat.get();
                if viewing_chat {
                    view! { <components::ChatView /> }.into_any()
                } else {
                    let tab = state.active_tab.get();
                    match tab {
                        MobileTab::Home => view! { <components::HomeView /> }.into_any(),
                        MobileTab::Agents => view! { <components::AgentsView /> }.into_any(),
                        MobileTab::Sessions => view! { <components::SessionsView /> }.into_any(),
                        MobileTab::Settings => view! { <components::SettingsView /> }.into_any(),
                    }
                }
            }}
        </div>
        <Show when=move || !state.viewing_chat.get()>
            <footer class="shell-bottom tws-bottom">
                <components::BottomNav />
            </footer>
        </Show>
        // Outside the content column so the sheet covers the tab dock too: a
        // modal the user can navigate out from underneath is not modal.
        <components::ProjectPicker />
        <components::SessionSettingsSheet />
    }
    .into_any()
}

#[component]
fn RetainedNativePane(tab: MobileTab, children: ChildrenFn) -> impl IntoView {
    let state = expect_context::<AppState>();
    let visited = RwSignal::new(false);
    let visible_state = state.clone();
    let visible = Signal::derive(move || {
        let selected = visible_state.active_tab.get();
        let chat = crate::native::chat_visible(&visible_state);
        let split = crate::native::sidebar_visible(&visible_state);
        visible_state.app_mode.get() == AppMode::Workspace
            && ((selected == tab && !chat) || (tab == MobileTab::Agents && split))
    });
    let target_state = state.clone();
    let target = Signal::derive(move || {
        target_state.back_destination() == Some(crate::state::BackDestination::Root(tab))
    });
    Effect::new(move |_| {
        if visible.get() || target.get() {
            visited.set(true);
        }
    });
    view! {
        <div class="native-pane" data-native-back-destination=move || (target.get() && !visible.get()).then_some("") class:native-back-target=move || target.get() && !visible.get() inert=move || (!visible.get()).then_some("") aria-hidden=move || (!visible.get()).to_string() class:native-agents-pane=tab == MobileTab::Agents hidden=move || !visible.get() && !target.get()
            data-native-shell-active=move || (visible.get() && !crate::native::chat_visible(&state)).then_some("")>
            <Show when=move || visited.get()>{children()}</Show>
        </div>
    }
}

#[component]
fn NativeWorkspace() -> impl IntoView {
    let state = expect_context::<AppState>();
    let chat_visited = RwSignal::new(false);
    let visit_state = state.clone();
    Effect::new(move |_| {
        if visit_state.viewing_chat.get() {
            chat_visited.set(true);
        }
    });
    let split_state = state.clone();
    let visible_state = state.clone();
    view! {
        <div class="native-pane native-workspace-status" hidden=move || matches!(state.app_mode.get(), AppMode::Pairing(_))>
            <components::ConnectionBanner />
            <components::PendingSubmissions />
        </div>
        <crate::voice::MobileVoiceRuntime />
        <div class="mobile-content native-workspace"
            style=move || format!("--native-back-progress:{}", state.native_back_progress.get().unwrap_or(0) as f64 / 1000.0)
            data-native-back-running=move || state.native_back_progress.get().map(|_| "")
            data-native-back-nested={let state = state.clone(); move || (crate::native::chat_visible(&state)
                && matches!(state.back_destination(), Some(crate::state::BackDestination::Chat(_)))).then_some("")}
            class:native-pairing=move || matches!(state.app_mode.get(), AppMode::Pairing(_))
            class:native-split=move || {
            crate::native::sidebar_visible(&split_state)
        }>
            <RetainedNativePane tab=MobileTab::Home><components::HomeView /></RetainedNativePane>
            <RetainedNativePane tab=MobileTab::Agents><components::AgentsView /></RetainedNativePane>
            <RetainedNativePane tab=MobileTab::Sessions><components::SessionsView /></RetainedNativePane>
            <RetainedNativePane tab=MobileTab::Settings><components::SettingsView /></RetainedNativePane>
            <div class="native-pane" hidden=move || !matches!(state.app_mode.get(), AppMode::Pairing(_))
                data-native-shell-active=move || matches!(state.app_mode.get(), AppMode::Pairing(_)).then_some("")>
                {move || match state.app_mode.get() {
                    AppMode::Pairing(screen) => view! { <components::PairingFlow screen=screen /> }.into_any(),
                    _ => ().into_any(),
                }}
            </div>
            <div class="native-pane native-hosts-pane" hidden=move || state.app_mode.get() != AppMode::HostPicker
                data-native-shell-active=move || (state.app_mode.get() == AppMode::HostPicker).then_some("")>
                <Show when=move || state.app_mode.get() == AppMode::HostPicker>
                    <components::PairedHostsPicker />
                </Show>
            </div>
            <div class="native-pane native-chat-pane" data-native-back-destination={let state = state.clone(); move || (state.app_mode.get() == AppMode::HostPicker && matches!(state.back_destination(), Some(crate::state::BackDestination::Chat(_)))).then_some("")} inert={let state = state.clone(); move || (!crate::native::chat_visible(&state)).then_some("")} aria-hidden={let state = state.clone(); move || (!crate::native::chat_visible(&state)).to_string()} class:native-back-target={let state = state.clone(); move || state.app_mode.get() == AppMode::HostPicker && matches!(state.back_destination(), Some(crate::state::BackDestination::Chat(_)))} hidden={let state = state.clone(); move || !crate::native::chat_visible(&state)
                && !(state.app_mode.get() == AppMode::HostPicker && matches!(state.back_destination(), Some(crate::state::BackDestination::Chat(_))))}
                data-native-shell-active=move || crate::native::chat_visible(&visible_state).then_some("")>
                <Show when=move || chat_visited.get()>
                    <For each=move || vec![state.chat_draft_id.get()] key=Clone::clone let:_draft>
                        <components::ChatView />
                    </For>
                </Show>
            </div>
        </div>
        <components::ProjectPicker />
        <components::SessionSettingsSheet />
    }
}

/// Mirrors the theme onto `<html>` so the palette exists on the document
/// element as well as on the app shell.
///
/// The shell cannot cover every pixel: iOS paints the canvas (the root
/// element's background) across the whole window, including the safe-area
/// bands and any strip a mis-measured viewport leaves below the shell. In
/// production the app mounts into the loader's page, which carries no
/// `data-theme`, so a rule on `html` would otherwise resolve `var(--bg-base)`
/// to nothing and leave the loader's own colour showing at the edges.
fn mirror_theme_to_document(state: AppState) {
    Effect::new(move |_| {
        let theme = state.theme.get();
        let Some(root) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.document_element())
        else {
            return;
        };
        let _ = root.set_attribute("data-theme", &theme);
    });
}

/// Keeps `app_mode` aligned with the `paired_hosts` and pairing-flow signals.
/// The pairing flow itself sets `AppMode::Pairing(...)` while it runs; this
/// effect only routes between `Onboarding` and `Workspace` based on whether
/// any paired hosts exist.
fn install_app_mode_effect(state: AppState) {
    Effect::new(move |_| {
        let hosts = state.paired_hosts.get();
        let mode = state.app_mode.get_untracked();
        match mode {
            AppMode::Pairing(_) => {
                // The pairing flow is responsible for transitioning out of
                // pairing; do not interfere.
            }
            AppMode::Onboarding => {
                if !hosts.is_empty() {
                    state.app_mode.set(AppMode::Workspace);
                }
            }
            AppMode::Workspace | AppMode::HostPicker => {
                if hosts.is_empty() {
                    state.app_mode.set(AppMode::Onboarding);
                }
            }
        }
    });
}

/// Completes PWA loader pairing/auth handoffs at boot. A stashed QR is consumed
/// and authoritatively classified here; when OAuth returns with a callback, its
/// one-time handoff is completed before the pairing screen mounts. A failed
/// callback only short-circuits to the `Failed` screen when there is NO pending
/// QR: with a still-valid pending managed QR the `AuthFailed` state rides into
/// the `ServiceAuth` screen instead, where `ServiceAuthCard` renders the
/// sign-in buttons so the user can retry with one tap rather than re-scanning.
/// If Safari lost the sessionStorage QR, the callback is still completed and
/// the signed-in app stays on its normal onboarding/host-picker screen for a
/// fresh scan. Invalid stashed QRs are rejected rather than trusted as loader
/// decisions.
fn spawn_boot_pairing_handoff(state: AppState) {
    state.boot_handoff_complete.set(false);
    let pending_qr_uri = bridge::take_pending_pairing_uri();
    spawn_local(async move {
        let callback_auth = bridge::complete_boot_managed_auth_callback().await;
        match pending_qr_uri {
            Some(qr_uri) => match bridge::classify_pairing_offer(&qr_uri).await {
                Ok(offer) => {
                    let screen = boot_pairing_screen(qr_uri, offer, callback_auth);
                    state.app_mode.set(AppMode::Pairing(screen));
                }
                Err(error) => {
                    // Forged or stale handoff: drop the QR, but still surface the
                    // auth callback outcome exactly as if no QR were pending.
                    log::warn!("ignoring loader pairing handoff: {error}");
                    if let Some(auth) = callback_auth {
                        apply_boot_auth_without_pending(&state, auth);
                    }
                }
            },
            None => {
                if let Some(auth) = callback_auth {
                    apply_boot_auth_without_pending(&state, auth);
                }
            }
        }
        state.boot_handoff_complete.set(true);
    });
}

/// Routes a boot-time pending QR onto its pairing screen. The managed arm keeps
/// whatever terminal auth state the OAuth callback produced — including
/// `AuthFailed` — so the QR is not discarded and `ServiceAuthCard` can offer
/// sign-in/retry for it directly. Direct-pairing and repair offers don't involve
/// Tyggs auth, so the callback state is irrelevant to their screens.
fn boot_pairing_screen(
    qr_uri: String,
    offer: PairingOffer,
    callback_auth: Option<MobileServiceAuthState>,
) -> PairingScreen {
    match offer {
        PairingOffer::ManagedService { host_label } => PairingScreen::ServiceAuth {
            qr_uri,
            host_label,
            auth: callback_auth.unwrap_or(MobileServiceAuthState::Idle),
        },
        PairingOffer::RepairRequired { message } => PairingScreen::RepairRequired { message },
        PairingOffer::SelfHosted { host_label } => {
            PairingScreen::SelfHostedConfirm { qr_uri, host_label }
        }
    }
}

fn apply_boot_auth_without_pending(state: &AppState, auth: MobileServiceAuthState) {
    match auth {
        MobileServiceAuthState::Authenticated { .. } => {
            log::info!("completed Tyggs sign-in; scan a pairing QR to continue");
        }
        MobileServiceAuthState::AuthFailed { message } => {
            state
                .app_mode
                .set(AppMode::Pairing(PairingScreen::Failed { message }));
        }
        auth @ (MobileServiceAuthState::PassRequired { .. }
        | MobileServiceAuthState::ServiceUnavailable { .. }) => {
            state
                .app_mode
                .set(AppMode::Pairing(PairingScreen::ServiceAuthStatus { auth }));
        }
        MobileServiceAuthState::Idle | MobileServiceAuthState::Authenticating => {
            log::warn!("Tyggs OAuth callback did not produce a terminal auth state");
        }
    }
}

pub(crate) fn report_shell_error(state: &AppState, code: MobileAccessErrorCode, message: String) {
    state
        .mobile_shell_error
        .set(Some(MobileShellError { code, message }));
}

async fn install_event_listeners(state: AppState) {
    let state_line = state.clone();
    register_listener(
        &state,
        "host-line",
        bridge::listen_host_line(move |event| handle_host_line_event(&state_line, event)).await,
    );

    let state_disconnected = state.clone();
    register_listener(
        &state,
        "host-disconnected",
        bridge::listen_host_disconnected(move |event| {
            log::info!("host disconnected: {}", event.host_id);
            let host = LocalHostId(event.host_id);
            apply_disconnect(&state_disconnected, &host, None);
        })
        .await,
    );

    let state_error = state.clone();
    register_listener(
        &state,
        "host-error",
        bridge::listen_host_error(move |event| {
            log::error!("host error on {}: {}", event.host_id, event.message);
            apply_host_error(&state_error, LocalHostId(event.host_id), event.message);
        })
        .await,
    );

    let state_paired = state.clone();
    register_listener(
        &state,
        "paired-hosts-changed",
        bridge::listen_paired_hosts_changed(move |event| {
            apply_paired_hosts_list(&state_paired, event.hosts);
        })
        .await,
    );

    let state_status = state.clone();
    register_listener(
        &state,
        "paired-host-connection-status",
        bridge::listen_paired_host_connection_status(move |event| {
            apply_connection_status(
                &state_status,
                event.local_host_id,
                event.status,
                event.connection_instance_id,
            );
        })
        .await,
    );

    let state_shell_error = state.clone();
    register_listener(
        &state,
        "mobile-shell-error",
        bridge::listen_mobile_shell_error(move |error| {
            log::error!("mobile shell error: {:?} {}", error.code, error.message);
            state_shell_error.mobile_shell_error.set(Some(error));
        })
        .await,
    );

    register_listener(
        &state,
        "submission-transport-outcome",
        listen_submission_outcomes(&state).await,
    );

    // Resolve selection before transport status replay can start any handshake.
    match bridge::list_paired_hosts().await {
        Ok(hosts) => apply_paired_hosts_list(&state, hosts),
        Err(error) => {
            report_shell_error(
                &state,
                MobileAccessErrorCode::Internal,
                format!("Failed to load paired hosts: {error}"),
            );
            return;
        }
    }

    let known_connection_instance_ids = state
        .active_connection_instance_ids
        .get_untracked()
        .into_iter()
        .map(
            |(local_host_id, connection_instance_id)| bridge::KnownConnectionInstance {
                local_host_id,
                connection_instance_id,
            },
        )
        .collect::<Vec<_>>();
    if let Err(error) = bridge::frontend_attached(&known_connection_instance_ids).await {
        log::error!("frontend_attached failed: {error}");
        report_shell_error(
            &state,
            MobileAccessErrorCode::Internal,
            format!("Failed to refresh host connection after app attach: {error}"),
        );
    }

    match bridge::list_paired_host_connection_statuses().await {
        Ok(statuses) => {
            for event in statuses {
                apply_connection_status(
                    &state,
                    event.local_host_id,
                    event.status,
                    event.connection_instance_id,
                );
            }
            drain_pending_host_lines(state.clone());
        }
        Err(error) => {
            log::error!("list_paired_host_connection_statuses failed: {error}");
            report_shell_error(
                &state,
                MobileAccessErrorCode::Internal,
                format!("Failed to load paired host connection statuses: {error}"),
            );
        }
    }
    state.hosts_attached.set(true);
}

fn handle_host_line_event(state: &AppState, event: bridge::HostLineEvent) {
    let host = LocalHostId(event.host_id);
    if let Some(connection_instance_id) = event.connection_instance_id {
        match state
            .active_connection_instance_ids
            .get_untracked()
            .get(&host)
            .copied()
        {
            Some(active_connection_instance_id)
                if active_connection_instance_id != connection_instance_id =>
            {
                log::info!(
                    "dropping stale host line host={} connection_instance_id={} active_connection_instance_id={}",
                    host,
                    connection_instance_id,
                    active_connection_instance_id
                );
                if let Some(delivery_id) = event.delivery_id {
                    mark_host_line_seen(&host, delivery_id);
                    ack_host_line_delivery(host, delivery_id);
                }
                return;
            }
            Some(_) => {}
            None if event.delivery_id.is_some() => {
                log::info!(
                    "deferring host line until connection status arrives host={} connection_instance_id={}",
                    host,
                    connection_instance_id
                );
                return;
            }
            None => {}
        }
    }
    let delivery_id = event.delivery_id;
    if let Some(delivery_id) = delivery_id
        && !mark_host_line_seen(&host, delivery_id)
    {
        ack_host_line_delivery(host, delivery_id);
        return;
    }

    match serde_json::from_str::<protocol::Envelope>(&event.line) {
        Ok(envelope) => {
            log::info!(
                "mobile_frame_rx host={} stream={} seq={} kind={}",
                host,
                envelope.stream,
                envelope.seq,
                envelope.kind
            );
            dispatch_envelope(state, &host, envelope);
        }
        Err(error) => {
            let message = format!("Failed to parse host frame for {host}: {error}");
            log::error!("{message}");
            state.connection_statuses.update(|map| {
                map.insert(host.clone(), ConnectionStatus::Error(message.clone()));
            });
            // Report the failure back to the host so the server logs it with
            // the raw offending frame — invisible otherwise (it only reached
            // the WKWebView console + a clipped banner). The outgoing
            // ClientError frame travels on the same host stream and shares
            // the same per-stream seq counter as Hello/SendMessage, so it
            // cannot itself be re-parsed inbound and trigger another report.
            emit_client_parse_error(state, &host, message.clone(), event.line.clone());
            report_shell_error(state, MobileAccessErrorCode::TransportFailed, message);
        }
    }

    if let Some(delivery_id) = delivery_id {
        ack_host_line_delivery(host, delivery_id);
    }
}

/// Emits a `ClientError` frame back to the host on its stream so the server
/// can log the parse failure together with the raw offending frame line.
/// Uses the existing per-(host, stream) outgoing seq counter via `send_frame`
/// — no parallel send path or seq counter. If no host stream is allocated yet
/// (failure arrived before the connection finished bootstrapping) or the send
/// itself fails, the error is logged locally and not retried.
fn emit_client_parse_error(
    state: &AppState,
    host: &LocalHostId,
    message: String,
    raw_line: String,
) {
    let Some(stream) = state.host_stream_untracked(host) else {
        log::error!("cannot report client parse error to {host}: no host stream allocated yet");
        return;
    };
    let host = host.clone();
    spawn_local(async move {
        let payload = protocol::ClientErrorPayload {
            code: protocol::ClientErrorCode::ProtocolParse,
            message,
            raw_context: Some(raw_line),
        };
        if let Err(error) =
            send_frame(&host, stream, protocol::FrameKind::ClientError, &payload).await
        {
            log::error!("failed to report client parse error to {host}: {error}");
        }
    });
}

fn drain_pending_host_lines(state: AppState) {
    spawn_local(async move {
        match bridge::list_pending_host_lines().await {
            Ok(events) => {
                for event in events {
                    handle_host_line_event(&state, event);
                }
            }
            Err(error) => {
                log::error!("list_pending_host_lines failed: {error}");
                report_shell_error(
                    &state,
                    MobileAccessErrorCode::Internal,
                    format!("Failed to drain pending host frames: {error}"),
                );
            }
        }
    });
}

fn mark_host_line_seen(host: &LocalHostId, delivery_id: u64) -> bool {
    SEEN_HOST_LINES.with(|seen| seen.borrow_mut().insert((host.clone(), delivery_id)))
}

fn ack_host_line_delivery(host: LocalHostId, delivery_id: u64) {
    spawn_local(async move {
        if let Err(error) = bridge::ack_host_line(&host, delivery_id).await {
            log::error!("ack_host_line({host}, {delivery_id}) failed: {error}");
        }
    });
}

/// Applies each transport outcome the bridge reports to its held submission.
pub(crate) async fn listen_submission_outcomes(
    state: &AppState,
) -> Result<bridge::UnlistenHandle, String> {
    let state = state.clone();
    bridge::listen_submission_transport_outcome(move |event| {
        log::info!(
            "submission_transport_outcome host={} connection_instance_id={} \
             local_submission_id={} outcome={:?}",
            event.local_host_id,
            event.connection_instance_id,
            event.local_submission_id.0,
            event.outcome
        );
        state.apply_submission_outcome(
            event.local_submission_id,
            event.connection_instance_id,
            event.outcome,
        );
    })
    .await
}

/// Either forgets the unlisten handle (success) or routes the registration
/// failure into `mobile_shell_error` so the user sees it. Phase C HIGH 4.
fn register_listener(
    state: &AppState,
    event_name: &str,
    result: Result<bridge::UnlistenHandle, String>,
) {
    match result {
        Ok(handle) => std::mem::forget(handle),
        Err(error) => {
            log::error!("failed to register {event_name} listener: {error}");
            report_shell_error(
                state,
                MobileAccessErrorCode::Internal,
                format!("Failed to register {event_name} listener: {error}"),
            );
        }
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
fn prepare_frontend_reattach(state: &AppState) {
    let hosts = state
        .host_streams
        .get_untracked()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    for host in hosts {
        apply_disconnect(state, &host, None);
    }
}

/// Replaces `state.paired_hosts` and reconciles dependent maps.
pub fn apply_paired_hosts_list(state: &AppState, hosts: Vec<PairedHostSummary>) {
    let known_ids: std::collections::HashSet<LocalHostId> =
        hosts.iter().map(|h| h.local_host_id.clone()).collect();
    state.paired_hosts.set(hosts);

    // Drop runtime entries for hosts that disappeared (e.g. forget).
    let tracked: Vec<LocalHostId> = state
        .connection_statuses
        .get_untracked()
        .keys()
        .cloned()
        .collect();
    for id in tracked {
        if !known_ids.contains(&id) {
            state.clear_host_runtime(&id);
            state.connection_statuses.update(|m| {
                m.remove(&id);
            });
            // Phase C HIGH 2: per-host seq + protocol validators must be
            // dropped when the host is forgotten so re-pairing doesn't
            // collide with stale state.
            reset_inbound_seq_for_host(&id);
            reset_seq_for_host(&id);
        }
    }

    if let Some(active) = state.active_local_host_id.get_untracked()
        && !known_ids.contains(&active)
    {
        state.active_local_host_id.set(None);
    }
    if state.active_local_host_id.get_untracked().is_none()
        && state.paired_hosts.get_untracked().len() == 1
    {
        state.active_local_host_id.set(
            state
                .paired_hosts
                .get_untracked()
                .first()
                .map(|host| host.local_host_id.clone()),
        );
    }
}

pub(crate) fn apply_connection_status(
    state: &AppState,
    host: LocalHostId,
    status: PairedHostConnectionStatus,
    connection_instance_id: Option<u64>,
) {
    // A sticky app-level `UpdateRequired` outranks any transport status. The
    // host genuinely speaks a protocol this build cannot, and that stays true
    // across transport reconnect churn (Connecting/Connected/Disconnected/
    // Failed), so none of those may overwrite it — nor re-run the Connected
    // branch below, which would allocate a fresh stream and re-send `Hello`
    // only to be rejected again. Only a successful `Welcome` (a compatible
    // reconnect, handled in `dispatch`) or forgetting the host clears it.
    if matches!(
        state.connection_statuses.get_untracked().get(&host),
        Some(ConnectionStatus::UpdateRequired { .. })
    ) {
        return;
    }

    match status {
        PairedHostConnectionStatus::Connected => {
            // Determine whether this Connected event refers to the same
            // underlying MQTT connection we already set up.  If so there is
            // no need to allocate a new host stream or send Hello — doing so
            // would reset protocol seq state and trigger a full rebootstrap
            // for no reason (e.g. the frontend listener was reattached while
            // the web connection stayed alive).
            let same_connection = match connection_instance_id {
                Some(id) => {
                    // The connection manager provides an instance id: use it
                    // as the authoritative check.
                    state
                        .active_connection_instance_ids
                        .get_untracked()
                        .get(&host)
                        .copied()
                        == Some(id)
                        && state.host_stream_untracked(&host).is_some()
                }
                None => {
                    // Older native binary with no instance id: fall back to
                    // the heuristic used before instance tracking existed.
                    matches!(
                        state.connection_statuses.get_untracked().get(&host),
                        Some(ConnectionStatus::Connected | ConnectionStatus::Bootstrapping)
                    ) && state.host_stream_untracked(&host).is_some()
                }
            };

            if same_connection {
                state.connection_statuses.update(|m| {
                    let status = if state.host_bootstrap_applied_for_current_stream_untracked(&host)
                    {
                        ConnectionStatus::Connected
                    } else {
                        ConnectionStatus::Bootstrapping
                    };
                    m.insert(host.clone(), status);
                });
                drain_pending_host_lines(state.clone());
                return;
            }

            // Statuses owed to a replaced protocol session went to its socket.
            if state.host_stream_untracked(&host).is_some() {
                state.disconnect_human_admissions(&host);
            }
            state.connection_statuses.update(|m| {
                m.insert(host.clone(), ConnectionStatus::Bootstrapping);
            });
            state.bootstrapped_host_streams.update(|m| {
                m.remove(&host);
            });
            state.host_releases.update(|m| {
                m.remove(&host);
            });
            // New or changed connection: allocate a fresh host stream and
            // send Hello.  Intentionally do NOT pre-clear host data here —
            // apply_host_bootstrap will replace all bootstrap-owned slices
            // atomically when it arrives, avoiding a visible flash between
            // clear and refill.
            let stream = make_host_stream();
            reset_inbound_seq_for_host(&host);
            reset_seq_for_host(&host);
            if let Some(id) = connection_instance_id {
                state.active_connection_instance_ids.update(|m| {
                    m.insert(host.clone(), id);
                });
            }
            state.host_streams.update(|m| {
                m.insert(host.clone(), stream.clone());
            });
            let host_for_hello = host.clone();
            let state_for_hello_error = state.clone();
            spawn_local(async move {
                let hello_result = send_frame(
                    &host_for_hello,
                    stream.clone(),
                    protocol::FrameKind::Hello,
                    &protocol::HelloPayload {
                        protocol_version: protocol::PROTOCOL_VERSION,
                        tyde_version: protocol::TYDE_VERSION,
                        client_name: "tyde-mobile".to_string(),
                        platform: "ios".to_string(),
                        // The host already knows this phone by its pairing.
                        device: None,
                    },
                )
                .await;
                if let Err(error) = hello_result {
                    let message = format!("failed to send hello to {host_for_hello}: {error}");
                    log::error!("{message}");
                    report_shell_error(
                        &state_for_hello_error,
                        MobileAccessErrorCode::TransportFailed,
                        message,
                    );
                    return;
                }
                let now = unix_time_ms();
                state_for_hello_error
                    .heartbeat_pending_since_by_host
                    .update(|pending| {
                        pending.insert(host_for_hello.clone(), now);
                    });
                if let Err(error) = send_frame(
                    &host_for_hello,
                    stream,
                    FrameKind::Heartbeat,
                    &HeartbeatPayload {
                        client_sent_at_ms: now,
                    },
                )
                .await
                {
                    state_for_hello_error.settle_heartbeat(
                        &host_for_hello,
                        now,
                        HeartbeatOutcome::SendFailed,
                    );
                    log::warn!("failed to send initial heartbeat to {host_for_hello}: {error}");
                }
            });
            drain_pending_host_lines(state.clone());
        }
        PairedHostConnectionStatus::Disconnected { reason } => {
            state.connection_statuses.update(|m| {
                m.insert(host.clone(), ConnectionStatus::Disconnected);
            });
            // Terminal: clear tracked instance so the next Connected event
            // unconditionally starts a fresh protocol session.
            state.active_connection_instance_ids.update(|m| {
                m.remove(&host);
            });
            apply_disconnect(state, &host, Some(reason));
        }
        PairedHostConnectionStatus::Failed { code, message } => {
            let status = crate::state::connection_failed_status(code, message.clone());
            state.connection_statuses.update(|m| {
                m.insert(host.clone(), status);
            });
            state.active_connection_instance_ids.update(|m| {
                m.remove(&host);
            });
            apply_disconnect(state, &host, Some(message));
        }
        status @ (PairedHostConnectionStatus::Connecting
        | PairedHostConnectionStatus::Retrying { .. }) => {
            state.host_releases.update(|m| {
                m.remove(&host);
            });
            state.connection_statuses.update(|m| {
                m.insert(host.clone(), status.into());
            });
            // Work bound to the lost transport cannot resume on the next one.
            if state.host_stream_untracked(&host).is_some() {
                state.disconnect_human_admissions(&host);
                crate::voice::transport_lost(state, &host);
            }
            state.agent_load_errors.update(|m| {
                m.retain(|k, _| k.local_host_id != host);
            });
            // Transient reconnect: status signal already updated above.
            // Keep all reactive state visible so the UI shows stale-but-
            // present data rather than a blank screen while the connection
            // re-establishes.
        }
    }
}

/// Records a transport-level host error unless a sticky app-level
/// `UpdateRequired` is already in effect. Overwriting `UpdateRequired` with a
/// transient `Error` would let the next transport `Connected` re-send `Hello`
/// and reopen the incompatible-protocol reject loop the sticky state exists to
/// stop, so the terminal handshake verdict outranks a transport error.
fn apply_host_error(state: &AppState, host: LocalHostId, message: String) {
    state.connection_statuses.update(|map| {
        if matches!(
            map.get(&host),
            Some(ConnectionStatus::UpdateRequired { .. })
        ) {
            return;
        }
        map.insert(host, ConnectionStatus::Error(message));
    });
}

fn apply_disconnect(state: &AppState, host: &LocalHostId, _reason: Option<String>) {
    state.disconnect_human_admissions(host);
    if state
        .native_chat_destination
        .get_untracked()
        .as_ref()
        .is_some_and(|target| target.local_host_id == *host)
    {
        state.native_chat_destination.set(None);
    }
    // A terminal rejection remains the sticky handshake verdict, even when
    // that rejected socket closes. A Welcome is authority only while live.
    state.host_releases.update(|m| {
        if matches!(
            m.get(host),
            Some(crate::bundle::HostRelease::Welcome { .. })
        ) {
            m.remove(host);
        }
    });
    crate::voice::transport_lost(state, host);
    state.active_connection_instance_ids.update(|m| {
        m.remove(host);
    });
    state.connection_statuses.update(|m| {
        let entry = m
            .entry(host.clone())
            .or_insert(ConnectionStatus::Disconnected);
        if matches!(
            entry,
            ConnectionStatus::Connected
                | ConnectionStatus::Connecting
                | ConnectionStatus::Retrying(_)
                | ConnectionStatus::Bootstrapping
        ) {
            *entry = ConnectionStatus::Disconnected;
        }
    });
    reset_inbound_seq_for_host(host);
    reset_seq_for_host(host);
    // Clear protocol-level snapshots; the paired host record itself is
    // preserved (forget_paired_host is the only thing that removes it).
    state.host_streams.update(|m| {
        m.remove(host);
    });
    state.bootstrapped_host_streams.update(|m| {
        m.remove(host);
    });
    state.heartbeat_pending_since_by_host.update(|m| {
        m.remove(host);
    });
    state.heartbeat_round_trip_ms_by_host.update(|m| {
        m.remove(host);
    });
    state.host_settings_by_host.update(|m| {
        m.remove(host);
    });
    state.voice_capabilities_by_host.update(|m| {
        m.remove(host);
    });
    state.command_errors_by_host.update(|m| {
        m.remove(host);
    });
    state.backend_setup_by_host.update(|m| {
        m.remove(host);
    });
    state.session_schemas_by_host.update(|m| {
        m.remove(host);
    });
    state.custom_agents_by_host.update(|m| {
        m.remove(host);
    });
    state.mcp_servers_by_host.update(|m| {
        m.remove(host);
    });
    state.steering_by_host.update(|m| {
        m.remove(host);
    });
    state.skills_by_host.update(|m| {
        m.remove(host);
    });
    state
        .projects
        .update(|projects| projects.retain(|p| p.local_host_id != *host));
    state
        .agents
        .update(|agents| agents.retain(|a| a.local_host_id != *host));
    // Both halves of the load latch must go. `agent_load_requests` alone is not
    // enough: `agent_loaded` is only ever written by an `AgentBootstrap`, and
    // the next connection mints a *new* agent instance stream, so a surviving
    // `agent_loaded` entry marks a chat as bootstrapped against a stream that no
    // longer exists. `ChatView` would then render an empty transcript as
    // "loaded and genuinely empty" instead of re-requesting the bootstrap.
    state.agent_load_requests.update(|m| {
        m.retain(|k| k.local_host_id != *host);
    });
    state.agent_loaded.update(|m| {
        m.retain(|k| k.local_host_id != *host);
    });
    // Clearing the load error alongside the latch is what makes a reconnect the
    // recovery action: the next connection's auto-load re-sends `LoadAgent` on
    // the fresh instance stream instead of re-rendering a stale failure.
    state.agent_load_errors.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state
        .sessions
        .update(|sessions| sessions.retain(|s| s.local_host_id != *host));
    state.session_lists_by_host.update(|m| {
        m.remove(host);
    });
    state.git_status.update(|m| {
        m.retain(|(h, _), _| h != host);
    });
    state.chat_messages.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.chat_message_index.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.compaction_markers.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.compaction_marker_ids.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.session_history.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.streaming_text.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.task_lists.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.agent_message_queue.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.agent_turn_active.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.agent_awaiting_user.update(|m| {
        m.retain(|k| k.local_host_id != *host);
    });
    state.transient_events.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.agent_session_settings.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.agent_session_schemas.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    // A completed legacy replacement is retained while the old agent is removed
    // inside one connection so its redirect remains actionable. A disconnect is
    // the authoritative boundary: legacy replacement state is not bootstrapped,
    // and retaining it would expose a redirect minted by a dead host snapshot.
    state.agent_compactions.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.context_compaction_operations.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.context_compaction_capabilities.update(|m| {
        m.retain(|k, _| k.local_host_id != *host);
    });
    state.forget_host_terminal_context_compaction_operations(host);
    if state
        .active_project
        .get_untracked()
        .as_ref()
        .is_some_and(|active| active.local_host_id == *host)
    {
        state.active_project.set(None);
    }
    // `active_agent` and `viewing_chat` deliberately survive a disconnect.
    //
    // They are *navigation* state — where the user is standing — not server state,
    // and every byte of server state above has just been dropped, so nothing stale
    // is being kept authoritative. Clearing them silently teleported the user out
    // of the chat they were reading, which had two costs: the terminal
    // "connection dropped → Reconnect" state inside the chat became unreachable
    // (`ChatView` had already unmounted by the time anyone could render it), and a
    // transient blip threw them back to the tab list for no reason.
    //
    // Staying put means `ChatView` renders the disconnected terminal state, and a
    // reconnect re-bootstraps the host, re-loads this agent on its fresh instance
    // stream, and puts the user back in their conversation.
}

fn make_host_stream() -> protocol::StreamPath {
    protocol::StreamPath(format!(
        "/host/{}",
        js_sys::Math::random().to_string().replace("0.", "m")
    ))
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {

    use super::*;
    use crate::state::PairedHostSummary;
    use leptos::mount::mount_to;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    #[wasm_bindgen_test]
    async fn home_projects_board_uses_full_width_and_returns_from_chat() {
        use crate::state::{ActiveProjectRef, ProjectInfo};
        use protocol::*;
        crate::components::test_styles::ensure_styles_loaded();
        let _native = BrowserOverride(
            js_sys::Function::new_no_args(
                "const previous = Object.getOwnPropertyDescriptor(window, '__tydeNativeHost');
                window.__tydeNativeHost = {};
                return () => {
                    if (previous) Object.defineProperty(window, '__tydeNativeHost', previous);
                    else delete window.__tydeNativeHost;
                };",
            )
            .call0(&wasm_bindgen::JsValue::NULL)
            .unwrap(),
        );
        let container = make_container();
        container.set_class_name("mobile-app");
        container.set_attribute("data-native-host", "").unwrap();
        container.style().set_css_text("width:1180px;height:820px;position:relative;container-type:inline-size;container-name:tws");
        let host = LocalHostId("home-projects-wide-regression-20261109".into());
        let project_id = ProjectId("full-width-board".into());
        let state = AppState::new();
        state.app_mode.set(AppMode::Workspace);
        state.active_local_host_id.set(Some(host.clone()));
        state
            .native_layout
            .set(mobile_shell_types::native::NativeLayout::RegularLandscape);
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Disconnected);
        });
        state.projects.set(vec![ProjectInfo {
            local_host_id: host.clone(),
            project: Project {
                id: project_id.clone(),
                name: "Mobile navigation and workspace polish".into(),
                sort_order: 0,
                source: ProjectSource::Standalone { roots: vec![] },
            },
        }]);
        crate::dispatch::dispatch_envelope(
            &state,
            &host,
            Envelope::from_payload(
                StreamPath("/host/projects".into()),
                FrameKind::NewAgent,
                0,
                &fixture_user_agent("board-agent", "board-session"),
            )
            .unwrap(),
        );
        let card = BoardCard {
            id: BoardCardId("readable-card".into()),
            agent_id: AgentId("board-agent".into()),
            session_id: None,
            retained: true,
            title: "Keep project boards readable on iPad and Duo landscape".into(),
            location: BoardLocation::Lane {
                project_id: project_id.clone(),
                lane_id: BoardLaneId("active".into()),
            },
            position: 0,
            version: 1,
            history: vec![],
        };
        state.boards.update(|boards| {
            boards.insert(
                (host.clone(), project_id.clone()),
                BoardStatePayload {
                    project_id: project_id.clone(),
                    version: 1,
                    customized: true,
                    live_agents: vec![],
                    lanes: ["active", "review", "done"]
                        .into_iter()
                        .enumerate()
                        .map(|(position, name)| BoardLane {
                            id: BoardLaneId(name.into()),
                            name: name.into(),
                            position: position as u64,
                            instructions: None,
                            keep_working: false,
                        })
                        .collect(),
                    navigation: vec![BoardCardNavigation {
                        card_id: card.id.clone(),
                        target: BoardNavigationTarget::Live {
                            agent_id: card.agent_id.clone(),
                        },
                    }],
                    cards: vec![card],
                },
            );
        });
        let mounted = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <NativeWorkspace /> }
        });
        next_tick().await;
        let find = |selector: &str| container.query_selector(selector).unwrap().unwrap();
        assert!(
            find(".home-projects")
                .text_content()
                .unwrap()
                .contains("Mobile navigation")
        );
        for width in [390, 640, 834, 1180] {
            container
                .style()
                .set_property("width", &format!("{width}px"))
                .unwrap();
            next_tick().await;
            let hero = find(".home-hero").get_bounding_client_rect();
            let project = find(".home-project-row").get_bounding_client_rect();
            let new_chat = find("[data-mobile-test='home-new-chat']").get_bounding_client_rect();
            let recents = find(".home-recents").get_bounding_client_rect();
            let heading = find(".home-recents .section-heading").get_bounding_client_rect();
            let first_agent =
                find("[data-mobile-test='home-recent-agent-row']").get_bounding_client_rect();
            assert!((hero.left() - project.left()).abs() < 1.0);
            assert!(
                (new_chat.left() - project.left()).abs() < 1.0
                    && (new_chat.right() - project.right()).abs() < 1.0
            );
            assert!(
                (first_agent.top() - heading.bottom() - 8.0).abs() < 1.0,
                "The first recent agent sits directly below its heading"
            );
            if width >= 640 {
                assert!((recents.top() - hero.top()).abs() < 1.0);
                assert!((recents.width() - project.width()).abs() < 1.0);
                assert!(recents.left() > project.right());
                let home = find("[data-mobile-test='home-view']").get_bounding_client_rect();
                assert!(
                    ((project.left() - home.left()) - (home.right() - recents.right())).abs() < 1.0,
                    "The two columns fill Home symmetrically"
                );
            } else {
                assert!(recents.top() >= new_chat.bottom());
                assert!(
                    (recents.left() - project.left()).abs() < 1.0
                        && (recents.right() - project.right()).abs() < 1.0
                );
            }
            assert!(container.query_selector("[data-mobile-test='home-stats'], [data-mobile-test='home-view-agents'], [data-mobile-test='home-view-sessions']").unwrap().is_none());
        }

        find(".home-project-row")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        let board = find("[data-mobile-test='project-board']");
        assert_eq!(state.active_tab.get_untracked(), MobileTab::Home);
        assert!(!crate::native::sidebar_available(&state));
        let title = find(".mobile-project-page .view-title");
        assert_eq!(
            title.text_content().as_deref(),
            Some("Mobile navigation and workspace polish")
        );
        assert!(
            title.get_bounding_client_rect().width() > 0.0
                && title.get_bounding_client_rect().height() > 0.0
        );
        assert!(
            (board.get_bounding_client_rect().width()
                - find(".native-workspace").get_bounding_client_rect().width())
            .abs()
                < 1.0
        );
        let lanes = board.query_selector_all(".board-lane").unwrap();
        let first: web_sys::Element = lanes.item(0).unwrap().unchecked_into();
        let second: web_sys::Element = lanes.item(1).unwrap().unchecked_into();
        assert!(
            second.get_bounding_client_rect().left() >= first.get_bounding_client_rect().right()
        );
        assert!(
            first.get_bounding_client_rect().top()
                >= find(".mobile-project-page .view-header")
                    .get_bounding_client_rect()
                    .bottom()
        );
        find(".board-card-chat")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        assert!(crate::native::sidebar_available(&state));
        let sidebar = find(".native-agents-pane").get_bounding_client_rect();
        let chat = find(".native-chat-pane").get_bounding_client_rect();
        assert!(sidebar.width() >= 280.0 && chat.width() > sidebar.width());
        assert!(sidebar.right() <= chat.left() && (sidebar.top() - chat.top()).abs() < 1.0);
        assert!(
            (chat.height()
                - find(".native-workspace")
                    .get_bounding_client_rect()
                    .height())
            .abs()
                < 1.0
        );
        assert_eq!(
            state.back_destination(),
            Some(crate::state::BackDestination::Root(MobileTab::Home))
        );
        state.connection_statuses.update(|statuses| {
            statuses.insert(
                host.clone(),
                ConnectionStatus::Error("Temporary connection failure".into()),
            );
        });
        state.active_tab.set(MobileTab::Home);
        next_tick().await;
        assert!(state.viewing_chat.get_untracked() && !crate::native::chat_visible(&state));
        let notices = container
            .query_selector_all("[data-mobile-test='connection-banner']")
            .unwrap();
        let visible_notices = (0..notices.length())
            .filter(|index| {
                notices
                    .item(*index)
                    .unwrap()
                    .unchecked_into::<web_sys::Element>()
                    .get_bounding_client_rect()
                    .height()
                    > 0.0
            })
            .count();
        assert_eq!(
            visible_notices, 1,
            "The retained Home board owns the only visible connection notice"
        );
        state.active_tab.set(MobileTab::Agents);
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Disconnected);
        });
        state.back_from_chat();
        next_tick().await;
        assert!(
            find("[data-mobile-test='project-board']")
                .get_bounding_client_rect()
                .width()
                > 1100.0
        );
        find(".board-card-move")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        assert!(
            find("[role='dialog']")
                .text_content()
                .unwrap()
                .contains("Move Keep project")
        );
        let cancel = find("[role='dialog'] button").unchecked_into::<HtmlElement>();
        cancel.click();
        next_tick().await;
        container.style().set_property("width", "390px").unwrap();
        next_tick().await;
        assert!(
            second.get_bounding_client_rect().top() >= first.get_bounding_client_rect().bottom()
        );
        assert!(
            first.get_bounding_client_rect().top()
                >= find(".mobile-project-page .view-header")
                    .get_bounding_client_rect()
                    .bottom()
        );
        find(".mobile-project-page .view-header button")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        assert!(state.board_project.get_untracked().is_none());
        assert!(
            find(".home-project-row")
                .get_bounding_client_rect()
                .height()
                >= 44.0
        );
        state.active_tab.set(MobileTab::Agents);
        next_tick().await;
        assert!(
            !find("[data-mobile-test='agents-view']")
                .text_content()
                .unwrap()
                .contains("Projects")
        );
        state.active_tab.set(MobileTab::Home);
        next_tick().await;
        find(".home-project-row")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        find(".mobile-project-page button[aria-label='New agent']")
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        assert_eq!(
            state.active_project.get_untracked(),
            Some(ActiveProjectRef {
                local_host_id: host,
                project_id
            })
        );
        assert_eq!(
            state.back_destination(),
            Some(crate::state::BackDestination::Root(MobileTab::Home))
        );
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen::prelude::wasm_bindgen(module = "/src/bridge/loader-test.js")]
    extern "C" {
        #[wasm_bindgen(js_name = install)]
        fn install_loader_boundary();
        #[wasm_bindgen(js_name = finish)]
        fn finish_loader_prepare(index: u32, reason: &str);
        #[wasm_bindgen(js_name = preparations)]
        fn loader_preparations() -> u32;
        #[wasm_bindgen(js_name = reloads)]
        fn loader_reloads() -> u32;
        #[wasm_bindgen(js_name = ownsTarget)]
        fn loader_owns_target(host: &str, version: &str) -> bool;
        #[wasm_bindgen(js_name = noTarget)]
        fn loader_no_target() -> bool;
        #[wasm_bindgen(js_name = restore)]
        fn restore_loader_boundary();
    }

    #[wasm_bindgen_test]
    async fn credential_loss_and_unanswered_connections_surface_truthful_recovery() {
        use crate::bridge::web::tests_support::{
            IndexedDbHostStore, IndexedDbPskStore, PskStore, delete_device_secret,
            isolated_test_auth, store_reconnect_host,
        };
        use tokio::sync::mpsc;
        // The preceding native sign-in scenario leaves a completed callback.
        // This flow represents a fresh document, not a retry of that callback.
        let _auth = isolated_test_auth();
        let endpoint = option_env!("TYDE_RTC_TEST_URL").expect("canonical real RTC fixture");
        install_loader_boundary();
        let window = web_sys::window().unwrap();
        let had_config = js_sys::Reflect::has(&window, &"__TYDE_MOBILE_SERVICE__".into()).unwrap();
        let previous_config =
            js_sys::Reflect::get(&window, &"__TYDE_MOBILE_SERVICE__".into()).unwrap();
        let configure = |base: &str| {
            let config = js_sys::Object::new();
            js_sys::Reflect::set(&config, &"baseUrl".into(), &base.into()).unwrap();
            js_sys::Reflect::set(&window, &"__TYDE_MOBILE_SERVICE__".into(), &config).unwrap();
        };
        // Advance the existing attempt deadline only after the real HTTP poll
        // arrived. No wall-time requirement or replacement product timeout.
        let clock = BrowserOverride(js_sys::Function::new_no_args(r#"
            const originalSet = window.setTimeout, originalClear = window.clearTimeout;
            const deadlines = new Map(), backoffs = new Map(); let id = 0, armed;
            // Hold the next existing jittered reconnect tick until the DOM is inspected.
            window.setTimeout = (callback, ms, ...args) => {
                if (ms === 60000) {
                    deadlines.set(--id, () => callback(...args)); return id;
                }
                if (armed && ms >= 750 && ms <= 30000) {
                    backoffs.set(--id, () => callback(...args));
                    const notify = armed; armed = undefined; notify(); return id;
                }
                return originalSet(callback, ms, ...args);
            };
            window.clearTimeout = handle => {
                if (handle < 0) { deadlines.delete(handle); backoffs.delete(handle); }
                else originalClear(handle);
            };
            const restore = () => { window.setTimeout = originalSet; window.clearTimeout = originalClear; };
            restore.pauseReconnect = () => new Promise(resolve => { armed = resolve; });
            restore.resumeReconnect = () => {
                const next = backoffs.entries().next().value;
                if (!next) throw new Error('No reconnect tick is armed');
                backoffs.delete(next[0]); next[1]();
            };
            restore.expire = () => {
                const next = deadlines.entries().next().value;
                if (!next) throw new Error('No connection deadline is armed');
                deadlines.delete(next[0]); next[1]();
            };
            return restore;
        "#).call0(&wasm_bindgen::JsValue::NULL).unwrap());
        let pause_reconnect = js_sys::Reflect::get(&clock.0, &"pauseReconnect".into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        let resume_reconnect = js_sys::Reflect::get(&clock.0, &"resumeReconnect".into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        let state = AppState::new();
        state.app_mode.set(AppMode::Workspace);
        let container = make_container();
        let rendered = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(rendered);
            view! { <components::ConnectionBanner /> }
        });
        let (tx, mut statuses) = mpsc::unbounded_channel();
        let observed = state.clone();
        let unlisten = bridge::listen_paired_host_connection_status(move |event| {
            apply_connection_status(
                &observed,
                event.local_host_id.clone(),
                event.status.clone(),
                event.connection_instance_id,
            );
            tx.send(event).unwrap();
        })
        .await
        .unwrap();
        let observed = state.clone();
        let (line_tx, mut lines) = mpsc::unbounded_channel();
        let unlisten_lines = bridge::listen_host_line(move |event| {
            handle_host_line_event(&observed, event);
            line_tx.send(()).unwrap();
        })
        .await
        .unwrap();
        let http = js_sys::Function::new_with_args(
            "url,method,body",
            r#"
            return fetch(url, {method, body: body || undefined}).then(response => {
                if (!response.ok) throw new Error('Owned fixture control failed');
            });
        "#,
        );
        let mut owned = Vec::new();
        macro_rules! ensure {
            ($condition:expr, $message:expr $(,)?) => {
                if !$condition {
                    return Err($message.to_string());
                }
            };
        }
        let result: Result<(), String> = async {
            for secret in ["key", "credential"] {
                let host = store_reconnect_host().await;
                owned.push(host.clone());
                let record = IndexedDbHostStore.get(&host).await.unwrap().unwrap();
                if secret == "key" {
                    IndexedDbPskStore
                        .delete(record.psk_keychain_key_id.as_ref().unwrap())
                        .await
                        .unwrap();
                } else {
                    delete_device_secret(&record.managed.as_ref().unwrap().device_secret_key_id)
                        .await
                        .unwrap();
                }
                configure(&format!("{endpoint}/unanswered"));
                state.active_local_host_id.set(Some(host.clone()));
                let result = bridge::connect_paired_host(&host).await;
                ensure!(
                    (result.is_err()) == (secret == "key"),
                    "only pre-actor failure rejects startup"
                );
                loop {
                    let event = statuses.recv().await.unwrap();
                    if event.local_host_id == host
                        && let PairedHostConnectionStatus::Failed { code, message } = event.status
                    {
                        ensure!(
                            (code) == (MobileAccessErrorCode::RepairRequired),
                            "Connection boundary result changed"
                        );
                        ensure!(
                            message.contains(&format!("pairing {secret} is missing")),
                            "missing local material must be named without claiming revocation"
                        );
                        ensure!(
                            !message.contains("revoked"),
                            "Connection DOM boundary assertion failed"
                        );
                        break;
                    }
                }
                next_tick().await;
                ensure!(
                    container
                        .query_selector("[data-mobile-test='connection-banner-repair']")
                        .unwrap()
                        .is_some(),
                    "Connection DOM boundary assertion failed"
                );
                ensure!(
                    container
                        .query_selector("[data-mobile-test='connection-banner-dot-reconnecting']")
                        .unwrap()
                        .is_none(),
                    "Connection DOM boundary assertion failed"
                );
                ensure!(
                    (IndexedDbHostStore.get(&host).await.unwrap()) == (Some(record)),
                    "failed access must retain the pairing identity"
                );
            }
            let host = store_reconnect_host().await;
            owned.push(host.clone());
            let before = IndexedDbHostStore.get(&host).await.unwrap().unwrap();
            state.active_local_host_id.set(Some(host.clone()));
            let scenario = uuid::Uuid::new_v4().to_string();
            let base = format!("{endpoint}/reconnect/{scenario}");
            configure(&base);
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"unavailable".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            bridge::connect_paired_host(&host).await.unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && let PairedHostConnectionStatus::Retrying { message } = event.status
                {
                    ensure!(
                        message == "Relay service temporarily unavailable",
                        "Connection DOM boundary assertion failed"
                    );
                    break;
                }
            }
            next_tick().await;
            ensure!(
                container
                    .text_content()
                    .unwrap()
                    .contains("Relay service temporarily unavailable"),
                "the first observed failure must replace Connecting, not wait for repeated failures"
            );
            ensure!(
                container
                    .query_selector("[data-mobile-test='connection-banner-dot-retrying']")
                    .unwrap()
                    .is_some()
                    && container.query_selector("button").unwrap().is_none(),
                "an automatic retry must not ask the user to reconnect"
            );
            ensure!(
                container
                    .query_selector("[data-mobile-test='connection-banner-dot-reconnecting']")
                    .unwrap()
                    .is_none(),
                "Connection DOM boundary assertion failed"
            );
            ensure!(
                container
                    .query_selector("[data-mobile-test='connection-banner-repair']")
                    .unwrap()
                    .is_none(),
                "Connection DOM boundary assertion failed"
            );
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"ready".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            // No manual reconnect: the same actor recovers on its existing backoff.
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && event.status == PairedHostConnectionStatus::Connected
                {
                    break;
                }
            }
            while !matches!(state.active_host_connection_status(), ConnectionStatus::Connected) {
                lines.recv().await.unwrap();
            }
            let previous_instance = state.active_connection_instance_ids.get_untracked()[&host];
            state.heartbeat_round_trip_ms_by_host.update(|round_trips| { round_trips.remove(&host); });
            let (expire_probe, deadline) = tokio::sync::oneshot::channel();
            let probe = recover_after_foreground_with_clock(&state, BACKGROUND_RECONNECT_AFTER.as_millis() as u64, |_| async {
                let _ = deadline.await;
            });
            let observe = async {
                while !state.heartbeat_round_trip_ms_by_host.with_untracked(|rtts| rtts.contains_key(&host)) {
                    tokio::select! {
                        _ = lines.recv() => {},
                        event = statuses.recv() => {
                            let event = event.expect("connection actor status subscription");
                            ensure!(event.local_host_id != host || event.status == PairedHostConnectionStatus::Connected,
                                "Healthy resume changed connection status instead of probing");
                        }
                    }
                }
                web_sys::console::info_1(&format!("Foreground heartbeat RTT: {} ms", state.heartbeat_round_trip_ms_by_host.get_untracked()[&host]).into());
                let _ = expire_probe.send(());
                Ok(())
            };
            let ((), observed) = tokio::join!(probe, observe);
            observed?;
            ensure!(state.active_connection_instance_ids.get_untracked()[&host] == previous_instance,
                "foreground probe must use the existing authenticated channel");
            // The host side cuts the live transport: the same actor recovers with
            // cached state on screen and nothing for the user to press.
            let projects = state.projects.get_untracked();
            let dropped_stream = state.host_stream_untracked(&host);
            let reconnect_armed = pause_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"drop".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(reconnect_armed)).await.unwrap();
            next_tick().await;
            ensure!(state.active_host_connection_status() == ConnectionStatus::Connecting,
                "a dropped transport must report the reconnect already under way");
            ensure!(container.query_selector("[data-mobile-test='connection-banner-dot-reconnecting']").unwrap().is_some()
                && container.query_selector("[role='alert']").unwrap().is_none()
                && container.query_selector("button").unwrap().is_none(),
                "a dropped transport must reconnect by itself, not show an error and a button");
            ensure!(state.host_stream_untracked(&host) == dropped_stream
                && state.projects.get_untracked() == projects,
                "a dropped transport must keep cached host state on screen");
            resume_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            while state.active_host_connection_status() != ConnectionStatus::Connected
                || state.host_stream_untracked(&host) == dropped_stream {
                lines.recv().await.unwrap();
            }
            while statuses.try_recv().is_ok() {}
            // A host that opens the transport but never bootstraps is failing,
            // not merely interrupted, so its cause must surface.
            for mode in ["close-before-bootstrap", "drop"] {
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                    http.call3(
                        &wasm_bindgen::JsValue::NULL,
                        &format!("{base}/control").into(),
                        &"POST".into(),
                        &mode.into(),
                    )
                    .unwrap(),
                ))
                .await
                .unwrap();
            }
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && matches!(event.status, PairedHostConnectionStatus::Retrying { .. })
                {
                    break;
                }
            }
            next_tick().await;
            ensure!(container.text_content().unwrap().contains("The connection to the host could not be completed.")
                && container.query_selector("button").unwrap().is_none(),
                "a transport that ends before bootstrap must name its failure while retrying");
            // Resuming while the next transport is open but not bootstrapped
            // abandons it, so it must stop being shown as live.
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"hold-before-bootstrap".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && event.status == PairedHostConnectionStatus::Connected
                {
                    break;
                }
            }
            bridge::invalidate_host_connection(&host, bridge::ConnectionInvalidation::ForegroundResume {
                background_ms: BACKGROUND_RECONNECT_AFTER.as_millis() as u64,
            }).unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host {
                    ensure!(matches!(event.status, PairedHostConnectionStatus::Retrying { .. }),
                        "an abandoned transport must republish the failure still being retried");
                    break;
                }
            }
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"ready".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            while state.active_host_connection_status() != ConnectionStatus::Connected {
                lines.recv().await.unwrap();
            }
            while statuses.try_recv().is_ok() {}
            let previous_instance = state.active_connection_instance_ids.get_untracked()[&host];
            let reconnect_armed = pause_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            {
                let _stalled_write = bridge::test_defer_sends();
                recover_after_foreground_with_clock(&state, BACKGROUND_RECONNECT_AFTER.as_millis() as u64, |_| std::future::ready(())).await;
            }
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(reconnect_armed)).await.unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id != host {
                    continue;
                }
                ensure!(
                    !matches!(event.status, PairedHostConnectionStatus::Failed { .. }
                        | PairedHostConnectionStatus::Disconnected { .. }),
                    "routine foreground suspension must emit Connecting, never a failure or disconnect"
                );
                if event.status == PairedHostConnectionStatus::Connecting {
                    break;
                }
            }
            next_tick().await;
            ensure!(container.query_selector("[role='alert']").unwrap().is_none(),
                "routine suspension must not render a red technical error");
            ensure!(container.query_selector("[data-mobile-test='connection-banner-dot-reconnecting']").unwrap().is_some(),
                "foreground recovery must retain the compact pending indicator");
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{base}/control").into(),
                    &"POST".into(),
                    &"ready-after-abandoned-offer".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            let cold_start = unix_time_ms();
            resume_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id != host {
                    continue;
                }
                ensure!(!matches!(event.status, PairedHostConnectionStatus::Failed { .. }),
                    "an unanswered data channel from an abandoned tab must not block the fresh offer");
                if event.status == PairedHostConnectionStatus::Connected {
                    ensure!(event.connection_instance_id != Some(previous_instance),
                        "foreground recovery must establish a fresh transport epoch");
                    break;
                }
            }
            while !matches!(state.active_host_connection_status(), ConnectionStatus::Connected) {
                lines.recv().await.unwrap();
            }
            web_sys::console::info_1(&format!("Fresh RTC negotiation through host bootstrap: {} ms", unix_time_ms().saturating_sub(cold_start)).into());
            next_tick().await;
            ensure!(container.query_selector("[aria-label^='Connected,']").unwrap().is_some(),
                "the real host Welcome must restore the connected presentation");
            ensure!(container.query_selector("[role='alert']").unwrap().is_none(),
                "successful recovery must leave no stale suspension error");
            let reconnect_armed = pause_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            bridge::invalidate_host_connection(&host, bridge::ConnectionInvalidation::ProtocolViolation {
                message: "Regression protocol boundary violation".into(),
            }).unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(reconnect_armed)).await.unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && let PairedHostConnectionStatus::Retrying { message } = event.status {
                    ensure!(message.contains("Regression protocol boundary violation"),
                        "a genuine protocol violation must retain its diagnostic cause");
                    break;
                }
            }
            next_tick().await;
            ensure!(container.query_selector("[data-mobile-test='connection-banner-dot-retrying']").unwrap().is_some()
                && container.text_content().unwrap().contains("Regression protocol boundary violation"),
                "a genuine protocol violation must still render its cause");
            ensure!(container.query_selector("[data-mobile-test='connection-banner-dot-reconnecting']").unwrap().is_none(),
                "genuine errors must not be disguised as Connecting");
            let after = IndexedDbHostStore.get(&host).await.unwrap().unwrap();
            ensure!(
                (before.managed) == (after.managed),
                "Connection boundary result changed"
            );
            ensure!(
                (before.psk_keychain_key_id) == (after.psk_keychain_key_id),
                "Connection boundary result changed"
            );
            configure(&format!("{endpoint}/unanswered"));
            resume_reconnect.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{endpoint}/unanswered/publish-started").into(),
                    &"GET".into(), &"".into(),
                ).unwrap(),
            )).await.unwrap();
            crate::native::handle_intent(&state, mobile_shell_types::native::NativeIntent::Background);
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(Some(
                unix_time_ms() - BACKGROUND_RECONNECT_AFTER.as_millis() as u64,
            )));
            crate::native::handle_intent(&state, mobile_shell_types::native::NativeIntent::Foreground);
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{endpoint}/unanswered/publish-started").into(),
                    &"GET".into(), &"".into(),
                ).unwrap(),
            )).await.unwrap();
            next_tick().await;
            ensure!(container.query_selector("[data-mobile-test='connection-banner-dot-retrying']").unwrap().is_some()
                && container.text_content().unwrap().contains("Regression protocol boundary violation"),
                "foreground interruption of a pending retry must preserve the already observed real failure");
            // The interruption republished that failure; await the next one.
            while statuses.try_recv().is_ok() {}
            bridge::reconnect_paired_host(&host).await.unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                http.call3(
                    &wasm_bindgen::JsValue::NULL,
                    &format!("{endpoint}/unanswered/publish-started").into(),
                    &"GET".into(),
                    &"".into(),
                )
                .unwrap(),
            ))
            .await
            .unwrap();
            let expire = js_sys::Reflect::get(&clock.0, &"expire".into())
                .unwrap()
                .dyn_into::<js_sys::Function>()
                .unwrap();
            expire.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            loop {
                let event = statuses.recv().await.unwrap();
                if event.local_host_id == host
                    && let PairedHostConnectionStatus::Retrying { message } = event.status
                {
                    ensure!(
                        message == "The host did not answer.",
                        "The visible failure should be the concise cause, not a retry paragraph"
                    );
                    ensure!(
                        !message.contains("revoked"),
                        "Connection DOM boundary assertion failed"
                    );
                    break;
                }
            }
            next_tick().await;
            ensure!(
                container
                    .query_selector("[data-mobile-test='connection-banner-dot-reconnecting']")
                    .unwrap()
                    .is_none(),
                "Connection DOM boundary assertion failed"
            );
            ensure!(
                container
                    .query_selector("[data-mobile-test='connection-banner-repair']")
                    .unwrap()
                    .is_none(),
                "silence is not rejected authorization"
            );
            ensure!(
                (IndexedDbHostStore
                    .list()
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|record| owned.contains(&record.local_host_id))
                    .count())
                    == (3),
                "Connection boundary result changed"
            );
            // A Shortcut run from another app finds the actor retrying behind
            // that failure. It must outlast failed attempts, naming the cause
            // only once its window closes, and reach bootstrap when the host
            // comes back.
            let control = |mode: &str| {
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(
                    http.call3(
                        &wasm_bindgen::JsValue::NULL,
                        &format!("{base}/control").into(),
                        &"POST".into(),
                        &mode.into(),
                    )
                    .unwrap(),
                ))
            };
            control("unavailable").await.unwrap();
            configure(&base);
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(Some(
                unix_time_ms() - BACKGROUND_RECONNECT_AFTER.as_millis() as u64,
            )));
            let mut outcomes = Vec::new();
            for host_returns in [false, true] {
                while statuses.try_recv().is_ok() {}
                let shortcut = crate::quick_launch::bootstrapped_stream(&state, &host, "Studio");
                tokio::pin!(shortcut);
                let mut failures = 0;
                while failures < 2 {
                    tokio::select! {
                        result = &mut shortcut => return Err(format!(
                            "the Shortcut gave up after {failures} failed attempts: {result:?}"
                        )),
                        event = statuses.recv() => {
                            let event = event.expect("connection actor status subscription");
                            if event.local_host_id == host
                                && matches!(event.status, PairedHostConnectionStatus::Retrying { .. })
                            {
                                failures += 1;
                            }
                        }
                    }
                }
                if host_returns {
                    control("ready").await.unwrap();
                } else {
                    expire.call0(&wasm_bindgen::JsValue::NULL).unwrap();
                }
                outcomes.push(shortcut.await);
            }
            let stream = outcomes.pop().unwrap();
            ensure!(
                outcomes == [Err("Could not connect to Studio: Relay service temporarily unavailable".to_owned())],
                "a Shortcut whose window closes must name the last failure"
            );
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(None));
            let stream = stream?;
            ensure!(
                state.host_stream_untracked(&host).as_ref() == Some(&stream)
                    && state.host_bootstrap_applied_for_current_stream_untracked(&host),
                "the Shortcut must resolve on the freshly bootstrapped host stream"
            );
            // A long suspension can leave a host Connected on a dead transport.
            // The unanswered probe must replace it, and the Shortcut must
            // resolve only on the replacement, never on the suspended stream.
            let suspended_instance = state.active_connection_instance_ids.get_untracked()[&host];
            while statuses.try_recv().is_ok() {}
            while lines.try_recv().is_ok() {}
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(Some(
                unix_time_ms() - BACKGROUND_RECONNECT_AFTER.as_millis() as u64,
            )));
            let stalled_write = bridge::test_defer_sends();
            let relaunch = crate::quick_launch::bootstrapped_stream(&state, &host, "Studio");
            tokio::pin!(relaunch);
            let mut stalled_write = Some(stalled_write);
            let relaunched = loop {
                tokio::select! {
                    result = &mut relaunch => break result,
                    event = statuses.recv() => {
                        let event = event.expect("connection actor status subscription");
                        if event.local_host_id == host
                            && event.status == PairedHostConnectionStatus::Connecting
                        {
                            stalled_write.take();
                        }
                    }
                    _ = lines.recv() => {}
                }
            };
            drop(stalled_write);
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(None));
            let relaunched = relaunched?;
            ensure!(
                relaunched != stream
                    && state.host_stream_untracked(&host) == Some(relaunched)
                    && state.active_connection_instance_ids.get_untracked()[&host]
                        != suspended_instance,
                "a suspended Connected host must be replaced before the Shortcut uses it"
            );
            bridge::disconnect_paired_host(&host).await.unwrap();
            Ok(())
        }
        .await;
        unlisten.remove();
        unlisten_lines.remove();
        drop(handle);
        container.remove();
        for host in owned {
            bridge::forget_paired_host(&host).await.unwrap();
        }
        if had_config {
            js_sys::Reflect::set(&window, &"__TYDE_MOBILE_SERVICE__".into(), &previous_config)
                .unwrap();
        } else {
            js_sys::Reflect::delete_property(&window, &"__TYDE_MOBILE_SERVICE__".into()).unwrap();
        }
        drop(clock);
        restore_loader_boundary();
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }

    async fn exercise_native_autosave(
        root: &HtmlElement,
        input: &web_sys::HtmlTextAreaElement,
    ) -> Result<(), String> {
        let flow = js_sys::Function::new_with_args(
            "root,input",
            r#"return (async () => {
                const key = 'input-recovery:"native-baseline-host"';
                const request = req => new Promise((resolve, reject) => {
                    req.onsuccess = () => resolve(req.result);
                    req.onerror = () => reject(req.error);
                });
                const db = await request(indexedDB.open('tyde-mobile'));
                const read = async () => JSON.parse(await request(
                    db.transaction('paired_hosts').objectStore('paired_hosts').get(key)
                ));
                const navigate = detail => window.dispatchEvent(new CustomEvent('tyde-native-intent', {detail}));
                const edit = text => {
                    input.value = text;
                    input.dispatchEvent(new Event('input', {bubbles:true}));
                };
                const retry = () => root.querySelector('[data-mobile-test=recovery-retry]');
                const saved = Promise.withResolvers(), failed = Promise.withResolvers(), retried = Promise.withResolvers();
                const sessions = Promise.withResolvers(), rejected = Promise.withResolvers(), retained = Promise.withResolvers();
                const held = Promise.withResolvers(), edited = Promise.withResolvers();
                const interrupted = Promise.withResolvers(), corrected = Promise.withResolvers();
                let saves = 0, retries = 0, admissions = 0, failedRetention = false;
                const observer = new MutationObserver(() => {
                    if (!retry()) return;
                    failed.resolve();
                    if (failedRetention && root.querySelector('[role=alert]')?.textContent.includes('Message not sent'))
                        interrupted.resolve();
                    if (admissions && !root.querySelector('[data-mobile-test=session-resume]:disabled'))
                        rejected.resolve();
                });
                observer.observe(root, {childList:true, subtree:true, characterData:true, attributes:true, attributeFilter:['disabled']});
                const put = IDBObjectStore.prototype.put;
                try {
                    IDBObjectStore.prototype.put = function(value, k) {
                        const req = Reflect.apply(put, this, arguments);
                        if (k !== key) return req;
                        const {text, tab, pending} = JSON.parse(value), tx = this.transaction;
                        if (pending.length && tab === 'Agents') {
                            if (!text) req.onsuccess = () => {
                                edit(pending.length === 1 ? 'Next draft' : 'Later edit');
                                tx.abort();
                            };
                            else if (text === 'Later edit' && !failedRetention) req.onsuccess = () => {
                                failedRetention = true;
                                edit('Newest edit');
                                tx.abort();
                            };
                            else if (text === 'Baseline paired draft') tx.addEventListener('complete', edited.resolve);
                            else tx.addEventListener('complete', pending.length === 1 ? held.resolve : corrected.resolve);
                        } else if (pending.length) {
                            if (++admissions > 1) rejected.reject(Error('Replayed a failed admission'));
                            else req.onsuccess = () => {
                                if (!root.querySelectorAll('[data-mobile-test=session-resume]')[1].disabled)
                                    rejected.reject(Error('Both Resume actions must overlap'));
                                tx.abort();
                            };
                        } else if (tab === 'Sessions') {
                            tx.addEventListener('complete', admissions ? retained.resolve : sessions.resolve);
                        } else if (text === 'First edit') {
                            req.onsuccess = () => { edit('Newer edit'); tx.abort(); };
                        } else if (text === 'Newer edit') {
                            saves++;
                            tx.addEventListener('complete', saved.resolve);
                        } else if (text === 'Interrupted edit') {
                            req.onsuccess = () => tx.abort();
                        } else if (text === 'Baseline paired draft') {
                            retries++;
                            tx.addEventListener('complete', retried.resolve);
                        }
                        return req;
                    };
                    edit('First edit');
                    await Promise.race([saved.promise, failed.promise]);
                    if (retry() || (await read()).text !== 'Newer edit')
                        throw Error('The newer draft must autosave without a stale Retry alert');
                    navigate('background');
                    navigate('agents');
                    await read();
                    edit('Interrupted edit');
                    await failed.promise;
                    if (saves !== 1) throw Error('Background or tab reselection rewrote the saved draft');
                    if (retry().textContent !== 'Retry save'
                        || input.value !== 'Interrupted edit' || (await read()).text !== 'Newer edit'
                        || !root.querySelector('[role=alert]').textContent.includes('Couldn’t save changes on this device'))
                        throw Error('Retry must explain a real failure and preserve both drafts');
                    edit('Baseline paired draft');
                    retry().click();
                    retry().click();
                    await retried.promise;
                    if ((await read()).text !== input.value || retry())
                        throw Error('Retry must save the visible draft and clear the alert');

                    navigate('sessions');
                    await sessions.promise;
                    if (retries !== 1) throw Error('Overlapping retries must save the latest edit once');
                    const buttons = root.querySelectorAll('[data-mobile-test=session-resume]');
                    if (buttons.length !== 2) throw Error('Both sessions must be resumable');
                    buttons.forEach(button => button.click());
                    await rejected.promise;
                    if ((await read()).pending.length || !root.querySelector('[role=alert]').textContent.includes('Couldn’t resume'))
                        throw Error('Both unsent requests must be rejected before reaching storage or transport');
                    retry().click();
                    await retained.promise;
                    const journal = await read();
                    if (retry() || journal.pending.length || journal.text !== 'Baseline paired draft')
                        throw Error('Retry must retain the draft without restoring unsent requests as uncertain');

                    navigate('agents');
                    await read();
                    root.querySelector('[data-mobile-test=chat-send]').click();
                    await held.promise;
                    const afterSend = await read();
                    const card = root.querySelector('[data-mobile-test=pending-submission]');
                    if (retry() || afterSend.text !== 'Next draft' || afterSend.pending.length !== 1
                        || afterSend.pending[0].state !== 'NotSent' || afterSend.pending[0].text !== 'Baseline paired draft'
                        || !card?.textContent.includes('Couldn’t save') || !root.querySelector('[role=alert]').textContent.includes('Message not sent'))
                        throw Error('Keeping a rejected message with a newer draft must resolve the save alert, not blame the connection');
                    root.querySelector('[data-mobile-test=mobile-shell-error-dismiss]').click();
                    root.querySelector('[data-mobile-test=chat-send]').click();
                    await interrupted.promise;
                    retry().click();
                    await corrected.promise;
                    const latest = await read();
                    if (retry() || latest.text !== 'Newest edit' || latest.text !== input.value
                        || latest.pending.length !== 2 || latest.pending[1].text !== 'Next draft'
                        || latest.pending.some(item => item.state !== 'NotSent'))
                        throw Error('Retry after an interrupted recovery save must keep both unsent messages and the newest edit');
                    edit('Baseline paired draft');
                    await edited.promise;
                    if ((await read()).text !== input.value) throw Error('Autosave must resume without another Retry');
                } finally {
                    observer.disconnect();
                    IDBObjectStore.prototype.put = put;
                    db.close();
                }
            })()"#,
        );
        let done = flow
            .call2(&wasm_bindgen::JsValue::NULL, root, input)
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(done))
            .await
            .map_err(|error| format!("Native autosave: {error:?}"))?;
        Ok(())
    }

    #[wasm_bindgen_test]
    async fn native_tabs_retain_mounted_draft_selection_and_search_without_web_navigation() {
        use mobile_shell_types::native::{NATIVE_BRIDGE_VERSION, NativeIntent};
        crate::components::test_styles::ensure_styles_loaded();
        let _sends = bridge::test_capture_sends();
        let window = web_sys::window().unwrap();
        let native = js_sys::Object::new();
        js_sys::Reflect::set(&native, &"version".into(), &NATIVE_BRIDGE_VERSION.into()).unwrap();
        js_sys::Reflect::set(
            &native,
            &"backSurfaceVersion".into(),
            &mobile_shell_types::native::NATIVE_BACK_SURFACE_VERSION.into(),
        )
        .unwrap();
        let post = js_sys::Function::new_with_args(
            "endpoint,payload",
            "if (endpoint === 'presentation') {const p=JSON.parse(payload);this.presentations.push(p);window.dispatchEvent(new CustomEvent('test-native-presentation',{detail:p}));} return Promise.resolve(null)",
        );
        js_sys::Reflect::set(&native, &"post".into(), &post).unwrap();
        js_sys::Reflect::set(&native, &"presentations".into(), &js_sys::Array::new()).unwrap();
        js_sys::Reflect::set(&native, &"chatHeaderOwner".into(), &"client".into()).unwrap();
        js_sys::Reflect::set(&native, &"rootStatusOwner".into(), &"shell".into()).unwrap();
        js_sys::Reflect::set(&native, &"chatDockOwner".into(), &"shell".into()).unwrap();
        js_sys::Reflect::set(&native, &"activityRail".into(), &true.into()).unwrap();
        install_loader_boundary();
        js_sys::Reflect::set(&window, &"__tydeNativeHost".into(), &native).unwrap();
        let state = AppState::new();
        let host = fixture_host("native-navigation-host", "Native host");
        let host_id = host.local_host_id.clone();
        let mounted_state = state.clone();
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted_state);
            view! { <AppSurface /> }
        });
        // Wasm panics do not unwind. Restore the platform boundary before reporting failures.
        let mut result: Result<(), String> = async {
            let check = |condition: bool, message: &str| {
                if condition { Ok(()) } else { Err(message.to_owned()) }
            };
            let find = |selector: &str| -> Result<web_sys::Element, String> {
                container.query_selector(selector)
                    .map_err(|_| "Invalid navigation test selector".to_owned())?
                    .ok_or_else(|| format!("Missing native navigation control: {selector}"))
            };
            let projected = || -> Result<mobile_shell_types::native::NativePresentation, String> {
                let values = js_sys::Reflect::get(&native, &"presentations".into())
                    .map_err(|_| "Native presentations are unavailable")?;
                let values = js_sys::Array::from(&values);
                serde_wasm_bindgen::from_value(values.get(values.length().saturating_sub(1)))
                    .map_err(|_| "Native presentation is invalid".into())
            };
            let navigate = |intent: NativeIntent| -> Result<(), String> {
                let options = web_sys::CustomEventInit::new();
                options.set_detail(&serde_wasm_bindgen::to_value(&intent).map_err(|_| "Invalid native intent")?);
                let event = web_sys::CustomEvent::new_with_event_init_dict("tyde-native-intent", &options)
                    .map_err(|_| "Could not create native intent")?;
                window.dispatch_event(&event).map_err(|_| "Could not dispatch native intent")?;
                Ok(())
            };
            next_tick().await;
            check(state.native_chat_dock_owner.get_untracked()
                == Some(mobile_shell_types::native::NativeChatDockOwner::Shell)
                && projected()?.chat_dock_owner == Some(mobile_shell_types::native::NativeChatDockOwner::Shell),
                "The mounted client acknowledges the shell's explicit dock ownership")?;
            // Keep the installed-shell acceptance below; exercise the new dock after it.
            state.native_chat_dock_owner.set(None);
            install_page_visibility_recovery(state.clone());
            PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(None));
            js_sys::Function::new_no_args(r#"
                const old = Object.getOwnPropertyDescriptor(document, 'hidden');
                try {
                    Object.defineProperty(document, 'hidden', {configurable:true, value:true});
                    document.dispatchEvent(new Event('visibilitychange'));
                } finally {
                    if (old) Object.defineProperty(document, 'hidden', old);
                    else delete document.hidden;
                }
            "#).call0(&wasm_bindgen::JsValue::NULL).unwrap();
            check(PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.get().is_none()),
                "Document visibility must not be a second native lifecycle producer")?;
            navigate(NativeIntent::Background)?;
            check(PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.get().is_some()),
                "UIKit background owns native connection recovery")?;
            navigate(NativeIntent::Foreground)?;
            check(PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.get().is_none()),
                "UIKit foreground consumes the native recovery interval")?;
            next_tick().await;
            check(container.query_selector("[data-mobile-test='bottom-nav']").unwrap().is_none(),
                "Only native packaging suppresses web global navigation")?;
            check(!projected()?.workspace, "Onboarding must not expose native workspace navigation")?;
            let onboarding = find(".onboarding-view .shell-flow")?;
            check(onboarding.get_bounding_client_rect().width() <= 512.0,
                "Large-screen native onboarding stays bounded")?;
            let paste = container.query_selector_all(".onboarding-actions button").unwrap().item(1).unwrap();
            check(paste.text_content().unwrap_or_default().trim() == "Paste link", "Native pairing uses concise link terminology")?;
            let instructions = find(".native-onboarding-steps")?;
            let scan = find(".onboarding-actions button")?;
            check(scan.get_bounding_client_rect().top() - instructions.get_bounding_client_rect().bottom() >= 24.0,
                "Primary action must be separated from onboarding guidance")?;
            // Source21 iPad39 rendered edge-to-edge picker/link actions and two focus rims.
            // Keep the same real screens/controls while comparing native styling with browser CSS.
            let app = find(".mobile-app")?;
            for width in [320, 390, 820, 1180] {
                app.set_attribute("style", &format!("position:relative;width:{width}px;height:700px")).unwrap();
                state.app_mode.set(AppMode::Workspace);
                state.paired_hosts.set(vec![host.clone()]);
                next_tick().await;
                let picker = find(".picker-view .shell-flow")?;
                let action = find(".picker-pair-another")?;
                let picker_width = picker.get_bounding_client_rect().width();
                check(picker_width > 0.0 && picker_width <= 512.0 && picker_width <= f64::from(width),
                    "Native host picker keeps a compact-responsive bounded column")?;
                check((picker.get_bounding_client_rect().left() + picker_width / 2.0
                    - (app.get_bounding_client_rect().left() + f64::from(width) / 2.0)).abs() < 1.0,
                    "Native host picker content is balanced around its window center")?;
                check(action.get_bounding_client_rect().width() <= picker_width
                    && action.get_bounding_client_rect().height() >= 44.0,
                    "Host pairing actions stay within the column and remain touch usable")?;
                state.app_mode.set(AppMode::Pairing(crate::state::PairingScreen::ManualPaste));
                next_tick().await;
                let flow = find(".pairing-view .shell-flow")?;
                let field = find("textarea[aria-label='Pairing link']")?;
                let button = find(".pairing-view button.ui-button-primary")?;
                let computed = |element: &web_sys::Element, property: &str| {
                    window.get_computed_style(element).unwrap().unwrap().get_property_value(property).unwrap()
                };
                app.remove_attribute("data-native-host").unwrap();
                next_tick().await;
                let browser_width = flow.get_bounding_client_rect().width();
                let browser_font = computed(&field, "font");
                app.set_attribute("data-native-host", "").unwrap();
                next_tick().await;
                let native_width = flow.get_bounding_client_rect().width();
                check(native_width > 0.0 && native_width <= 512.0
                    && (width < 820 || native_width < browser_width),
                    "Native pairing must bound the same full-width layout observed on the old browser-style iPad screen")?;
                check((flow.get_bounding_client_rect().left() + native_width / 2.0
                    - (app.get_bounding_client_rect().left() + f64::from(width) / 2.0)).abs() < 1.0,
                    "Native pairing shares the centered onboarding/host-picker column")?;
                check(computed(&field, "font") == browser_font,
                    "Native pairing preserves existing theme font and size roles")?;
                let before_focus = computed(&field, "box-shadow");
                field.unchecked_ref::<HtmlElement>().focus().unwrap();
                next_tick().await;
                // CSS keeps computed width independent of outline-style:none; assert paint.
                check(computed(&field, "outline-style") == "none" && computed(&field, "box-shadow") != before_focus,
                    "Native pairing editing has one visible contiguous focus rim, not a second offset outline")?;
                check(button.get_bounding_client_rect().height() >= 44.0
                    && button.get_bounding_client_rect().top() - field.get_bounding_client_rect().bottom() >= 16.0,
                    "Bounded pairing retains separated, touch-friendly primary actions")?;
                field.unchecked_ref::<HtmlElement>().blur().unwrap();
                app.remove_attribute("data-native-host").unwrap();
                next_tick().await;
                check(flow.get_bounding_client_rect().width() == browser_width,
                    "Native column styling does not change the browser/PWA layout")?;
                app.set_attribute("data-native-host", "").unwrap();
            }
            app.remove_attribute("style").unwrap();
            state.app_mode.set(AppMode::Workspace);
            state.paired_hosts.set(vec![host.clone(), fixture_host("native-unselected-other", "Other host")]);
            state.connection_statuses.update(|statuses| {
                statuses.insert(host_id.clone(), ConnectionStatus::NeedsAction {
                    code: protocol::MobileAccessErrorCode::ServiceAuthRequired,
                    message: "Sign in again".into(),
                });
            });
            next_tick().await;
            check(state.active_local_host_id.get_untracked().is_none(),
                "The host chooser must exercise recovery before selection")?;
            let unselected_picker = find(".picker-view")?;
            find("[data-mobile-test='paired-host-sign-in']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let recovery = find("[data-mobile-test='native-auth-recovery']")?;
            check(recovery.get_bounding_client_rect().height() > 0.0,
                "Native sign-in failure must remain visible without a selected host")?;
            find("[data-mobile-test='pairing-auth-failed']")?;
            check(state.native_auth_recovery.with_untracked(|pending|
                pending.as_ref().is_some_and(|pending| pending.local_host_id == host_id)),
                "Recovery keeps the exact chooser host without selecting another")?;
            find("[data-mobile-test='native-auth-cancel']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(find(".picker-view")?.is_same_node(Some(&unselected_picker))
                && state.active_local_host_id.get_untracked().is_none()
                && state.native_auth_recovery.get_untracked().is_none()
                && !projected()?.modal,
                "Cancel restores the same unselected chooser and its navigation")?;
            state.connection_statuses.update(|statuses| { statuses.remove(&host_id); });
            state.paired_hosts.set(vec![host.clone()]);
            state.app_mode.set(AppMode::Pairing(crate::state::PairingScreen::Scanner));
            next_tick().await;
            let instruction = find("[data-mobile-test='pairing-scanner-instruction']")?;
            check(instruction.text_content().unwrap().contains("Settings → Mobile")
                && !instruction.text_content().unwrap().contains("phone")
                && !instruction.get_attribute("aria-label").unwrap().contains("phone"),
                "Native scan guidance names the real desktop QR location without assuming an iPhone")?;
            state.app_mode.set(AppMode::Workspace);
            state.active_local_host_id.set(Some(host_id.clone()));
            state.paired_hosts.set(vec![host]);
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
            state.heartbeat_round_trip_ms_by_host.update(|values| { values.insert(host_id.clone(), 47); });
            let previous_dock_owner = state.native_chat_dock_owner.get_untracked();
            navigate(NativeIntent::ChatDockShell)?;
            for destination in [NativeIntent::Home, NativeIntent::Agents, NativeIntent::Sessions, NativeIntent::Settings] {
                navigate(destination)?;
                next_tick().await;
                let root = projected()?;
                check(root.activity_rail.as_ref().is_some_and(|rail| rail.new_chat == Some(true) && rail.back_label.is_none()),
                    &format!("{} root: New Chat without Back (rail present: {}, compose: {:?})",
                        root.tab, root.activity_rail.is_some(), root.activity_rail.as_ref().and_then(|rail| rail.new_chat)))?;
                check(root.root_status_owner == Some(mobile_shell_types::native::NativeRootStatusOwner::Shell)
                    && root.root_connected_status.as_ref().and_then(|status| status.round_trip_ms) == Some(47)
                    && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() == 0.0,
                    "Home and Agents roots project healthy latency into native chrome without a second status band")?;
                if destination == NativeIntent::Home {
                    // No host bootstrap has landed: the old .home-grid selector matched the loading placeholder.
                    check(root.title == "Native host" && find(".home-hero")?.get_bounding_client_rect().height() == 0.0
                        && state.host_snapshot_pending()
                        && find("[data-mobile-test='home-loading']")?.get_bounding_client_rect().height() > 0.0,
                        "Home transfers host status to native chrome while its bootstrap placeholder stays visible")?;
                }
            }
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_some() && rail.new_chat.is_none()),
                "The host picker has rail Back but no New Chat")?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            check(projected()?.route == mobile_shell_types::native::NativeRoute::Root,
                "The rail Back action closes the host picker")?;
            navigate(NativeIntent::Home)?;
            state.native_root_status_owner.set(None);
            next_tick().await;
            check(projected()?.root_connected_status.is_none()
                && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() > 0.0
                && find(".home-hero")?.get_bounding_client_rect().height() > 0.0,
                "An installed shell without root-status ownership retains its existing native/body presentation")?;
            state.native_root_status_owner.set(Some(mobile_shell_types::native::NativeRootStatusOwner::Shell));
            next_tick().await;
            state.projects.set(vec![crate::state::ProjectInfo {
                local_host_id: host_id.clone(),
                project: protocol::Project {
                    id: protocol::ProjectId("entry-project".into()),
                    name: "Entry project".into(),
                    sort_order: 0,
                    source: protocol::ProjectSource::Standalone { roots: vec![] },
                },
            }]);
            let open_board = || -> Result<(), String> {
                find(".home-project-row")?.unchecked_into::<web_sys::HtmlElement>().click();
                Ok(())
            };
            let board = "[data-mobile-test='project-board']";
            let previous_project = state.active_project.get_untracked();
            next_tick().await;
            navigate(NativeIntent::ChatDockClient)?;
            state.draft_backend_override.set(Some(protocol::BackendKind::Claude));
            open_board()?;
            next_tick().await;
            check(projected()?.board_toolbar.is_none() && projected()?.activity_rail.is_none()
                && find("[data-mobile-test='project-board'] button")?.text_content().as_deref() == Some("Back"),
                "Horizontal bars keep the board's web actions")?;
            navigate(NativeIntent::ChatDockShell)?;
            next_tick().await;
            check(!crate::native::can_leave_workspace(&state),
                "Launch options still prevent switching hosts")?;
            check(projected()?.board_toolbar == Some(true)
                && projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_some() && rail.new_chat == Some(true))
                && find(board)?.text_content().is_some_and(|text| !text.contains("New agent") && !text.contains("Back"))
                && find("[data-mobile-test='project-board'] h1")?.text_content().as_deref() == Some("Entry project"),
                "The vertical shell takes both actions without losing the project heading")?;
            navigate(NativeIntent::NewChat)?;
            next_tick().await;
            check(projected()?.board_toolbar.is_none()
                && projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_some() && rail.new_chat.is_none())
                && projected()?.route == mobile_shell_types::native::NativeRoute::Chat
                && state.active_project.get().is_some_and(|project| project.project_id.0 == "entry-project")
                && !state.project_picker_open.get(),
                "Board Compose opens a draft for the board's project without asking again")?;
            check(state.draft_backend_override.get_untracked() == Some(protocol::BackendKind::Claude),
                "Rotating into the Duo rail and starting a chat keeps the selected backend")?;
            state.draft_backend_override.set(None);
            navigate(NativeIntent::Back)?;
            next_tick().await;
            check(projected()?.board_toolbar == Some(true), "Back from Compose returns to the same board")?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            check(projected()?.board_toolbar.is_none()
                && projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_none() && rail.new_chat == Some(true))
                && find(".home-project-row")?.get_bounding_client_rect().height() > 0.0,
                "Board Back returns to the project list with the root rail")?;
            state.agents.set([("entry-loose", "Loose agent", None),
                ("entry-project-agent", "Project agent", Some(protocol::ProjectId("entry-project".into())))]
                .into_iter().map(|(id, name, project_id)| crate::state::AgentInfo {
                    owner: None,
                    local_host_id: host_id.clone(),
                    agent_id: protocol::AgentId(id.into()),
                    name: name.into(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: protocol::BackendKind::Claude,
                    workspace_roots: vec![], project_id, parent_agent_id: None,
                    session_id: None, custom_agent_id: None, created_at_ms: 0,
                    instance_stream: protocol::StreamPath(format!("/agent/{id}")),
                    started: true, fatal_error: None, review_recipient: false,
                }).collect());
            next_tick().await;
            navigate(NativeIntent::Agents)?;
            state.open_agent_chat(crate::state::ActiveAgentRef {
                local_host_id: host_id.clone(), agent_id: protocol::AgentId("entry-project-agent".into()),
            });
            let held = bridge::LocalSubmissionId(810_000);
            state.hold_submission(crate::state::PendingSubmission {
                human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()), failure_reason: None,
                action: protocol::HumanInputAction::Send, local_submission_id: held,
                origin: state.mint_submission_origin(), local_host_id: host_id.clone(), connection_instance_id: None,
                spawn_payload: None, target: crate::state::SubmissionTarget::Agent(state.active_agent.get_untracked().unwrap().as_agent_ref()),
                text: "Held message".into(), images: Vec::new(), tool_response: None,
                state: crate::state::PendingSubmissionState::DeliveryUnknown,
            });
            state.set_chat_input("Keep this draft".into());
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_some() && rail.new_chat == Some(false)),
                "Existing chats have rail Back and Compose, but Compose must not discard edits")?;
            navigate(NativeIntent::NewChat)?;
            check(state.chat_input.get_untracked() == "Keep this draft",
                "A stale Compose activation cannot discard edits")?;
            state.set_chat_input(String::new());
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.new_chat == Some(true)),
                "A held message does not block New Chat once the composer is empty")?;
            navigate(NativeIntent::NewChat)?;
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_some() && rail.new_chat.is_none())
                && state.active_project.get_untracked().is_some_and(|project| project.project_id.0 == "entry-project"),
                "Chat Compose stays in the agent's project and does not show another Compose button")?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            check(state.active_agent.get_untracked().is_some_and(|agent| agent.agent_id.0 == "entry-project-agent"),
                "Back from the new draft returns to the prior chat")?;
            let held_text = find("[data-mobile-test='agent-pending-submissions'] [data-mobile-test='pending-submission-text']")?;
            check(held_text.text_content().as_deref() == Some("Held message")
                && held_text.get_bounding_client_rect().height() > 0.0
                && find("[data-mobile-test='agent-pending-submissions'] [data-mobile-test='pending-submission-edit']:enabled")?.get_bounding_client_rect().width() > 0.0,
                "Back shows the held message with an available Edit action")?;
            state.retire_submission_attempt(held);
            navigate(NativeIntent::Back)?;
            navigate(NativeIntent::Home)?;
            state.active_project.set(previous_project);
            navigate(NativeIntent::Agents)?;
            let swarm = crate::components::fixture_swarm();
            let swarm_id = swarm.id.clone();
            let post_id = protocol::SwarmPostId("rail-test".into());
            state.swarm_posts.update(|posts| {
                posts.insert((host_id.clone(), swarm_id.clone()), std::collections::HashMap::from([
                    (post_id.clone(), protocol::SwarmPost {
                        id: post_id, swarm_id: swarm_id.clone(), thread_id: protocol::SwarmThreadId("rail-test".into()),
                        board: protocol::SwarmBoard::Briefing, author: protocol::SwarmAuthor::Human,
                        publication_id: protocol::SwarmPublicationId("rail-test".into()), cursor: 1,
                        thread_seq: Some(1), thread_change: None, result: false, body: vec![], attachments: vec![],
                        images: vec![], round_id: protocol::SwarmRoundId("rail-test".into()), created_at_ms: 0,
                    })
                ]));
            });
            state.swarms_by_host.update(|hosts| {
                hosts.insert(host_id.clone(), std::collections::HashMap::from([(swarm_id.clone(), swarm)]));
            });
            next_tick().await;
            find("[data-mobile-test='agents-segment-swarms']")?.unchecked_into::<HtmlElement>().click();
            next_tick().await;
            find("[data-mobile-test='swarm-open']")?.unchecked_into::<HtmlElement>().click();
            next_tick().await;
            find("[data-mobile-test='swarm-thread']")?.unchecked_into::<HtmlElement>().click();
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.as_deref() == Some("Back to threads"))
                && container.query_selector("[data-mobile-test='swarm-back-to-board']").unwrap().is_none(),
                "The active Duo swarm thread moves Back out of the page and into the rail")?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            find("[data-mobile-test='swarm-thread']")?;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.as_deref() == Some("All swarms")),
                "One rail Back returns to the threads, not the swarm list")?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            find("[data-mobile-test='swarm-open']")?;
            check(projected()?.activity_rail.is_some_and(|rail| rail.back_label.is_none()),
                "The second rail Back returns to the swarm list and removes Back")?;
            state.swarms_by_host.update(|hosts| { hosts.remove(&host_id); });
            state.swarm_posts.update(|posts| { posts.remove(&(host_id.clone(), swarm_id)); });
            navigate(NativeIntent::Home)?;
            state.native_chat_dock_owner.set(previous_dock_owner);
            next_tick().await;
            for (layout, open) in [
                (NativeIntent::RegularLandscape, true),
                (NativeIntent::RegularLandscape, false),
                (NativeIntent::RegularWidth, false),
                (NativeIntent::CompactWidth, false),
            ] {
                navigate(layout)?;
                next_tick().await;
                for name in ["Loose agent", "Project agent"] {
                    navigate(NativeIntent::Home)?;
                    next_tick().await;
                    find(&format!("[data-mobile-test='home-recent-agent-row'][aria-label='Open chat with {name}']"))?
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let home_entry = projected()?;
                    check(home_entry.tab == mobile_shell_types::native::NativeTab::Agents
                        && home_entry.route == mobile_shell_types::native::NativeRoute::Chat
                        && home_entry.title == name,
                        "Home agent cards must select the same native Agents conversation destination")?;
                    let hierarchy = find("[data-mobile-test='agents-view']")?;
                    let chat = find("[data-mobile-test='chat-messages']")?;
                    let wide = layout == NativeIntent::RegularLandscape;
                    check(home_entry.sidebar_available == wide && home_entry.sidebar_open == open
                        && (hierarchy.get_bounding_client_rect().height() > 0.0 && hierarchy.closest("[inert]").unwrap().is_none()) == open
                        && chat.get_bounding_client_rect().height() > 0.0,
                        "Home entry preserves the layout and deliberate hierarchy visibility choice")?;
                    if open {
                        // This entry fixture has live rows; the later retained-draft phase clears them.
                        let list = find("[data-mobile-test='agents-list']")?.get_bounding_client_rect();
                        let row = find("[data-mobile-test='agent-row-idle']")?.get_bounding_client_rect();
                        check(row.width() >= list.width() - 1.0,
                            "Pinned hierarchy rows fill the available list width rather than shrink into cards")?;
                        let title = find("[data-mobile-test='chat-title']")?.get_bounding_client_rect();
                        let backend = find("[data-mobile-test='chat-subtitle']")?.get_bounding_client_rect();
                        check((title.bottom() - backend.bottom()).abs() < 8.0,
                            "An active agent's title and backend share the compact header line")?;
                        check(hierarchy.text_content().unwrap().contains("Entry project")
                            && hierarchy.get_bounding_client_rect().right() <= chat.get_bounding_client_rect().left(),
                            "Home entry shows the project/agent hierarchy to the left of the conversation")?;
                    }
                    let back = find("[data-mobile-test='chat-back']")?;
                    let back_bounds = back.get_bounding_client_rect();
                    let header = find(".chat-header")?.get_bounding_client_rect();
                    let backend = find("[data-mobile-test='chat-subtitle']")?.get_bounding_client_rect();
                    let latency = find(".chat-header [data-mobile-test='connection-banner-rtt']")?.get_bounding_client_rect();
                    check(back_bounds.width() >= 44.0 && back_bounds.height() >= 44.0
                        && back_bounds.top() >= header.top() && back_bounds.bottom() <= header.bottom(),
                        "Every agent chat has a visible touch-sized Back, including top-level expanded chats")?;
                    check(header.height() == 45.0 && header.top() == find(".mobile-content")?.get_bounding_client_rect().top()
                        && (latency.top() - backend.top()).abs() < 8.0
                        && latency.left() >= backend.right() && latency.left() - backend.right() <= 28.0
                        && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() == 0.0,
                        "Title, backend and healthy latency occupy one compact row with no separate status/header band")?;
                    back.dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    check(projected()?.tab == mobile_shell_types::native::NativeTab::Agents
                        && projected()?.route == mobile_shell_types::native::NativeRoute::Root
                        && hierarchy.get_bounding_client_rect().height() > 0.0
                        && !state.viewing_chat.get_untracked()
                        && hierarchy.query_selector("[aria-current='page']").unwrap().is_none(),
                        "Top-level Back returns to the unselected Agents list, never Home or a retained open chat")?;
                    find(&format!("[data-mobile-test='agents-view'] [aria-label='Open chat with {name}']"))?
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let mut repeated_entry = projected()?;
                    // Navigation generations differ; every rendered field must still match.
                    repeated_entry.navigation_revision = home_entry.navigation_revision;
                    repeated_entry.back_ready_revision = home_entry.back_ready_revision;
                    check(repeated_entry == home_entry,
                        "Home and Agents entry must emit identical native presentation")?;
                    if !open && wide {
                        navigate(NativeIntent::ToggleSidebar)?;
                        next_tick().await;
                        check(projected()?.sidebar_open && hierarchy.get_bounding_client_rect().height() > 0.0,
                            "A hidden Home-entry sidebar remains available to Show Agents")?;
                        navigate(NativeIntent::ToggleSidebar)?;
                        next_tick().await;
                    }
                }
                if open {
                    navigate(NativeIntent::ToggleSidebar)?;
                    next_tick().await;
                }
            }
            let native_ready = js_sys::Function::new_with_args("native", r#"
                return new Promise(resolve => {
                    const ready=p=>p?.back_destination&&p.back_ready_revision===p.navigation_revision;
                    if(ready(native.presentations.at(-1))){resolve();return;}
                    const observed=event=>{if(ready(event.detail)){window.removeEventListener('test-native-presentation',observed);resolve();}};
                    window.addEventListener('test-native-presentation',observed);
                });
            "#);
            let back_progress = |phase: mobile_shell_types::native::NativeBackPhase, progress: u32| -> Result<(), String> {
                let update = mobile_shell_types::native::NativeBackUpdate { version: mobile_shell_types::native::NATIVE_BACK_SURFACE_VERSION, phase, source_revision: projected()?.navigation_revision.ok_or("Missing acknowledged navigation revision")?, progress };
                let options = web_sys::CustomEventInit::new();
                options.set_detail(&serde_wasm_bindgen::to_value(&update).map_err(|_| "Invalid Back update")?);
                let event = web_sys::CustomEvent::new_with_event_init_dict("tyde-native-back", &options).map_err(|_| "Missing Back event")?;
                window.dispatch_event(&event).map_err(|_| "Back update failed")?;
                Ok(())
            };
            let exposed_parent = js_sys::Function::new_with_args("source,target,before,progress", r#"
                const pane = source.closest('.native-chat-pane');
                const rect = el => el.getBoundingClientRect();
                const p = rect(pane), s = rect(source), t = rect(target);
                const report = {
                    progress, pane: p.toJSON(), source: s.toJSON(), target: t.toJSON(),
                    paneTransform: getComputedStyle(pane).transform,
                    sourceTransform: getComputedStyle(source).transform,
                    targetTransform: getComputedStyle(target).transform,
                };
                console.log('Native nested Back geometry ' + JSON.stringify(report));
                const fail = message => { throw new Error(message + ': ' + JSON.stringify(report)); };
                const near = (a,b) => Math.abs(a-b) < 1;
                if (!near(p.left, before.left) || !near(p.width, before.width))
                    fail('The shared ancestor must stay fixed while its two conversations move');
                if (!near(s.left, before.left + progress * before.width))
                    fail('The outgoing conversation must receive exactly one progress translation');
                if (!near(t.left, before.left + (progress-1) * 0.3 * before.width)
                    || !near(t.width, before.width) || t.left > before.left || t.right < Math.min(s.left, before.right))
                    fail('The live parent must cover the entire exposed horizontal interval');
                const scroller = target.querySelector('.chat-messages');
                const clip = rect(scroller);
                // Inert/pointer-events exclude the preview from hit testing, not painting.
                // Change only hit-test eligibility synchronously, then restore it in finally.
                const inert = target.getAttribute('inert');
                const styles = [target, source].map(el => el.getAttribute('style'));
                try {
                    target.removeAttribute('inert');
                    for (const el of [target, source]) el.style.setProperty('pointer-events','auto','important');
                    let paintedText = false;
                    for (const content of target.querySelectorAll('[data-mobile-test="chat-message-content"]')) {
                        if (!content.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})) continue;
                        const range = document.createRange();
                        range.selectNodeContents(content);
                        for (const r of range.getClientRects()) {
                            const left = Math.max(r.left, clip.left, before.left);
                            const right = Math.min(r.right, clip.right, s.left, before.right);
                            const top = Math.max(r.top, clip.top, p.top);
                            const bottom = Math.min(r.bottom, clip.bottom, p.bottom);
                            if (right-left <= 2 || bottom-top <= 2) continue;
                            const hit = document.elementFromPoint((left+right)/2, (top+bottom)/2);
                            if (content.contains(hit)) paintedText = true;
                        }
                    }
                    if (!paintedText) fail('The exposed destination must contain visible, unclipped, unoccluded parent text');
                } finally {
                    if (inert !== null) target.setAttribute('inert',inert);
                    [target,source].forEach((el,i) => {
                        if (styles[i] === null) el.removeAttribute('style');
                        else el.setAttribute('style',styles[i]);
                    });
                }
            "#);
            // Actual server-emitted relationships drive a nested route, not tool text.
            let stream = protocol::StreamPath("/host/native-hierarchy".into());
            for (seq, id, parent) in [(0, "Navigation child", "entry-loose"), (1, "Navigation grandchild", "Navigation child")] {
                let mut child = fixture_user_agent(id, id);
                child.parent_agent_id = Some(protocol::AgentId(parent.into()));
                child.activity = protocol::AgentActivity::Thinking;
                child.origin = protocol::AgentOrigin::AgentControl;
                dispatch_envelope(&state, &host_id,
                    protocol::Envelope::from_payload(stream.clone(), FrameKind::NewAgent, seq, &child).unwrap());
            }
            for id in ["entry-loose", "Navigation child", "Navigation grandchild"] {
                let owner = crate::state::AgentRef { local_host_id: host_id.clone(), agent_id: protocol::AgentId(id.into()) };
                state.agent_loaded.update(|loaded| { loaded.insert(owner.clone()); });
                for index in 0..12 {
                    state.push_chat_message_entry(&owner, crate::state::ChatMessageEntry::new(protocol::ChatMessage {
                            inline_images: Vec::new(),
                            origin: None, message_id: None, timestamp: index,
                            sender: protocol::MessageSender::User,
                            content: format!("Live parent destination {id} row {index}\nA second line\nA third line"),
                            reasoning: None, tool_calls: Vec::new(), model_info: None,
                            token_usage: None, context_breakdown: None, images: None,
                        }));
                }
            }
            let other_host = LocalHostId("different-navigation-host".into());
            let mut collision = fixture_user_agent("entry-loose", "other-session");
            collision.name = "Wrong host parent".into();
            dispatch_envelope(&state, &other_host,
                protocol::Envelope::from_payload(stream, FrameKind::NewAgent, 0, &collision).unwrap());
            for layout in [NativeIntent::RegularLandscape, NativeIntent::CompactWidth] {
                navigate(layout)?;
                navigate(NativeIntent::Back)?;
                next_tick().await;
                find("[data-mobile-test='agents-view'] [aria-label='Open chat with Loose agent']")?
                    .dyn_into::<HtmlElement>().unwrap().click();
                next_tick().await;
                for name in ["Navigation child", "Navigation grandchild"] {
                    find("[data-mobile-test='activity-toggle']")?.dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    find(&format!("[data-mobile-test='activity-agent'] [aria-label='Open chat with {name}']"))?
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    check(find("[data-mobile-test='chat-title']")?.text_content().as_deref() == Some(name),
                        "Opening a child enters its actual chat")?;
                }
                for parent in ["Navigation child", "Loose agent"] {
                    let back = find("[data-mobile-test='chat-back']")?;
                    check(back.get_attribute("aria-label").as_deref() == Some(format!("Back to {parent}").as_str())
                        && back.get_bounding_client_rect().width() >= 44.0,
                        "Nested Back names the same-host parent and remains visible")?;
                    wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(native_ready.call1(&wasm_bindgen::JsValue::NULL, &native).unwrap())).await.unwrap();
                    let before_agent = state.active_agent.get_untracked();
                    let before_stack = state.chat_back_stack.get_untracked();
                    let editor = find("[data-mobile-test='chat-input']")?.dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
                    editor.set_selection_range(0, 0).unwrap();
                    let original_dock_owner = state.native_chat_dock_owner.get_untracked();
                    navigate(NativeIntent::ChatDockShell)?;
                    next_tick().await;
                    let preview = projected()?.back_destination.ok_or("Missing canonical Back target")?;
                    let preview_dock = preview.chat_dock.ok_or("Missing canonical parent dock")?;
                    let expected_parent_back = if parent == "Navigation child" { "Back to Loose agent" } else { "Back to Agents" };
                    check(preview.title == parent && preview_dock.back_label == expected_parent_back
                        && preview_dock.connection_status.as_ref().and_then(|status| status.round_trip_ms) == Some(47)
                        && preview_dock.chat_actions
                        && preview_dock.sidebar_available == (layout == NativeIntent::RegularLandscape)
                        && !preview_dock.sidebar_open
                        && projected()?.root_connected_status.is_none()
                        && projected()?.chat_back_label.as_deref() == Some(format!("Back to {parent}").as_str()),
                        "A parent preview projects its own canonical Back/actions and host health, not the source label or root health")?;
                    let source = find(".chat-conversation-surface")?;
                    let source_before = source.get_bounding_client_rect();
                    back_progress(mobile_shell_types::native::NativeBackPhase::Progress, 500)?;
                    next_tick().await;
                    let inactive_modal = RwSignal::new(false);
                    let inactive_modal_source = Signal::derive(move || inactive_modal.get());
                    state.native_modal_sources.update(|sources| sources.push(inactive_modal_source));
                    next_tick().await;
                    state.native_modal_sources.update(|sources| sources.retain(|source| *source != inactive_modal_source));
                    next_tick().await;
                    let target = find(".native-parent-conversation")?;
                    check(target.get_bounding_client_rect().height() > 0.0
                        && target.text_content().unwrap_or_default().contains(parent)
                        && target.text_content().unwrap_or_default().contains("Live parent destination")
                        && source.get_bounding_client_rect().left() > source_before.left() + source_before.width() * 0.4
                        && state.active_agent.get_untracked() == before_agent
                        && state.chat_back_stack.get_untracked() == before_stack,
                        "Live inactive modal owners cannot reset the half-pop or commit its canonical parent")?;
                    let before = js_sys::Object::new();
                    for (name, value) in [("left", source_before.left()), ("right", source_before.right()), ("width", source_before.width())] {
                        js_sys::Reflect::set(&before, &name.into(), &value.into()).unwrap();
                    }
                    for progress in [250, 500, 750, 1000] {
                        back_progress(mobile_shell_types::native::NativeBackPhase::Progress, progress)?;
                        next_tick().await;
                        exposed_parent.call4(&wasm_bindgen::JsValue::NULL, &source, &target, &before, &(f64::from(progress) / 1000.0).into())
                            .map_err(|error| format!("Nested native destination paint failed: {error:?}"))?;
                    }
                    back_progress(mobile_shell_types::native::NativeBackPhase::Cancel, 0)?;
                    next_tick().await;
                    check(state.active_agent.get_untracked() == before_agent
                        && state.chat_back_stack.get_untracked() == before_stack
                        && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&editor)),
                        "Cancel retains the current route, canonical history and singleton editor")?;
                    check(projected()?.chat_back_label.as_deref() == Some(format!("Back to {parent}").as_str())
                        && projected()?.chat_dock_owner == Some(mobile_shell_types::native::NativeChatDockOwner::Shell),
                        "Cancelling a shell-dock Back keeps source ownership and source ancestry")?;
                    state.native_chat_dock_owner.set(original_dock_owner);
                    next_tick().await;
                    find("[data-mobile-test='chat-more']")?.dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    find("[data-mobile-test='chat-menu-rename']")?.dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    find("[data-mobile-test='chat-rename-input']")?.dyn_into::<web_sys::HtmlInputElement>().unwrap().set_value("Do not rename the parent");
                    state.native_chat_dock_owner.set(Some(mobile_shell_types::native::NativeChatDockOwner::Shell));
                    next_tick().await;
                    back_progress(mobile_shell_types::native::NativeBackPhase::Progress, 500)?;
                    next_tick().await;
                    back_progress(mobile_shell_types::native::NativeBackPhase::Complete, 1000)?;
                    next_tick().await;
                    check(container.query_selector("[data-mobile-test='chat-rename-input']").unwrap().is_none(),
                        "An agent-owned Rename edit cannot survive a completed parent Back")?;
                    check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&editor)),
                        "Completing parent Back retains the same editor node")?;
                    check(projected()?.route == mobile_shell_types::native::NativeRoute::Chat
                        && find("[data-mobile-test='chat-title']")?.text_content().as_deref() == Some(parent),
                        "Nested Back pops exactly one parent chat, never the list or a colliding host")?;
                    let committed = projected()?;
                    check(committed.chat_dock_owner == Some(mobile_shell_types::native::NativeChatDockOwner::Shell)
                        && committed.chat_back_label.as_deref() == Some(preview_dock.back_label.as_str())
                        && committed.chat_connection_status == preview_dock.connection_status
                        && committed.sidebar_available == preview_dock.sidebar_available
                        && committed.sidebar_open == preview_dock.sidebar_open
                        && committed.chat_actions == preview_dock.chat_actions
                        && committed.root_connected_status.is_none(),
                        "Completing nested Back commits exactly the previewed parent dock without moving chat health into root state")?;
                    state.native_chat_dock_owner.set(original_dock_owner);
                    next_tick().await;
                }
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(native_ready.call1(&wasm_bindgen::JsValue::NULL, &native).unwrap())).await.unwrap();
                back_progress(mobile_shell_types::native::NativeBackPhase::Progress, 1000)?;
                next_tick().await;
                let row = find("[data-mobile-test='agents-view'] [data-mobile-test='agent-row-idle']")?;
                let before_commit = row.get_bounding_client_rect();
                let root_health = projected()?.back_destination.ok_or("Missing Agents Back target")?.connected_status;
                check(projected()?.root_connected_status.is_none()
                    && root_health.as_ref().and_then(|status| status.round_trip_ms) == Some(47),
                    "Preparing Agents carries root health only in the destination projection")?;
                back_progress(mobile_shell_types::native::NativeBackPhase::Complete, 1000)?;
                next_tick().await;
                let after_commit = row.get_bounding_client_rect();
                check(projected()?.root_connected_status == root_health,
                    "The revealed root commits the exact health projected for its native heading")?;
                check((before_commit.top() - after_commit.top()).abs() < 0.5
                    && (before_commit.height() - after_commit.height()).abs() < 0.5,
                    "The revealed Agents row keeps its actual geometry across native Back commit")?;
                check(projected()?.route == mobile_shell_types::native::NativeRoute::Root
                    && projected()?.tab == mobile_shell_types::native::NativeTab::Agents,
                    "Back after the final parent lands at Agents")?;
            }
            // Restore the open-chat entry condition before the retained-draft journey.
            find("[data-mobile-test='agents-view'] [aria-label='Open chat with Loose agent']")?
                .dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            state.agents.set(vec![]);
            state.projects.set(vec![]);
            state.active_agent.set(None);
            navigate(NativeIntent::RegularLandscape)?;
            navigate(NativeIntent::ToggleSidebar)?;
            navigate(NativeIntent::CompactWidth)?;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            navigate(NativeIntent::Agents)?;
            state.draft_backend_override.set(Some(protocol::BackendKind::Claude));
            navigate(NativeIntent::ChatDockClient)?;
            next_tick().await;
            check(projected()?.activity_rail.is_none(), "Portrait uses the navigation bar")?;
            navigate(NativeIntent::RegularLandscape)?;
            navigate(NativeIntent::ChatDockShell)?;
            next_tick().await;
            check(projected()?.activity_rail.is_some_and(|rail| rail.new_chat == Some(true)),
                "Rotating Agents with a selected backend enables New Chat in the Duo rail")?;
            navigate(NativeIntent::NewChat)?;
            next_tick().await;
            check(projected()?.modal, "Project sheet must disable system navigation")?;
            navigate(NativeIntent::Settings)?;
            navigate(NativeIntent::Back)?;
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            check(projected()?.tab == mobile_shell_types::native::NativeTab::Agents && projected()?.modal,
                "Native tab and Back cannot navigate beneath a modal")?;
            find("[data-mobile-test='project-picker-none']")?
                .dyn_into::<HtmlElement>().map_err(|_| "Project action is not clickable")?.click();
            next_tick().await;
            check(!projected()?.modal, "Closing the sheet restores native navigation")?;
            let composer = find("[data-mobile-test='chat-input']")?
                .dyn_into::<web_sys::HtmlTextAreaElement>().map_err(|_| "Composer is not editable")?;
            navigate(NativeIntent::CompactWidth)?;
            state.native_chat_dock_owner.set(previous_dock_owner);
            next_tick().await;
            let attach = js_sys::Function::new_with_args("root", r#"
                return new Promise((resolve, reject) => {
                    const observer = new MutationObserver(() => {
                        if (root.querySelector('[data-mobile-test="chat-photo-tray"] img')) {
                            observer.disconnect(); resolve();
                        } else if (root.querySelector('[data-mobile-test="chat-photo-error"]')) {
                            observer.disconnect(); reject(new Error('Photo attachment failed'));
                        }
                    });
                    observer.observe(root, {childList:true, subtree:true, characterData:true});
                    const bytes = Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jXioAAAAASUVORK5CYII='), c => c.charCodeAt(0));
                    const transfer = new DataTransfer();
                    transfer.items.add(new File([bytes], 'draft.png', {type:'image/png'}));
                    const input = root.querySelector('[data-mobile-test="chat-photo-input"]');
                    input.files = transfer.files;
                    input.dispatchEvent(new Event('change', {bubbles:true}));
                });
            "#);
            let attached = attach.call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(attached))
                .await.map_err(|_| "Real DOM photo attachment failed")?;
            composer.set_value("Retained draft");
            composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            composer.set_selection_range(2, 7).unwrap();
            let photo = find("[data-mobile-test='chat-photo-tray'] img")?;
            let saved_hosts = state.paired_hosts.get_untracked();
            state.paired_hosts.update(|hosts| hosts.push(fixture_host("native-photo-other", "Other host")));
            let saved_text = state.chat_input.get_untracked();
            let saved_backend = state.draft_backend_override.get_untracked();
            state.set_chat_input(String::new());
            state.draft_backend_override.set(None);
            navigate(NativeIntent::Home)?;
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            find("[data-mobile-test='paired-host-open'][aria-label^='Open Other host,']")?
                .dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(state.active_local_host_id.get_untracked().as_ref() == Some(&host_id)
                && state.chat_images.get_untracked().len() == 1
                && find("[data-mobile-test='mobile-shell-error-banner']")?.text_content().unwrap_or_default()
                    .contains("Finish or save your current work"),
                "A photo-only draft blocks a real other-host Open without moving its attachment")?;
            state.mobile_shell_error.set(None);
            state.paired_hosts.set(saved_hosts);
            state.set_chat_input(saved_text);
            state.draft_backend_override.set(saved_backend);
            navigate(NativeIntent::Back)?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            // The photo-only probe deliberately replaced the field value; set
            // the baseline selection again before measuring navigation retention.
            composer.set_selection_range(2, 7).unwrap();

            state.draft_custom_agent_id.set(Some(protocol::CustomAgentId("retained-native-custom".into())));
            state.draft_session_settings.set(protocol::SessionSettingsValues(
                [("model".into(), protocol::SessionSettingValue::String("retained-native-model".into()))].into_iter().collect()));
            navigate(NativeIntent::Home)?;
            next_tick().await;
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            check(projected()?.route == mobile_shell_types::native::NativeRoute::Hosts,
                "Hosts must be a native navigation detail over the retained workspace")?;
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(native_ready.call1(&wasm_bindgen::JsValue::NULL, &native).unwrap())).await.unwrap();
            let chooser = find(".native-hosts-pane")?;
            let chooser_before = chooser.get_bounding_client_rect();
            let home = find(".home-view")?;
            check(home.get_bounding_client_rect().height() > 0.0,
                "Hosts keeps the actual Home destination laid out before an interactive pop")?;
            let before_projection = projected()?;
            back_progress(mobile_shell_types::native::NativeBackPhase::Progress, 500)?;
            next_tick().await;
            check(chooser.get_bounding_client_rect().left() > chooser_before.left() + chooser_before.width() * 0.4
                && home.get_bounding_client_rect().height() > 0.0 && projected()? == before_projection,
                "Native progress reveals live destination geometry without changing the logical route")?;
            back_progress(mobile_shell_types::native::NativeBackPhase::Cancel, 0)?;
            next_tick().await;
            check((chooser.get_bounding_client_rect().left() - chooser_before.left()).abs() < 1.0
                && projected()? == before_projection && composer.selection_start().unwrap() == Some(2)
                && composer.selection_end().unwrap() == Some(7),
                "Cancel returns the actual outgoing surface and preserves exact draft selection")?;
            back_progress(mobile_shell_types::native::NativeBackPhase::Progress, 1000)?;
            next_tick().await;
            let home_loading = home.query_selector("[data-mobile-test='home-loading']").unwrap().ok_or("Missing Home bootstrap placeholder")?;
            check(state.host_snapshot_pending() && home_loading.get_bounding_client_rect().height() > 0.0,
                "The unbootstrapped destination must render its actual loading content")?;
            let before_commit = home_loading.get_bounding_client_rect();
            back_progress(mobile_shell_types::native::NativeBackPhase::Complete, 1000)?;
            next_tick().await;
            check((home_loading.get_bounding_client_rect().top() - before_commit.top()).abs() < 0.5,
                "Hosts reveals actual Home loading content with destination-owned clearance before commit")?;
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            find("[data-mobile-test='paired-host-open']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                && composer.value() == "Retained draft"
                && composer.selection_start().unwrap() == Some(2) && composer.selection_end().unwrap() == Some(7)
                && find("[data-mobile-test='chat-photo-tray'] img")?.is_same_node(Some(&photo)),
                "Same-host Hosts/Back and Open trips retain the exact composer, selection and unsent photo")?;
            check(state.draft_backend_override.get_untracked() == Some(protocol::BackendKind::Claude)
                && state.draft_custom_agent_id.get_untracked() == Some(protocol::CustomAgentId("retained-native-custom".into()))
                && !state.draft_session_settings.get_untracked().0.is_empty(),
                "Same-host Open must preserve the draft's backend, custom agent and session settings")?;
            navigate(NativeIntent::Home)?;
            next_tick().await;
            navigate(NativeIntent::Hosts)?;
            next_tick().await;
            find(".picker-pair-another")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            find("[data-mobile-test='pairing-scanner-cancel']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                && composer.value() == "Retained draft"
                && composer.selection_start().unwrap() == Some(2) && composer.selection_end().unwrap() == Some(7)
                && find("[data-mobile-test='chat-photo-tray'] img")?.is_same_node(Some(&photo)),
                "Cancelling Pair another host must retain the same host's complete component-owned draft")?;
            navigate(NativeIntent::Sessions)?;
            next_tick().await;
            let search = find("[data-mobile-test='sessions-search']")?
                .dyn_into::<web_sys::HtmlInputElement>().map_err(|_| "Search is not editable")?;
            search.set_value("Retained search");
            search.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            navigate(NativeIntent::Settings)?;
            next_tick().await;
            let shell = find(".mobile-app")?.dyn_into::<HtmlElement>().unwrap();
            let saved_style = shell.style().css_text();
            let saved_statuses = state.connection_statuses.get_untracked();
            for (width, height) in [(320, 520), (386, 700), (820, 540), (1024, 768)] {
                shell.style().set_property("width", &format!("{width}px")).unwrap();
                shell.style().set_property("height", &format!("{height}px")).unwrap();
                navigate(if width >= 820 && width > height { NativeIntent::RegularLandscape }
                    else if width >= 820 { NativeIntent::RegularWidth } else { NativeIntent::CompactWidth })?;
                for status in [ConnectionStatus::Connected, ConnectionStatus::Disconnected] {
                    state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), status); });
                    for intent in [NativeIntent::Home, NativeIntent::Agents, NativeIntent::Sessions, NativeIntent::Settings] {
                        navigate(intent)?;
                        next_tick().await;
                        let content = find(".mobile-content")?;
                        // Root healthy status is rendered by UIKit, not an invented DOM rectangle.
                        // Its typed projection and absent band are guarded here; native geometry needs the custodian.
                        let toolbar_status = crate::native::chat_visible(&state)
                            && matches!(state.active_host_connection_status(), ConnectionStatus::Connected);
                        let native_root_status = crate::native::root_status_owned(&state)
                            && matches!(state.active_host_connection_status(), ConnectionStatus::Connected);
                        let hud = if native_root_status {
                            check(projected()?.root_connected_status.is_some()
                                && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() == 0.0,
                                "Healthy native root chrome reserves no redundant DOM status band")?;
                            None
                        } else if toolbar_status {
                            let header = find(".chat-header")?.get_bounding_client_rect();
                            let status = find(".chat-header [data-mobile-test='connection-banner-rtt']")?.get_bounding_client_rect();
                            check(status.height() > 0.0 && status.top() >= header.top() && status.bottom() <= header.bottom()
                                && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() == 0.0,
                                "Healthy feedback stays inside the visible client chat toolbar at every width")?;
                            Some(status)
                        } else {
                            let banner = find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect();
                            check(banner.height() > 0.0 && content.get_bounding_client_rect().top() >= banner.bottom(),
                                "Recovery feedback reserves layout space above content")?;
                            Some(banner)
                        };
                        let controls = content.query_selector_all("button,input,textarea,select,a,[role='button'],[role='option']").unwrap();
                        for index in 0..controls.length() {
                            let control = controls.item(index).unwrap().dyn_into::<web_sys::Element>().unwrap();
                            // Prepared Agents search measured (-72,8,200,48) under the opaque outgoing
                            // pane. Inert destination controls are not user-active HUD collision targets.
                            if control.closest("[inert]").unwrap().is_some() { continue; }
                            let bounds = control.get_bounding_client_rect();
                            if let Some(hud) = &hud
                                && bounds.width() > 0.0 && bounds.height() > 0.0 {
                                check(bounds.right() <= hud.left() || bounds.left() >= hud.right()
                                    || bounds.bottom() <= hud.top() || bounds.top() >= hud.bottom(),
                                    &format!("Native connection feedback overlaps tag={} test={:?} control=({}, {}, {}, {}) hud=({}, {}, {}, {})",
                                        control.tag_name(), control.get_attribute("data-mobile-test"),
                                        bounds.left(), bounds.top(), bounds.right(), bounds.bottom(),
                                        hud.left(), hud.top(), hud.right(), hud.bottom()))?;
                            }
                        }
                    }
                }
            }
            shell.style().set_css_text(&saved_style);
            state.connection_statuses.set(saved_statuses);
            navigate(NativeIntent::CompactWidth)?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer)),
                "Native tab switches must not remount the composer")?;
            check(composer.value() == "Retained draft", "Native tab switch preserves draft text")?;
            find("[data-mobile-test='chat-photo-tray'] img")?;
            check(composer.selection_start().unwrap() == Some(2) && composer.selection_end().unwrap() == Some(7),
                "Native tab switch preserves editor selection")?;
            crate::actions::native_sign_in_and_reconnect(state.clone(), host_id.clone(), bridge::AuthProvider::Apple);
            next_tick().await;
            find("[data-mobile-test='native-auth-recovery']")?;
            find("[data-mobile-test='native-auth-cancel']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer)) && composer.value() == "Retained draft",
                "A failed native sign-in must not dispose the retained composer")?;
            check(composer.selection_start().unwrap() == Some(2) && composer.selection_end().unwrap() == Some(7),
                "Cancelling auth recovery preserves editor selection")?;
            navigate(NativeIntent::RegularLandscape)?;
            next_tick().await;
            let agents = find("[data-mobile-test='agents-view']")?;
            let width = agents.get_bounding_client_rect().width();
            let pane = find(".native-agents-pane")?;
            let workspace = find(".native-workspace")?;
            check(width >= 280.0, &format!(
                "Wide hierarchy remains touch usable: content={width}, pane={}, workspace={}, hidden={}, columns={}",
                pane.get_bounding_client_rect().width(), workspace.get_bounding_client_rect().width(),
                pane.has_attribute("hidden"), window.get_computed_style(&workspace).unwrap().unwrap()
                    .get_property_value("grid-template-columns").unwrap()
            ))?;
            let project_id = protocol::ProjectId("sidebar-project".into());
            state.projects.set(vec![crate::state::ProjectInfo {
                local_host_id: host_id.clone(),
                project: protocol::Project {
                    id: project_id.clone(),
                    name: "Sidebar project".into(),
                    sort_order: 0,
                    source: protocol::ProjectSource::Standalone { roots: vec![] },
                },
            }]);
            let agent_id = protocol::AgentId("sidebar-agent".into());
            state.agents.set(vec![crate::state::AgentInfo {
                owner: None,
                local_host_id: host_id.clone(),
                agent_id: agent_id.clone(),
                name: "Sidebar task".into(),
                origin: protocol::AgentOrigin::User,
                backend_kind: protocol::BackendKind::Claude,
                workspace_roots: vec![], project_id: Some(project_id.clone()), parent_agent_id: None,
                session_id: None, custom_agent_id: None, created_at_ms: 0,
                instance_stream: protocol::StreamPath("/agent/sidebar-agent".into()),
                started: true, fatal_error: None, review_recipient: false,
            }]);
            let lane = |id: &str, name: &str, position| protocol::BoardLane {
                keep_working: false,
                id: protocol::BoardLaneId(id.into()), name: name.into(), position, instructions: None,
            };
            let card_id = protocol::BoardCardId("sidebar-card".into());
            let board_snapshot = protocol::BoardStatePayload {
                project_id: project_id.clone(), version: 1, customized: true, live_agents: vec![],
                lanes: vec![lane("active", "In Progress", 0), lane("done", "Done", 1)],
                cards: vec![protocol::BoardCard {
                    id: card_id.clone(), agent_id: agent_id.clone(), session_id: None,
                    title: "Sidebar task".into(), retained: false, position: 0, version: 0, history: vec![],
                    location: protocol::BoardLocation::Lane {
                        project_id, lane_id: protocol::BoardLaneId("active".into()),
                    },
                }],
                navigation: vec![protocol::BoardCardNavigation {
                    card_id, target: protocol::BoardNavigationTarget::Live { agent_id },
                }],
            };
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(protocol::StreamPath("/test/sidebar-board".into()),
                    FrameKind::BoardState, 0, &board_snapshot).unwrap());
            next_tick().await;
            let project_heading = find("[data-mobile-test='agent-project-heading'] button")?;
            check(project_heading.text_content().as_deref() == Some("Sidebar project")
                && project_heading.get_bounding_client_rect().height() >= 44.0,
                "The plain project name has a touch-sized target")?;
            project_heading.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let board = "[data-mobile-test='project-board']";
            let done_lane = "section[aria-label='Done']";
            check(state.active_tab.get_untracked() == MobileTab::Home
                && container.query_selector_all(board).unwrap().length() == 1
                && find(done_lane)?.get_bounding_client_rect().height() > 0.0
                && find(board)?.text_content().unwrap().contains("Sidebar task")
                && (find(board)?.get_bounding_client_rect().width() - workspace.get_bounding_client_rect().width()).abs() < 1.0
                && agents.get_bounding_client_rect().height() == 0.0
                && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                && composer.value() == "Retained draft",
                "Tapping a project in Agents flips to its full Home board and keeps the draft")?;
            find("[data-mobile-test='board-filter-toggle']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let popover = find("[data-mobile-test='board-filter-popover']")?;
            let options = popover.query_selector_all("input").unwrap();
            let done = options.item(1).unwrap().dyn_into::<web_sys::HtmlInputElement>().unwrap();
            check(options.length() == 2 && done.checked()
                && options.item(0).unwrap().dyn_into::<web_sys::HtmlInputElement>().unwrap().checked()
                && popover.get_bounding_client_rect().right() <= workspace.get_bounding_client_rect().right(),
                "The lane checklist opens on screen with every lane checked")?;
            done.click();
            next_tick().await;
            check(container.query_selector(done_lane).unwrap().is_none()
                && find(board)?.text_content().unwrap().contains("Sidebar task")
                && find("[data-mobile-test='board-total-count']")?.text_content().as_deref() == Some("1"),
                "Hiding a lane leaves other cards and the total count intact")?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(agents.get_bounding_client_rect().height() > 0.0,
                "Returning to Agents shows the agent list rather than a board")?;
            state.board_project.set(None);
            state.chat_origin_tab.set(MobileTab::Home);
            next_tick().await;
            find("[data-mobile-test='agent-project-heading'] button")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(!crate::native::chat_visible(&state)
                && find(board)?.get_bounding_client_rect().height() > 0.0
                && container.query_selector(done_lane).unwrap().is_none(),
                "Reopening shows the board over a chat started from Home and keeps its lane selection")?;
            navigate(NativeIntent::CompactWidth)?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(agents.get_bounding_client_rect().height() > 0.0
                && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                && composer.value() == "Retained draft",
                "Returning to Agents on a phone shows the list, not the chat left on Home, and keeps its draft")?;
            navigate(NativeIntent::RegularLandscape)?;
            navigate(NativeIntent::Home)?;
            next_tick().await;
            find("[data-mobile-test='board-filter-toggle']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            find("[data-mobile-test='board-filter-popover'] label:last-child input")?
                .dyn_into::<web_sys::HtmlInputElement>().unwrap().click();
            next_tick().await;
            check(find(done_lane)?.get_bounding_client_rect().height() > 0.0,
                "Checking a hidden lane immediately restores it")?;
            state.board_project.set(None);
            state.chat_origin_tab.set(MobileTab::Agents);
            state.viewing_chat.set(true);
            navigate(NativeIntent::Agents)?;
            state.agents.set(vec![]);
            state.projects.set(vec![]);
            state.native_chat_header_owner.set(None);
            next_tick().await;
            check(projected()?.chat_header_owner.is_none(),
                "Without a transfer the client must not acknowledge ownership to the shell")?;
            check(find("[data-mobile-test='chat-title']")?.get_bounding_client_rect().height() == 0.0,
                "The immutable v6 shell retains header ownership without an explicit transfer")?;
            state.native_chat_header_owner.set(Some(mobile_shell_types::native::NativeChatHeaderOwner::Client));
            next_tick().await;
            check(projected()?.chat_header_owner == Some(mobile_shell_types::native::NativeChatHeaderOwner::Client),
                "The loaded client acknowledges the ownership it actually renders")?;
            // Updated acceptance retains Back even beside the pinned Agents list.
            check(find("[data-mobile-test='chat-back']")?.get_bounding_client_rect().height() >= 44.0
                && find("[data-mobile-test='chat-back']")?.get_bounding_client_rect().width() >= 44.0,
                "Pinned agents retain an independent visible, touch-sized Back control")?;
            let agents_header = find("[data-mobile-test='agents-view'] .view-header")?;
            check(agents_header.get_bounding_client_rect().height() == 0.0,
                "The pinned hierarchy is untitled; search is its top control")?;
            check(find("[data-mobile-test='chat-title']")?.get_bounding_client_rect().height() > 0.0
                && find(".chat-header")?.get_bounding_client_rect().height() == 45.0,
                "A draft chat retains its compact heading without inventing a backend")?;
            find("[data-mobile-test='chat-more']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let settings = find("[data-mobile-test='chat-menu-session-settings']")?;
            check(settings.get_attribute("role").as_deref() == Some("menuitem")
                && settings.get_bounding_client_rect().width() >= 44.0
                && settings.get_bounding_client_rect().height() >= 44.0,
                "The actual header More menu exposes touch-sized Session settings separately from Send actions")?;
            settings.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(find("[data-mobile-test='session-settings-sheet']")?.get_bounding_client_rect().height() > 0.0
                && state.session_settings_open.get_untracked() && projected()?.modal,
                "Header Session settings opens the existing modal sheet")?;
            find("[data-mobile-test='session-settings-done']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(!state.session_settings_open.get_untracked() && !projected()?.modal
                && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                && composer.value() == "Retained draft",
                "Closing Session settings restores the exact retained composer")?;
            let saved_connection_statuses = state.connection_statuses.get_untracked();
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
            state.heartbeat_round_trip_ms_by_host.update(|round_trips| { round_trips.insert(host_id.clone(), 47); });
            next_tick().await;
            let toolbar = find(".chat-header")?.get_bounding_client_rect();
            let healthy = find(".chat-header [data-mobile-test='connection-banner-rtt']")?;
            let healthy_bounds = healthy.get_bounding_client_rect();
            check(healthy.text_content().as_deref() == Some("47 ms")
                && healthy_bounds.top() >= toolbar.top() && healthy_bounds.bottom() <= toolbar.bottom()
                && find("[data-mobile-test='connection-banner']")?.get_bounding_client_rect().height() == 0.0,
                "Healthy typed RTT belongs inside the chat toolbar, not above the pinned hierarchy")?;
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Disconnected); });
            next_tick().await;
            check(find("[data-mobile-test='connection-banner-reconnect']")?.get_bounding_client_rect().height() >= 44.0
                && container.query_selector(".chat-header [data-mobile-test='connection-banner-rtt']").unwrap().is_none(),
                "A disconnected host keeps global recovery and removes healthy toolbar feedback")?;
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
            state.native_chat_dock_owner.set(Some(mobile_shell_types::native::NativeChatDockOwner::Shell));
            next_tick().await;
            for selector in ["[data-mobile-test='chat-back']", "[data-mobile-test='chat-sidebar-toggle']", "[data-mobile-test='chat-more']"] {
                check(find(selector)?.get_bounding_client_rect().height() == 0.0,
                    "Shell-owned dock actions and latency must not also appear in the chat title")?;
            }
            check(container.query_selector(".chat-connection-status").unwrap().is_none(),
                "Shell dock owns the only healthy status surface")?;
            let dock = projected()?;
            check(dock.chat_back_label.as_deref() == Some(state.chat_back_label().as_str())
                && dock.chat_connection_status.as_ref().and_then(|status| status.round_trip_ms) == Some(47)
                && dock.root_connected_status.is_none(),
                "The dock receives canonical Back ancestry and selected-host heartbeat, not title text or root status")?;
            let header_bounds = find(".chat-header")?.get_bounding_client_rect();
            let chat_bounds = find("[data-mobile-test='chat-view']")?.get_bounding_client_rect();
            let sidebar_bounds = find(".native-agents-pane")?.get_bounding_client_rect();
            check(header_bounds.height() == 45.0 && (header_bounds.left() - chat_bounds.left()).abs() < 1.0
                && (header_bounds.right() - chat_bounds.right()).abs() < 1.0
                && (sidebar_bounds.top() - chat_bounds.top()).abs() < 1.0,
                "Only chat has a compact title; the untitled Agents sidebar keeps its full height")?;
            state.heartbeat_round_trip_ms_by_host.update(|values| { values.insert(host_id.clone(), 71); });
            next_tick().await;
            check(projected()?.chat_connection_status.as_ref().and_then(|status| status.round_trip_ms) == Some(71)
                && composer.value() == "Retained draft",
                "Live dock latency updates without replacing the retained composer")?;
            composer.set_selection_range(2, 7).unwrap();
            for pending_status in [ConnectionStatus::Connecting, ConnectionStatus::Bootstrapping] {
                state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), pending_status); });
                next_tick().await;
                let wire = serde_json::to_value(projected()?).map_err(|error| error.to_string())?;
                check(wire["chat_connection_status"]["phase"] == "pending"
                    && wire["chat_connection_status"]["round_trip_ms"].is_null()
                    && projected()?.root_connected_status.is_none(),
                    "Connecting and Bootstrapping project explicit pending without stale RTT or root status")?;
                check(!projected()?.modal
                    && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                    && composer.value() == "Retained draft"
                    && composer.selection_start().unwrap() == Some(2) && composer.selection_end().unwrap() == Some(7)
                    && find(".chat-header")?.get_bounding_client_rect().height() == header_bounds.height()
                    && find("[data-mobile-test='chat-view']")?.get_bounding_client_rect().top() == chat_bounds.top(),
                    "Pending connection leaves the native dock interactive and preserves chat geometry, draft and selection")?;
                state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
                next_tick().await;
            }
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::UpdateRequired {
                host_protocol: protocol::PROTOCOL_VERSION + 1, app_protocol: protocol::PROTOCOL_VERSION, release_version: None,
            }); });
            next_tick().await;
            check(projected()?.chat_connection_status.is_none() && !projected()?.modal
                && find("[data-mobile-test='connection-banner-update-required']")?.get_bounding_client_rect().height() > 0.0,
                "Terminal incompatibility stays actionable, never healthy or pending dock feedback")?;
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
            state.heartbeat_round_trip_ms_by_host.update(|values| { values.remove(&host_id); });
            next_tick().await;
            let wire = serde_json::to_value(projected()?).map_err(|error| error.to_string())?;
            check(wire["chat_connection_status"]["phase"] == "connected"
                && wire["chat_connection_status"]["round_trip_ms"].is_null() && !projected()?.modal,
                "Connected without RTT remains explicitly connected, never pending")?;
            state.heartbeat_round_trip_ms_by_host.update(|values| { values.insert(host_id.clone(), 71); });
            next_tick().await;
            navigate(NativeIntent::SessionSettings)?;
            next_tick().await;
            let sidebar_open = state.native_sidebar_open.get_untracked();
            navigate(NativeIntent::Back)?;
            navigate(NativeIntent::ToggleSidebar)?;
            navigate(NativeIntent::SendActions)?;
            navigate(NativeIntent::SessionSettings)?;
            navigate(NativeIntent::RenameAgent)?;
            navigate(NativeIntent::CloseAgent)?;
            next_tick().await;
            check(projected()?.modal && state.viewing_chat.get_untracked()
                && sidebar_open == state.native_sidebar_open.get_untracked()
                && !state.chat_send_menu_open.get_untracked()
                && state.native_chat_action.get_untracked().is_none()
                && find("[data-mobile-test='session-settings-sheet']")?.get_bounding_client_rect().height() > 0.0,
                "Session settings excludes dock Back/sidebar and every overflow action without changing the chat")?;
            find("[data-mobile-test='session-settings-done']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let sidebar_choice = state.native_sidebar_open.get_untracked();
            for (layout, sidebar_available) in [(NativeIntent::CompactWidth, false), (NativeIntent::RegularWidth, false), (NativeIntent::RegularLandscape, true)] {
                navigate(layout)?;
                next_tick().await;
                check(projected()?.sidebar_available == sidebar_available
                    && state.native_sidebar_open.get_untracked() == sidebar_choice
                    && find("[data-mobile-test='chat-back']")?.get_bounding_client_rect().height() == 0.0
                    && find("[data-mobile-test='chat-more']")?.get_bounding_client_rect().height() == 0.0
                    && find(".chat-header")?.get_bounding_client_rect().height() == 45.0
                    && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer)),
                    "Resizing preserves dock ownership, compact chat title, sidebar choice and the same editor")?;
            }
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Disconnected); });
            next_tick().await;
            check(projected()?.chat_connection_status.is_none()
                && find("[data-mobile-test='connection-banner-reconnect']")?.get_bounding_client_rect().height() > 0.0,
                "Disconnected host clears dock health and retains the existing recovery action")?;
            state.connection_statuses.update(|statuses| { statuses.insert(host_id.clone(), ConnectionStatus::Connected); });
            navigate(NativeIntent::ChatDockClient)?;
            next_tick().await;
            let horizontal_header = find(".chat-header")?.get_bounding_client_rect();
            let horizontal_status = find(".chat-header-actions [data-mobile-test='connection-banner-rtt']")?;
            check(horizontal_header.height() == 45.0
                && find("[data-mobile-test='chat-back']")?.get_bounding_client_rect().height() >= 44.0
                && find("[data-mobile-test='chat-more']")?.get_bounding_client_rect().height() >= 44.0
                && horizontal_status.text_content().as_deref() == Some("71 ms")
                && horizontal_status.get_bounding_client_rect().right() <= horizontal_header.right()
                && container.query_selector(".chat-header-center .chat-connection-status").unwrap().is_none()
                && projected()?.chat_connection_status.is_none(),
                "A horizontal bar keeps one compact chat-local header, with live latency at its action edge, not inside the title")?;
            navigate(NativeIntent::RegularWidth)?;
            let original_layout = shell.style().css_text();
            shell.style().set_property("width", "669px").unwrap();
            shell.style().set_property("--native-chat-status-right", "124px").unwrap();
            next_tick().await;
            let shared_row = find(".chat-header")?.get_bounding_client_rect();
            let more = find("[data-mobile-test='chat-more']")?.get_bounding_client_rect();
            let latency = horizontal_status.get_bounding_client_rect();
            check(projected()?.chat_status_row_height == Some(45)
                && shared_row.height() == 45.0 && more.right() <= shared_row.right() - 124.0
                && more.width() >= 44.0 && latency.width() > 0.0 && latency.right() <= more.left()
                && find("[data-mobile-test='chat-title']")?.get_bounding_client_rect().right() <= latency.left()
                && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer)),
                "The Duo chat row keeps its title, latency and menu clear of the system clock")?;
            shell.style().set_css_text(&original_layout);
            navigate(NativeIntent::RegularLandscape)?;
            navigate(NativeIntent::ChatDockShell)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-back']")?.get_bounding_client_rect().height() == 0.0
                && projected()?.chat_connection_status.as_ref().and_then(|status| status.round_trip_ms) == Some(71)
                && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer)),
                "UIKit's vertical-bar notification returns actions/status to the dock without remounting chat")?;
            state.native_chat_dock_owner.set(None);
            state.connection_statuses.set(saved_connection_statuses);
            next_tick().await;
            // Photos now live beside the draft; give this menu-route check a real speech action.
            let mut speech_settings = settings_model::HostSettings::default();
            speech_settings.voice.dictation_enabled = true;
            state.host_settings_by_host.update(|settings| { settings.insert(host_id.clone(), speech_settings); });
            state.voice_capabilities_by_host.update(|caps| {
                caps.insert(host_id.clone(), protocol::VoiceCapabilitiesPayload::for_connection(false, true, false));
            });
            next_tick().await;
            navigate(NativeIntent::SendActions)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-send-menu']")?.get_bounding_client_rect().height() > 0.0,
                "The native More menu reaches the same composer actions without a hold")?;
            find("[data-mobile-test='chat-send-menu-backdrop']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let retained_agent = state.active_agent.get_untracked();
            let filter = find("[data-mobile-test='agents-search']")?
                .dyn_into::<web_sys::HtmlInputElement>().map_err(|_| "Agent filter is not editable")?;
            filter.set_value("Retained filter");
            filter.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            let transcript = find("[data-mobile-test='chat-messages']")?;
            for (intent, expected_open, expected_available) in [
                (NativeIntent::ToggleSidebar, false, true),
                (NativeIntent::RegularWidth, false, false),
                (NativeIntent::CompactWidth, false, false),
                (NativeIntent::RegularLandscape, false, true),
                (NativeIntent::ToggleSidebar, true, true),
                (NativeIntent::RegularWidth, false, false),
                (NativeIntent::RegularLandscape, true, true),
                (NativeIntent::CompactWidth, false, false),
                (NativeIntent::RegularLandscape, true, true),
            ] {
                if intent == NativeIntent::ToggleSidebar {
                    let toggle = find("[data-mobile-test='chat-sidebar-toggle']")?;
                    check(toggle.get_bounding_client_rect().height() >= 44.0,
                        "The visible toolbar offers a touch-usable sidebar toggle even when the hierarchy is closed")?;
                    toggle.dyn_into::<HtmlElement>().unwrap().click();
                } else {
                    navigate(intent)?;
                }
                next_tick().await;
                check(container.query_selector("[data-mobile-test='chat-sidebar-toggle']").unwrap().is_some() == expected_available,
                    "Only layouts with an available hierarchy render its toggle")?;
                let presentation = projected()?;
                // A prepared Back destination is laid out but inert behind the active chat.
                let visible = agents.get_bounding_client_rect().height() > 0.0
                    && agents.closest("[inert]").unwrap().is_none();
                check(visible == expected_open && presentation.sidebar_open == expected_open,
                    "Toggle closes/reopens the hierarchy and layout changes preserve the user's choice")?;
                check(presentation.sidebar_available == expected_available,
                    "Only expanded landscape offers the pinned hierarchy")?;
                check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&composer))
                    && composer.value() == "Retained draft"
                    && state.active_agent.get_untracked() == retained_agent
                    && find("[data-mobile-test='chat-messages']")?.is_same_node(Some(&transcript))
                    && find("[data-mobile-test='agents-search']")?.is_same_node(Some(&filter))
                    && filter.value() == "Retained filter",
                    "Layout and sidebar transitions retain composer, transcript, selection and filter DOM")?;
            }
            let swarm = crate::components::fixture_swarm();
            state.swarms_by_host.update(|hosts| {
                hosts.insert(host_id.clone(), std::collections::HashMap::from([(swarm.id.clone(), swarm)]));
            });
            next_tick().await;
            find("[data-mobile-test='agents-segment-swarms']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(filter.get_bounding_client_rect().height() == 0.0,
                "The Agents filter is not offered for the unrelated Swarms list")?;
            find("[data-mobile-test='agents-segment-agents']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(find("[data-mobile-test='agents-search']")?.is_same_node(Some(&filter))
                && filter.value() == "Retained filter" && filter.get_bounding_client_rect().height() >= 44.0,
                "Returning to Agents restores its retained, touch-usable filter")?;
            filter.set_value("");
            filter.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            state.swarms_by_host.update(|hosts| { hosts.remove(&host_id); });
            state.session_settings_open.set(true);
            next_tick().await;
            navigate(NativeIntent::ToggleSidebar)?;
            next_tick().await;
            check(projected()?.modal && projected()?.sidebar_open,
                "A modal blocks native sidebar navigation without losing its open state")?;
            state.session_settings_open.set(false);
            navigate(NativeIntent::CompactWidth)?;
            next_tick().await;
            check(agents.closest("[inert]").unwrap().is_some() && !projected()?.sidebar_open,
                "Compact chat has no competing global sidebar")?;
            navigate(NativeIntent::Sessions)?;
            next_tick().await;
            check(find("[data-mobile-test='sessions-search']")?.is_same_node(Some(&search)) && search.value() == "Retained search",
                "Native tabs retain the session filter control and its text")?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            navigate(NativeIntent::Back)?;
            next_tick().await;
            check(agents.get_bounding_client_rect().height() > 0.0, "Back reveals the retained Agents hierarchy")?;
            navigate(NativeIntent::NewChat)?;
            next_tick().await;
            find("[data-mobile-test='project-picker-none']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let fresh = find("[data-mobile-test='chat-input']")?
                .dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
            check(!fresh.is_same_node(Some(&composer)) && fresh.value().is_empty(),
                "An explicit new conversation owns a fresh complete composer")?;
            check(container.query_selector("[data-mobile-test='chat-photo-tray']").unwrap().is_none(),
                "A previous draft's photo must never transfer to a new conversation")?;

            state.draft_backend_override.set(Some(protocol::BackendKind::Claude));
            let hold_photo = js_sys::Function::new_with_args("root", r#"
                return new Promise(started => {
                    const original = File.prototype.arrayBuffer;
                    File.prototype.arrayBuffer = function() {
                        File.prototype.arrayBuffer = original;
                        return original.call(this).then(buffer => new Promise(finish => {
                            started(() => finish(buffer));
                        }));
                    };
                    const transfer = new DataTransfer();
                    transfer.items.add(new File(['photo'], 'pending.png', {type:'image/png'}));
                    const input = root.querySelector('[data-mobile-test="chat-photo-input"]');
                    input.files = transfer.files;
                    input.dispatchEvent(new Event('change', {bubbles:true}));
                });
            "#);
            let reading = hold_photo.call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
            let finish_read = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(reading))
                .await.map_err(|_| "Could not observe the pending photo read")?
                .dyn_into::<js_sys::Function>().map_err(|_| "Missing photo completion event")?;
            navigate(NativeIntent::Back)?;
            navigate(NativeIntent::NewChat)?;
            next_tick().await;
            find("[data-mobile-test='project-picker-none']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let after_pending_photo = find("[data-mobile-test='chat-input']")?;
            check(!after_pending_photo.is_same_node(Some(&fresh)), "A pending file read cannot retain the discarded composer")?;
            finish_read.call0(&wasm_bindgen::JsValue::NULL).unwrap();
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&after_pending_photo)) &&
                container.query_selector("[data-mobile-test='chat-photo-tray']").unwrap().is_none(),
                "Completing a discarded draft's read must not mutate the next composer")?;

            let host_stream = make_host_stream();
            state.host_streams.update(|streams| { streams.insert(host_id.clone(), host_stream.clone()); });
            reset_inbound_seq_for_host(&host_id);
            let mut settings = empty_host_settings();
            settings.default_backend = Some(protocol::BackendKind::Claude);
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::HostSettings, 0,
                    &protocol::HostSettingsPayload { settings, etag: Default::default(), configured_secrets: Vec::new() }).unwrap());
            next_tick().await;
            let new_composer = find("[data-mobile-test='chat-input']")?.dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
            new_composer.set_value("A new conversation request");
            new_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            // Flush the input-driven disabled binding before requesting the real button action.
            next_tick().await;
            let send = find("[data-mobile-test='chat-send']")?;
            check(!send.has_attribute("disabled"), "The entered new-chat draft must enable its actual Send button")?;
            send.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let creation = state.native_chat_destination.get_untracked().ok_or("New chat must own its explicit creation stream")?;
            check(creation.stream.spawn_parent().as_ref() == Some(&host_stream), "New chat must address its own connection's creation child")?;
            let current = fixture_user_agent("current-chat", "current-session");
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 1, &current).unwrap());
            next_tick().await;
            check(state.active_agent.get_untracked().is_none(), "Discovery alone is not a new-chat completion")?;
            let back = find("[data-mobile-test='chat-back']")?;
            check(back.get_bounding_client_rect().height() >= 44.0, "Compact client-owned chat exposes its actual Back control")?;
            back.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(!state.viewing_chat.get_untracked() && state.native_chat_destination.get_untracked().is_none(),
                "The visible Back cancels pending navigation to a creation without cancelling the creation itself")?;
            let published: protocol::AgentStartPayload = serde_json::from_value(serde_json::to_value(&current).unwrap()).unwrap();
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(creation.stream, FrameKind::AgentStart, 0, &published).unwrap());
            next_tick().await;
            check(!state.viewing_chat.get_untracked() && projected()?.route == mobile_shell_types::native::NativeRoute::Root,
                "Delayed creation publication cannot reopen a chat after visible Back")?;
            find("[data-mobile-test='agents-view'] [aria-label='Open chat with current-chat']")?
                .dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let current_composer = find("[data-mobile-test='chat-input']")?
                .dyn_into::<web_sys::HtmlTextAreaElement>().map_err(|_| "Current composer is not editable")?;
            current_composer.set_value("Current conversation draft");
            current_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            current_composer.set_selection_range(2, 7).unwrap();
            navigate(NativeIntent::Settings)?;
            next_tick().await;
            let background = fixture_user_agent("same-host-background-chat", "background-session");
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 2, &background).unwrap());
            next_tick().await;
            check(projected()?.tab == mobile_shell_types::native::NativeTab::Settings,
                "An unrelated same-host user-agent announcement must not navigate the current tab")?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&current_composer))
                && current_composer.value() == "Current conversation draft"
                && current_composer.selection_start().unwrap() == Some(2)
                && current_composer.selection_end().unwrap() == Some(7)
                && state.active_agent.get_untracked().as_ref().map(|active| &active.agent_id) == Some(&current.agent_id),
                "An unrelated same-host announcement must retain the exact conversation, draft control and editor selection")?;
            let agent_ref = crate::state::AgentRef { local_host_id: host_id.clone(), agent_id: current.agent_id.clone() };
            state.agent_loaded.update(|loaded| { loaded.insert(agent_ref.clone()); });
            for index in 0..30 {
                state.push_chat_message_entry(&agent_ref, crate::state::ChatMessageEntry::new(protocol::ChatMessage {
                        inline_images: Vec::new(),
                        origin: None, message_id: None, timestamp: index,
                        sender: protocol::MessageSender::User,
                        content: format!("Retained transcript row {index}\nA second line\nA third line"),
                        reasoning: None, tool_calls: Vec::new(), model_info: None,
                        token_usage: None, context_breakdown: None, images: None,
                    }));
            }
            next_tick().await;
            let scroller = find("[data-mobile-test='chat-messages']")?.dyn_into::<HtmlElement>().unwrap();
            scroller.set_scroll_top(200);
            scroller.dispatch_event(&web_sys::Event::new("scroll").unwrap()).unwrap();
            check(scroller.scroll_top() == 200, "The rendered transcript is genuinely scrollable")?;
            let saved_layout = shell.style().css_text();
            for (width, height, layout, sidebar) in [(951, 669, NativeIntent::RegularLandscape, true),
                (669, 951, NativeIntent::RegularWidth, false), (466, 678, NativeIntent::CompactWidth, false),
                (951, 669, NativeIntent::RegularLandscape, true)] {
                shell.style().set_property("width", &format!("{width}px")).unwrap();
                shell.style().set_property("height", &format!("{height}px")).unwrap();
                navigate(layout)?;
                next_tick().await;
                check(scroller.scroll_top() == 200
                    && find("[data-mobile-test='chat-input']")?.is_same_node(Some(&current_composer))
                    && current_composer.value() == "Current conversation draft"
                    && current_composer.selection_start().unwrap() == Some(2)
                    && current_composer.selection_end().unwrap() == Some(7)
                    && state.active_agent.get_untracked().as_ref().map(|agent| &agent.agent_id) == Some(&current.agent_id),
                    "DOM size changes retain the same selected conversation, scroll offset and draft selection")?;
                check((agents.get_bounding_client_rect().height() > 0.0
                    && agents.closest("[inert]").unwrap().is_none()) == sidebar,
                    "The DOM hierarchy is pinned only in expanded landscape")?;
                let send = find("[data-mobile-test='chat-send']")?.get_bounding_client_rect();
                let bounds = shell.get_bounding_client_rect();
                check(send.left() >= bounds.left() && send.right() <= bounds.right()
                    && send.top() >= bounds.top() && send.bottom() <= bounds.bottom(),
                    "Send remains inside the resized DOM viewport")?;
            }
            shell.style().set_css_text(&saved_layout);
            navigate(NativeIntent::CompactWidth)?;
            next_tick().await;
            navigate(NativeIntent::SendActions)?;
            next_tick().await;
            find("[data-mobile-test='chat-send-menu-ask-aside']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let fork = state.native_chat_destination.get_untracked().ok_or("Fork + send must own a creation stream even with another chat open")?;
            check(fork.source_agent.as_ref().map(|active| &active.agent_id) == Some(&current.agent_id), "Fork captures its actual source conversation")?;
            // Fork settlement is NewChat-scoped: it retains the source composer until publication.
            check(current_composer.value() == "Current conversation draft"
                && state.active_agent.get_untracked().as_ref().map(|active| &active.agent_id) == Some(&current.agent_id),
                "Pending Fork + send must retain its actual source conversation and complete draft")?;
            let fork_frames = bridge::test_sent_lines().into_iter()
                .filter_map(|line| serde_json::from_str::<protocol::Envelope>(&line).ok())
                .filter(|frame| frame.kind == FrameKind::SpawnAgent && frame.stream == fork.stream)
                .collect::<Vec<_>>();
            check(fork_frames.len() == 1 && matches!(fork_frames[0].parse_payload::<protocol::SpawnAgentPayload>().unwrap().params,
                protocol::SpawnAgentParams::Fork { from_session_id, prompt, .. }
                    if Some(&from_session_id) == current.session_id.as_ref() && prompt == "Current conversation draft"),
                "Fork + send must admit exactly one operation with the actual source session and complete text")?;
            current_composer.set_value("Draft written after the fork submission");
            current_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            current_composer.set_selection_range(2, 7).unwrap();
            let added = attach.call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(added))
                .await.map_err(|_| "Could not attach the source draft's new photo")?;
            let edited_photo = find("[data-mobile-test='chat-photo-tray'] img")?;
            let forked = fixture_user_agent("published-fork", "published-fork-session");
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(fork.stream.clone(), FrameKind::AgentStart, 0,
                    &serde_json::from_value::<protocol::AgentStartPayload>(serde_json::to_value(&forked).unwrap()).unwrap()).unwrap());
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 3, &forked).unwrap());
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&current_composer))
                && current_composer.value() == "Draft written after the fork submission"
                && current_composer.selection_start().unwrap() == Some(2)
                && current_composer.selection_end().unwrap() == Some(7)
                && find("[data-mobile-test='chat-photo-tray'] img")?.is_same_node(Some(&edited_photo))
                && state.active_agent.get_untracked().as_ref().map(|active| &active.agent_id) == Some(&current.agent_id),
                "The same non-superseded Fork completion must not discard later source text, selection or photos")?;
            // A separate explicit creation is then superseded by Resume.
            navigate(NativeIntent::SendActions)?;
            next_tick().await;
            find("[data-mobile-test='chat-send-menu-ask-aside']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let photo_fork = state.native_chat_destination.get_untracked().ok_or("A second explicit Fork owns its own operation")?;
            find(".chat-photo-remove")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let photo_forked = fixture_user_agent("published-photo-fork", "published-photo-fork-session");
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(photo_fork.stream, FrameKind::AgentStart, 0,
                    &serde_json::from_value::<protocol::AgentStartPayload>(serde_json::to_value(&photo_forked).unwrap()).unwrap()).unwrap());
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 4, &photo_forked).unwrap());
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&current_composer))
                && current_composer.value() == "Draft written after the fork submission"
                && container.query_selector("[data-mobile-test='chat-photo-tray']").unwrap().is_none()
                && state.active_agent.get_untracked().as_ref().map(|active| &active.agent_id) == Some(&current.agent_id),
                "A photo-only source edit must also retire automatic Fork navigation without changing its text or conversation")?;
            navigate(NativeIntent::SendActions)?;
            next_tick().await;
            find("[data-mobile-test='chat-send-menu-ask-aside']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let superseded_fork = state.native_chat_destination.get_untracked().ok_or("The later Fork owns a distinct operation before Resume")?;
            state.sessions.set(vec![crate::state::SessionInfo {
                local_host_id: host_id.clone(), summary: protocol::SessionSummary {
                    owner: None,
                    id: protocol::SessionId("requested-session".into()), backend_kind: protocol::BackendKind::Claude,
                    launch_profile_id: None, workspace_roots: Vec::new(), project_id: None,
                    alias: Some("Retained search".into()), user_alias: None, parent_id: None,
                    created_at_ms: 0, updated_at_ms: 0, message_count: 0, token_count: None, resumable: true,
                    compacted_from_session_id: None, compacted_to_session_id: None,
                    compacted_at_ms: None, compaction_summary_preview: None,
                },
            }]);
            navigate(NativeIntent::Sessions)?;
            next_tick().await;
            find("[data-mobile-test='session-resume']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(bridge::test_sent_lines().iter().any(|line| {
                serde_json::from_str::<protocol::Envelope>(line).is_ok_and(|frame| frame.kind == FrameKind::SpawnAgent)
            }), "The resume click must cross the production protocol-send seam")?;
            let resume = find("[data-mobile-test='session-resume']")?;
            check(resume.has_attribute("disabled") && resume.text_content().as_deref() == Some("Resuming…"),
                "An opening session must show that its Resume was accepted")?;
            check(projected()?.route == mobile_shell_types::native::NativeRoute::Root,
                "Pending session resume must not relabel the existing chat as its result")?;
            navigate(NativeIntent::Agents)?;
            next_tick().await;
            check(find("[data-mobile-test='chat-input']")?.is_same_node(Some(&current_composer)) &&
                current_composer.value() == "Draft written after the fork submission",
                "A pending session resume retains the current chat and its draft")?;
            let failed_creation = state.native_chat_destination.get_untracked().ok_or("Resume must retain its operation")?;
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(failed_creation.stream.clone(), FrameKind::CommandError, 0,
                    &protocol::CommandErrorPayload {
                        workbench_reason: None, context: None, request_id: None, stream: failed_creation.stream.clone(),
                        request_kind: FrameKind::SpawnAgent, operation: "resume".into(),
                        code: protocol::CommandErrorCode::Internal, message: "Session could not resume".into(), fatal: false,
                    }).unwrap());
            next_tick().await;
            check(projected()?.tab == mobile_shell_types::native::NativeTab::Agents &&
                current_composer.value() == "Draft written after the fork submission",
                "Failed resume leaves the original conversation intact")?;
            navigate(NativeIntent::Sessions)?;
            next_tick().await;
            check(find("[data-mobile-test='session-resume']")?.text_content().as_deref() == Some("Resume"),
                "A failed resume can be tried again")?;
            find("[data-mobile-test='session-resume']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let resumed = fixture_user_agent("resumed-chat", "requested-session");
            let resume_creation = state.native_chat_destination.get_untracked().ok_or("The second Resume owns a distinct stream")?;
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(superseded_fork.stream, FrameKind::AgentStart, 0,
                    &serde_json::from_value::<protocol::AgentStartPayload>(serde_json::to_value(&background).unwrap()).unwrap()).unwrap());
            check(state.native_chat_destination.get_untracked().as_ref().map(|target| &target.stream) == Some(&resume_creation.stream), "A superseded fork's publication cannot consume the later Resume destination")?;
            check(resume_creation.stream != failed_creation.stream, "Distinct requests cannot share a terminal stream")?;
            navigate(NativeIntent::Settings)?;
            next_tick().await;
            let published: protocol::AgentStartPayload = serde_json::from_value(serde_json::to_value(&resumed).unwrap()).unwrap();
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(resume_creation.stream, FrameKind::AgentStart, 0, &published).unwrap());
            next_tick().await;
            check(state.active_agent.get_untracked().as_ref().map(|active| &active.agent_id) == Some(&current.agent_id), "A publication receipt must wait for this subscriber's typed descriptor")?;
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 5, &resumed).unwrap());
            next_tick().await;
            check(projected()?.tab == mobile_shell_types::native::NativeTab::Settings
                && projected()?.route == mobile_shell_types::native::NativeRoute::Root,
                "A delayed resume keeps Settings visible rather than taking it over")?;
            navigate(NativeIntent::Sessions)?;
            next_tick().await;
            let resumed_projection = projected()?;
            check(resumed_projection.tab == mobile_shell_types::native::NativeTab::Sessions &&
                resumed_projection.route == mobile_shell_types::native::NativeRoute::Chat && resumed_projection.title == "resumed-chat",
                &format!("Only the matching server NewAgent commits the Sessions chat destination: tab={:?}, route={:?}, title_matches={}, pending={}",
                    resumed_projection.tab, resumed_projection.route, resumed_projection.title == "resumed-chat",
                    state.native_chat_destination.get_untracked().is_some()))?;
            let retry_owner = state.active_agent.get_untracked().ok_or("Missing current conversation")?;
            let retry_draft = "A newer draft must survive the older retry";
            current_composer.set_value(retry_draft);
            current_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
            let retry_edit = state.chat_edit_id.get_untracked();
            state.active_connection_instance_ids.update(|ids| { ids.insert(host_id.clone(), bridge::TEST_CONNECTION_INSTANCE_ID); });
            state.hold_submission(crate::state::PendingSubmission {
                human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()), failure_reason: None,
                action: protocol::HumanInputAction::Send, local_submission_id: bridge::LocalSubmissionId(800_000),
                origin: state.mint_submission_origin(), local_host_id: host_id.clone(), connection_instance_id: None,
                spawn_payload: Some(protocol::SpawnAgentPayload { launch_context: protocol::AgentLaunchContext::HumanChat,
                    name: None, custom_agent_id: None, parent_agent_id: None, project_id: None,
                    params: protocol::SpawnAgentParams::Fork { from_session_id: resumed.session_id.clone().ok_or("Missing original session")?, prompt: "Older held request".into(), images: None, access_mode: None } }),
                target: crate::state::SubmissionTarget::NewChat,
                text: "Older held request".into(), images: Vec::new(), tool_response: None,
                state: crate::state::PendingSubmissionState::DeliveryUnknown,
            });
            next_tick().await;
            find("[data-mobile-test='pending-submission-resend']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            let retry_frame = bridge::test_sent_lines().into_iter().filter_map(|line| serde_json::from_str::<protocol::Envelope>(&line).ok())
                .filter(|frame| frame.kind == FrameKind::SpawnAgent).next_back().ok_or("Retry did not cross the protocol boundary")?;
            check(state.native_chat_destination.get_untracked().is_none(), "An older retry does not own the newer composer or its navigation")?;
            let retry_agent = fixture_user_agent("retry-published", "retry-published-session");
            dispatch_envelope(&state, &host_id, protocol::Envelope::from_payload(retry_frame.stream, FrameKind::AgentStart, 0,
                &serde_json::from_value::<protocol::AgentStartPayload>(serde_json::to_value(&retry_agent).unwrap()).unwrap()).unwrap());
            dispatch_envelope(&state, &host_id, protocol::Envelope::from_payload(host_stream.clone(), FrameKind::NewAgent, 6, &retry_agent).unwrap());
            next_tick().await;
            check(state.active_agent.get_untracked() == Some(retry_owner) && current_composer.value() == retry_draft
                && state.chat_edit_id.get_untracked() == retry_edit,
                "Publishing the older retry cannot navigate away or erase the newer draft")?;
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(resumed.instance_stream.clone(), FrameKind::AgentActivityStats, 0,
                    &protocol::AgentActivityStatsPayload {
                        agent_id: resumed.agent_id.clone(), stats: protocol::AgentActivityStats {
                            current_context_usage: Some(protocol::CurrentContextUsage::Known { input_tokens: 98, context_window: 100 }),
                            ..Default::default()
                        },
                    }).unwrap());
            next_tick().await;
            let context = find("[data-mobile-test='chat-context-bar']")?;
            check(context.get_attribute("aria-valuenow").as_deref() == Some("98") &&
                context.get_bounding_client_rect().height() > 0.0,
                "Native content retains visible accessible server context occupancy")?;
            dispatch_envelope(&state, &host_id,
                protocol::Envelope::from_payload(host_stream, FrameKind::Welcome, 7,
                    &protocol::WelcomePayload {
 mobile_client_bootstrap: None,
                        protocol_version: protocol::PROTOCOL_VERSION, tyde_version: protocol::TYDE_VERSION,
                        release_version: Some(protocol::TydeReleaseVersion::parse("0.9.4-beta.12").unwrap()),
                    }).unwrap());
            next_tick().await;
            // Actual30's approved single native error replaces the duplicate PWA loader paragraph.
            let mismatch_visible = || container.query_selector("[data-mobile-test='mobile-shell-error-banner'][data-error-code='VersionMismatch']").unwrap()
                .is_some_and(|banner| banner.get_bounding_client_rect().height() > 0.0
                    && banner.text_content().unwrap().contains("Update Tyde host to support native client bootstrap."))
                && matches!(state.active_host_connection_status(), ConnectionStatus::UpdateRequired { .. });
            check(mismatch_visible(), "A host without the bootstrap baseline must visibly require a host update")?;
            apply_disconnect(&state, &host_id, None);
            next_tick().await;
            check(mismatch_visible(), "Disconnect must not erase the native compatibility verdict")?;
            // Actual27 iPad frames showed a fixed shell alert covering the pairing title/Cancel.
            let mut error_failures = Vec::new();
            let failure = state.mobile_shell_error.get_untracked().ok_or("Missing native release failure")?;
            if failure.code != protocol::MobileAccessErrorCode::VersionMismatch {
                error_failures.push("A rejected native release must retain the typed VersionMismatch reason".to_owned());
            }
            state.app_mode.set(AppMode::Pairing(crate::state::PairingScreen::ManualPaste));
            for (width, height) in [(320, 700), (390, 390), (834, 700), (1210, 390)] {
                // The runner report places this mounted root below its 437px viewport.
                // Anchor the tested app on-screen before asserting actual pointer delivery.
                app.set_attribute("style", &format!("position:fixed;top:0;left:0;width:{width}px;height:{height}px")).unwrap();
                next_tick().await;
                let banner = find("[data-mobile-test='mobile-shell-error-banner']")?;
                let text = banner.text_content().unwrap_or_default();
                if text.contains("TransportFailed") || text.contains("VersionMismatch") || text.contains("protocol validation failed") {
                    error_failures.push("Native primary error copy must not expose a debug code or transport prefix".into());
                }
                if !text.contains("Update Tyde host to support native client bootstrap") {
                    error_failures.push("A native release failure must keep its actionable update reason".into());
                }
                let header = find(".pairing-view .view-header")?.get_bounding_client_rect();
                let alert = banner.get_bounding_client_rect();
                if alert.bottom() > header.top() {
                    error_failures.push(format!("Native error covers pairing navigation at {width}x{height}: alert bottom={}, header top={}", alert.bottom(), header.top()));
                }
                let cancel = find(".pairing-view .header-action")?;
                let bounds = cancel.get_bounding_client_rect();
                if width == 320 {
                    let hit = window.document().unwrap().element_from_point(
                        (bounds.left()+bounds.width()/2.0) as f32,
                        (bounds.top()+bounds.height()/2.0) as f32,
                    );
                    if !hit.is_some_and(|hit| cancel.contains(Some(&hit))) {
                        let geometry = js_sys::Function::new_with_args("cancel", r#"
                            const r = cancel.getBoundingClientRect();
                            const at = document.elementFromPoint(r.x+r.width/2, r.y+r.height/2);
                            const describe = el => el && ({tag:el.tagName, class:el.className,
                                rect:el.getBoundingClientRect().toJSON(), display:getComputedStyle(el).display,
                                visibility:getComputedStyle(el).visibility, pointer:getComputedStyle(el).pointerEvents});
                            return JSON.stringify({cancel:describe(cancel), hit:describe(at),
                                header:describe(cancel.closest('.view-header')), app:describe(cancel.closest('.mobile-app')),
                                viewport:[innerWidth,innerHeight,scrollX,scrollY]});
                        "#).call1(&wasm_bindgen::JsValue::NULL, &cancel).unwrap().as_string().unwrap();
                        error_failures.push(format!("Native Cancel must receive pointer input while an error is visible: {geometry}"));
                    }
                }
                let close = find("[data-mobile-test='mobile-shell-error-dismiss']")?.get_bounding_client_rect();
                if close.width() < 44.0 || close.height() < 44.0 {
                    error_failures.push("Native error dismissal needs a usable touch target".into());
                }
                let message = find(".mobile-shell-error-message")?;
                if window.get_computed_style(&message).unwrap().unwrap().get_property_value("white-space").unwrap() == "nowrap" {
                    error_failures.push("Native recovery instructions must wrap instead of clipping".into());
                }
            }
            find(".pairing-view .header-action")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(state.app_mode.get_untracked() == AppMode::Workspace,
                "A native error must not trap the user in pairing")?;
            find("[data-mobile-test='mobile-shell-error-dismiss']")?.dyn_into::<HtmlElement>().unwrap().click();
            next_tick().await;
            check(state.mobile_shell_error.get_untracked().is_none()
                && matches!(state.host_releases.get_untracked().get(&host_id), Some(crate::bundle::HostRelease::NativeIncompatible(_))),
                "Dismissing presentation must not clear or bypass the typed compatibility verdict")?;
            check(error_failures.is_empty(), &error_failures.join("; "))?;
            Ok(())
        }.await;
        drop(handle);
        container.remove();
        if result.is_ok() {
            // Exercise the supported baseline consumer sequentially, never as a
            // second live AppState/editor alongside the Back1 workspace.
            js_sys::Reflect::delete_property(&native, &"backSurfaceVersion".into()).unwrap();
            let host = LocalHostId("native-baseline-host".into());
            let outgoing = bridge::web::test_outgoing_queue(host.clone());
            let baseline = AppState::new();
            let baseline_view = baseline.clone();
            let (frame, baseline_container) = mobile_frame(382, 562);
            let baseline_handle = mount_to(baseline_container.clone(), move || {
                crate::recovery::begin(&baseline_view);
                crate::recovery::observe(&baseline_view);
                provide_context(baseline_view);
                view! { <AppSurface /> }
            });
            next_tick().await;
            result = async {
                baseline
                    .paired_hosts
                    .set(vec![fixture_host("native-baseline-host", "Baseline host")]);
                baseline.host_streams.update(|streams| {
                    streams.insert(host.clone(), make_host_stream());
                });
                baseline.sessions.set(vec![
                    fixture_session(&host, "one"),
                    fixture_session(&host, "two"),
                ]);
                baseline.active_local_host_id.set(Some(host));
                baseline
                    .draft_backend_override
                    .set(Some(protocol::BackendKind::Claude));
                baseline.app_mode.set(AppMode::Workspace);
                baseline.active_tab.set(MobileTab::Agents);
                baseline.show_chat();
                crate::recovery::restore(&baseline).await?;
                next_tick().await;
                let input = baseline_container
                    .query_selector("[data-mobile-test='chat-input']")
                    .unwrap()
                    .ok_or("Baseline platform must render its ordinary editor")?
                    .dyn_into::<web_sys::HtmlTextAreaElement>()
                    .map_err(|_| "Missing baseline editor")?;
                exercise_native_autosave(&baseline_container, &input).await?;
                input.set_selection_range(2, 7).unwrap();
                next_tick().await;
                let values = js_sys::Array::from(
                    &js_sys::Reflect::get(&native, &"presentations".into()).unwrap(),
                );
                let projection: mobile_shell_types::native::NativePresentation =
                    serde_wasm_bindgen::from_value(values.get(values.length() - 1))
                        .map_err(|_| "Invalid baseline projection")?;
                if projection.version != 6
                    || projection.back_surface_version.is_some()
                    || projection.navigation_revision.is_some()
                    || projection.back_destination.is_some()
                {
                    return Err(
                        "The base consumer must not acknowledge a live Back contract".into(),
                    );
                }
                baseline_container
                    .query_selector("[data-mobile-test='chat-back']")
                    .unwrap()
                    .ok_or("Baseline paired chat must retain canonical Back")?
                    .dyn_into::<HtmlElement>()
                    .unwrap()
                    .click();
                next_tick().await;
                if baseline.viewing_chat.get_untracked()
                    || baseline.active_tab.get_untracked() != MobileTab::Agents
                    || input.value() != "Baseline paired draft"
                    || input.selection_start().unwrap() != Some(2)
                    || input.selection_end().unwrap() != Some(7)
                {
                    return Err(
                        "Baseline Back must reach Agents without losing the draft or selection"
                            .into(),
                    );
                }
                // UIKit can resize the web view while rendering is suspended.
                // Read the retained list on wake, before any animation callback.
                let list = baseline_container
                    .query_selector(".agents-view .view-body")
                    .unwrap()
                    .ok_or("Missing native Agents list")?;
                let window = frame.content_window().unwrap();
                let wake = |width, height| -> Result<(), String> {
                    resize_frame(&frame, width, height);
                    let viewport = frame.get_bounding_client_rect();
                    set_frame_hidden(&window, false);
                    let bounds = list.get_bounding_client_rect();
                    if bounds.left() != 0.0
                        || bounds.width() != viewport.width()
                        || bounds.bottom() != viewport.height()
                    {
                        return Err(format!(
                            "Agents must fill {width}×{height} on wake: width={}, bottom={}",
                            bounds.width(),
                            bounds.bottom()
                        ));
                    }
                    Ok(())
                };
                let focus = |selector: &str| -> Result<(), String> {
                    let control = baseline_container
                        .query_selector(selector)
                        .unwrap()
                        .ok_or_else(|| format!("Missing {selector}"))?;
                    control.unchecked_ref::<HtmlElement>().focus().unwrap();
                    if !control.matches(":focus").unwrap() {
                        return Err(format!("Could not focus {selector}"));
                    }
                    Ok(())
                };
                focus("[data-mobile-test='agents-filter-toggle']")?;
                set_frame_hidden(&window, true);
                // WebKit can still report the cover-to-inner offset on wake.
                let left = viewport_reading(&window, "offsetLeft", 287);
                let top = viewport_reading(&window, "offsetTop", 224);
                wake(669, 786)?;
                drop((left, top));
                focus("[data-mobile-test='agents-search']")?;
                let keyboard = viewport_reading(&window, "height", 451);
                render_shell(&frame).await;
                if list.get_bounding_client_rect().bottom() != 451.0 {
                    return Err("Filter agents must fit above the open keyboard".into());
                }
                set_frame_hidden(&window, true);
                drop(keyboard);
                wake(382, 562)
            }
            .await;
            drop(baseline_handle);
            frame.remove();
            if outgoing() != 0 && result.is_ok() {
                result = Err("Interrupted submissions must not reach the host".into());
            }
        }
        PAGE_HIDDEN_SINCE_MS.with(|hidden| hidden.set(None));
        js_sys::Reflect::delete_property(&window, &"__tydeNativeHost".into()).unwrap();
        restore_loader_boundary();
        assert!(result.is_ok(), "{}", result.unwrap_err());
        let browser = make_container();
        let browser_state = state.clone();
        let browser_handle = mount_to(browser.clone(), move || {
            provide_context(browser_state);
            view! { <AppSurface /> }
        });
        next_tick().await;
        // Browser chat deliberately has Back instead of global tabs. The native
        // flow ended in chat, so exercise the existing browser navigation first.
        assert!(
            browser
                .query_selector("[data-mobile-test='bottom-nav']")
                .unwrap()
                .is_none()
        );
        browser
            .query_selector("[data-mobile-test='chat-back']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            browser
                .query_selector("[data-mobile-test='bottom-nav']")
                .unwrap()
                .is_some()
        );
        drop(browser_handle);
        browser.remove();
    }

    #[wasm_bindgen_test]
    async fn compatible_welcome_defers_exact_release_switch_without_losing_draft() {
        install_loader_boundary();
        let _sends = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("bundle-selected".into());
        let stream = make_host_stream();
        state.app_mode.set(AppMode::Workspace);
        state.active_local_host_id.set(Some(host.clone()));
        state.host_streams.update(|m| {
            m.insert(host.clone(), stream.clone());
        });
        state.set_chat_input("unsent draft".into());
        let container = make_container();
        let mounted_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted_state);
            view! { <AppSurface /> }
        });
        dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                stream,
                FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: Some(
                        protocol::TydeReleaseVersion::parse("0.9.4-beta.12").unwrap(),
                    ),
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Finish or save"),
            "a compatible Welcome must visibly defer exact-host switching while a draft exists"
        );
        assert!(
            state.chat_input.get_untracked() == "unsent draft",
            "draft is retained"
        );
        assert_eq!(loader_preparations(), 0);

        let background = LocalHostId("bundle-background".into());
        let background_stream = make_host_stream();
        state.host_streams.update(|m| {
            m.insert(background.clone(), background_stream.clone());
        });
        dispatch_envelope(
            &state,
            &background,
            protocol::Envelope::from_payload(
                background_stream,
                FrameKind::Reject,
                0,
                &protocol::RejectPayload {
                    code: protocol::RejectCode::IncompatibleProtocol,
                    message: "test mismatch".into(),
                    server_protocol_version: protocol::PROTOCOL_VERSION + 1,
                    server_tyde_version: protocol::TYDE_VERSION,
                    release_version: Some(
                        protocol::TydeReleaseVersion::parse("0.9.4-beta.13").unwrap(),
                    ),
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert_eq!(
            loader_preparations(),
            0,
            "background rejection must never switch"
        );
        state.active_local_host_id.set(Some(background.clone()));
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Finish or save")
        );
        assert!(
            loader_owns_target(&background.0, "0.9.4-beta.13"),
            "deferred selected host must own the next cold boot"
        );
        assert_eq!(loader_preparations(), 0);
        state.active_local_host_id.set(None);
        next_tick().await;
        assert!(
            loader_no_target(),
            "picker must not retain a deselected target"
        );
        state.active_local_host_id.set(Some(host.clone()));
        next_tick().await;
        assert!(loader_owns_target(&host.0, "0.9.4-beta.12"));
        state.viewing_chat.set(true);
        state.set_chat_input(String::new());
        next_tick().await;
        assert_eq!(
            loader_preparations(),
            0,
            "mounted composer may own attachments or queued edits"
        );
        state.viewing_chat.set(false);
        state.session_settings_open.set(true);
        next_tick().await;
        assert_eq!(loader_preparations(), 0, "settings editor must defer");
        state.session_settings_open.set(false);
        state.voice_ui.set(crate::voice::MobileVoiceState::Failed(
            "voice recovery".into(),
        ));
        next_tick().await;
        assert_eq!(loader_preparations(), 0, "voice recovery must defer");
        state.hold_submission(crate::state::PendingSubmission {
            human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
            failure_reason: None,
            action: protocol::HumanInputAction::Send,
            local_submission_id: bridge::LocalSubmissionId(9999),
            origin: state.mint_submission_origin(),
            local_host_id: host.clone(),
            connection_instance_id: Some(17),
            spawn_payload: None,
            target: crate::state::SubmissionTarget::NewChat,
            text: "pending fixture".into(),
            images: Vec::new(),
            tool_response: None,
            state: crate::state::PendingSubmissionState::QueuedLocally,
        });
        state.voice_ui.set(crate::voice::MobileVoiceState::Idle);
        next_tick().await;
        assert_eq!(loader_preparations(), 0, "pending submissions must defer");
        state.apply_submission_outcome(
            bridge::LocalSubmissionId(9999),
            17,
            bridge::SubmissionTransportOutcome::TransportAcknowledged,
        );
        state.boot_handoff_complete.set(false);
        next_tick().await;
        assert_eq!(
            loader_preparations(),
            0,
            "boot auth must finish before switching"
        );
        state.boot_handoff_complete.set(true);
        next_tick().await;
        assert_eq!(loader_preparations(), 1);
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Preparing exact host release")
        );
        state.active_local_host_id.set(Some(background.clone()));
        next_tick().await;
        assert_eq!(
            loader_preparations(),
            2,
            "selection must choose the background rejection now"
        );
        finish_loader_prepare(0, "");
        next_tick().await;
        assert_eq!(loader_reloads(), 0, "superseded preparation cannot reload");
        finish_loader_prepare(1, "unpublished");
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("has not been published")
        );
        assert_eq!(loader_reloads(), 0);
        state.active_local_host_id.set(Some(host.clone()));
        next_tick().await;
        assert_eq!(loader_preparations(), 3, "deliberate A > B > A is allowed");
        // A new draft can race the promise completion before effects flush.
        state.set_chat_input("new unsent draft".into());
        finish_loader_prepare(2, "");
        next_tick().await;
        assert_eq!(loader_reloads(), 0);
        assert!(
            state.chat_input.get_untracked() == "new unsent draft",
            "new draft is retained"
        );
        state.set_chat_input(String::new());
        next_tick().await;
        assert_eq!(loader_preparations(), 4);
        apply_disconnect(&state, &host, None);
        finish_loader_prepare(3, "");
        next_tick().await;
        assert_eq!(loader_reloads(), 0, "disconnected Welcome loses authority");
        assert!(
            !container
                .text_content()
                .unwrap()
                .contains("Preparing exact host release")
        );

        let stream = make_host_stream();
        state.host_streams.update(|m| {
            m.insert(host.clone(), stream.clone());
        });
        dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                stream.clone(),
                FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: Some(
                        protocol::TydeReleaseVersion::parse("0.9.4-beta.11").unwrap(),
                    ),
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert_eq!(
            loader_preparations(),
            4,
            "same exact executing release does not reload"
        );
        reset_inbound_seq_for_host(&host);
        dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                stream,
                FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: None,
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                // MissingRelease now names the client explicitly; absence must remain visible.
                .contains("did not provide a client release")
        );
        assert_eq!(loader_preparations(), 4);
        state.active_local_host_id.set(Some(background));
        next_tick().await;
        assert_eq!(loader_preparations(), 5);
        finish_loader_prepare(4, "");
        next_tick().await;
        assert_eq!(
            loader_reloads(),
            1,
            "safe selected-host switch commits once"
        );
        js_sys::Reflect::set(
            &web_sys::window().unwrap(),
            &"__tydeLoader".into(),
            &wasm_bindgen::JsValue::NULL,
        )
        .unwrap();
        state.active_tab.set(MobileTab::Settings);
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("no compatible release loader")
        );
        assert_eq!(loader_reloads(), 1, "missing bridge never reloads");
        drop(handle);
        restore_loader_boundary();
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn bundle_selection_survives_replay_and_multiple_hosts_require_a_choice() {
        install_loader_boundary();
        // Synthetic Connected inputs still send real Hello/Heartbeat frames; capture their boundary here.
        let _sends = bridge::test_capture_sends();
        let state = AppState::new();
        state.app_mode.set(AppMode::Workspace);
        let a = fixture_host("bundle-choice-a", "First host");
        let b = fixture_host("bundle-choice-b", "Second host");
        let c = fixture_host("bundle-choice-c", "Third host");
        crate::bridge::loader::save_selection(Some(&b.local_host_id)).unwrap();
        crate::bundle::restore_selection(&state);
        apply_paired_hosts_list(&state, vec![a.clone(), b.clone(), c.clone()]);
        let container = make_container();
        let mounted = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <AppSurface /> }
        });
        apply_connection_status(
            &state,
            a.local_host_id.clone(),
            PairedHostConnectionStatus::Connected,
            Some(101),
        );
        next_tick().await;
        assert!(container.text_content().unwrap().contains("Second host"));
        assert_eq!(
            state.active_local_host_id.get_untracked(),
            Some(b.local_host_id.clone())
        );
        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "The selection fixture must not manufacture a transport failure"
        );
        apply_connection_status(
            &state,
            b.local_host_id.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );
        next_tick().await;
        let banner = container
            .query_selector("[data-mobile-test='connection-banner']")
            .unwrap()
            .unwrap();
        state.app_mode.set(AppMode::HostPicker);
        next_tick().await;
        container
            .query_selector(".picker-pair-another")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        container
            .query_selector("[data-mobile-test='pairing-scanner-cancel']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert_eq!(state.app_mode.get_untracked(), AppMode::Workspace);
        assert_eq!(
            state.active_local_host_id.get_untracked(),
            Some(b.local_host_id.clone())
        );
        assert_eq!(
            state.active_host_connection_status(),
            ConnectionStatus::Connecting
        );
        assert!(
            !container
                .query_selector("[data-mobile-test='connection-banner']")
                .unwrap()
                .unwrap()
                .is_same_node(Some(&banner)),
            "Exercise actual PWA workspace teardown, not an isolated banner"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='connection-banner-dot-reconnecting']")
                .unwrap()
                .is_some()
        );
        let stream = make_host_stream();
        state.host_streams.update(|streams| {
            streams.insert(b.local_host_id.clone(), stream.clone());
        });
        dispatch_envelope(
            &state,
            &b.local_host_id,
            protocol::Envelope::from_payload(
                stream,
                FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: Some(
                        protocol::TydeReleaseVersion::parse("0.9.4-beta.11").unwrap(),
                    ),
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(loader_owns_target(&b.local_host_id.0, "0.9.4-beta.11"));
        apply_paired_hosts_list(&state, vec![a.clone(), c]);
        next_tick().await;
        assert!(
            loader_no_target(),
            "forgetting the owner must retire its cold-boot target"
        );
        apply_connection_status(
            &state,
            b.local_host_id.clone(),
            PairedHostConnectionStatus::Connected,
            Some(102),
        );
        next_tick().await;
        assert!(container.text_content().unwrap().contains("Pick a Host"));
        assert!(state.active_local_host_id.get_untracked().is_none());
        apply_paired_hosts_list(&state, vec![a.clone()]);
        next_tick().await;
        assert!(container.text_content().unwrap().contains("First host"));
        assert_eq!(
            state.active_local_host_id.get_untracked(),
            Some(a.local_host_id)
        );
        drop(handle);
        container.remove();
        restore_loader_boundary();

        // Pair completion must use its created ID, not the old selected record or a
        // same-named row. Exercise the real Pair action, store and replay boundary.
        use crate::bridge::web::tests_support::{
            DirectPairingRecord, IndexedDbHostStore, WebPairedHostRecord,
        };
        use mobile_shell_types::native::{NATIVE_BRIDGE_VERSION, NativeIntent};
        for native in [true, false] {
            if native {
                install_loader_boundary();
            }
            let _sends = bridge::test_capture_sends();
            let previous_origin = "https://previous-host.example.test";
            let old = WebPairedHostRecord {
                local_host_id: LocalHostId(uuid::Uuid::new_v4().to_string()),
                host_label: "Tyde Host".into(),
                credential_fingerprint: "pair-selection-previous".into(),
                auto_connect: false,
                last_connected_at_ms: None,
                psk_keychain_key_id: None,
                managed: None,
                direct: Some(DirectPairingRecord {
                    native_origin: Some(previous_origin.into()),
                    device_id: uuid::Uuid::new_v4().to_string(),
                    device_token_key_id: mobile_shell_types::KeychainSecretId(
                        "pair-selection-old-token".into(),
                    ),
                }),
            };
            IndexedDbHostStore.insert(old.clone()).await.unwrap();
            let grant = protocol::MobileDirectPairResponse {
                device_id: protocol::MobileDeviceId(uuid::Uuid::new_v4().to_string()),
                device_token: protocol::MobileDeviceToken("pair-selection-test-token".into()),
                host_label: "Tyde Host".into(),
                protocol_version: protocol::PROTOCOL_VERSION,
            };
            let offer = mobile_pairing::DirectMobilePairingQrPayload::new(
                protocol::PROTOCOL_VERSION,
                protocol::TydeReleaseVersion::parse(
                    mobile_shell_types::native::NATIVE_CLIENT_RELEASE,
                )
                .unwrap(),
                protocol::MobilePairingOfferId::new(uuid::Uuid::new_v4().to_string()).unwrap(),
                "pair-selection-test-offer".into(),
                grant.host_label.clone(),
                u64::MAX,
            );
            let uri = format!("https://127.0.0.1:9/tyde/#{}", offer.to_uri().unwrap());
            let managed_pairing_id = uuid::Uuid::new_v4().to_string();
            let managed_device_id = uuid::Uuid::new_v4().to_string();
            let managed_response = serde_json::json!({
                "pairing_id": managed_pairing_id, "device_id": managed_device_id,
                "device_pairing_secret": "pair-selection-managed-fixture-secret"
            });
            let failed_pairing_id = uuid::Uuid::new_v4().to_string();
            let failed_device_id = uuid::Uuid::new_v4().to_string();
            let failed_managed_response = serde_json::json!({
                "pairing_id": failed_pairing_id, "device_id": failed_device_id,
                "device_pairing_secret": "pair-selection-managed-failed-read-secret"
            });
            let boundary = js_sys::Function::new_with_args("enabled,version,body,managedBody", r#"
                const fetch = window.fetch;
                const hadNative = Object.hasOwn(window, '__tydeNativeHost');
                const previous = window.__tydeNativeHost;
                const selection = localStorage.getItem('tyde.selected-host.v1');
                const hadService = Object.hasOwn(window, '__TYDE_MOBILE_SERVICE__');
                const previousService = window.__TYDE_MOBILE_SERVICE__;
                let redeemStarted, releaseRedeem;
                const redeemReady = new Promise(resolve => redeemStarted = resolve);
                const secrets = new Map();
                const deniedReads = new Map();
                const native = {version, holdReads: true, failReads: false, pendingReads: [], post(endpoint, payload) {
                    const request = JSON.parse(payload);
                    if (endpoint === 'presentation') { this.presentation = request; return Promise.resolve(null); }
                    if (endpoint === 'secret_write') { secrets.set(request.key, request.value); return Promise.resolve(null); }
                    if (endpoint === 'secret_delete') { secrets.delete(request.key); return Promise.resolve(null); }
                    if (endpoint === 'secret_read') {
                        if (!secrets.has(request.key)) return Promise.reject(new Error('Fixture secret key is missing'));
                        if (this.failReads) {
                            deniedReads.set(request.key, (deniedReads.get(request.key) || 0) + 1);
                            return Promise.reject(new Error('Platform denied the secret read'));
                        }
                        // Direct token reads are downstream of actor startup; managed PSK reads are not.
                        if (this.holdReads) return new Promise(resolve => this.pendingReads.push(resolve));
                        return Promise.resolve(secrets.get(request.key));
                    }
                    return Promise.reject(new Error('Unexpected pairing fixture platform operation'));
                }};
                if (enabled) window.__tydeNativeHost = native;
                else delete window.__tydeNativeHost;
                window.fetch = request => {
                    const path = new URL(request.url).pathname;
                    if (request.method === 'POST' && path === '/tyde/pair') {
                        return Promise.resolve(new Response(body, {status:200, headers:{'content-type':'application/json'}}));
                    }
                    if (request.method === 'POST' && path === '/api/tyde/mobile/v1/pairings/redeem') {
                        return new Promise(resolve => {
                            releaseRedeem = () => resolve(new Response(managedBody, {status:200}));
                            redeemStarted();
                        });
                    }
                    if (request.method === 'POST' && path.endsWith('/webrtc')) {
                        return Promise.resolve(new Response(JSON.stringify({error:{code:'repair_required',message:'Fixture has no relay',retryable:false}}), {status:403}));
                    }
                    return Promise.reject(new Error('Unexpected pairing fixture HTTP request'));
                };
                const restore = () => {
                    window.fetch = fetch;
                    if (hadNative) window.__tydeNativeHost = previous;
                    else delete window.__tydeNativeHost;
                    if (selection === null) localStorage.removeItem('tyde.selected-host.v1');
                    else localStorage.setItem('tyde.selected-host.v1', selection);
                    if (hadService) window.__TYDE_MOBILE_SERVICE__ = previousService;
                    else delete window.__TYDE_MOBILE_SERVICE__;
                };
                restore.deniedReads = deniedReads;
                restore.beginManaged = (response, failReads) => {
                    managedBody = response;
                    restore.redeemReady = new Promise(resolve => redeemStarted = resolve);
                    native.holdReads = false;
                    native.failReads = failReads;
                    window.__TYDE_MOBILE_SERVICE__ = {baseUrl:'https://pair-selection.example.test/api/tyde/mobile/v1'};
                };
                restore.releaseManaged = () => releaseRedeem();
                return restore;
            "#).call4(&wasm_bindgen::JsValue::NULL, &native.into(), &NATIVE_BRIDGE_VERSION.into(),
                &serde_json::to_string(&grant).unwrap().into(), &managed_response.to_string().into()).unwrap();
            let boundary = BrowserOverride(boundary);
            let state = AppState::new();
            state.paired_hosts.set(vec![old.summary()]);
            state
                .active_local_host_id
                .set(Some(old.local_host_id.clone()));
            state.active_tab.set(MobileTab::Settings);
            if native {
                state.active_agent.set(Some(crate::state::ActiveAgentRef {
                    local_host_id: old.local_host_id.clone(),
                    agent_id: protocol::AgentId("old-host-chat".into()),
                }));
                state
                    .active_project
                    .set(Some(crate::state::ActiveProjectRef {
                        local_host_id: old.local_host_id.clone(),
                        project_id: protocol::ProjectId("previous-host-project".into()),
                    }));
                state
                    .native_chat_destination
                    .set(Some(crate::state::NativeChatDestination {
                        local_host_id: old.local_host_id.clone(),
                        stream: protocol::StreamPath(
                            "/host/previous/spawn/00000000-0000-0000-0000-000000000001".into(),
                        ),
                        tab: MobileTab::Sessions,
                        root_tab: MobileTab::Agents,
                        draft_id: state.chat_draft_id.get_untracked(),
                        source_agent: state.active_agent.get_untracked(),
                        created_agent: None,
                        resumed_session: None,
                        source_draft: Some(state.chat_input.get_untracked()),
                        source_edit_id: state.chat_edit_id.get_untracked(),
                        clears_draft_options: false,
                    }));
                state
                    .draft_backend_override
                    .set(Some(protocol::BackendKind::Claude));
                state
                    .draft_custom_agent_id
                    .set(Some(protocol::CustomAgentId("previous-host-custom".into())));
                state
                    .draft_session_settings
                    .set(protocol::SessionSettingsValues(
                        [(
                            "model".into(),
                            protocol::SessionSettingValue::String("previous-host-model".into()),
                        )]
                        .into_iter()
                        .collect(),
                    ));
                state.chat_origin_tab.set(MobileTab::Agents);
                state.viewing_chat.set(true);
            }
            state.app_mode.set(AppMode::Pairing(
                crate::state::PairingScreen::SelfHostedConfirm {
                    qr_uri: uri,
                    host_label: grant.host_label.clone(),
                },
            ));
            let paired_state = state.clone();
            let paired = bridge::listen_paired_hosts_changed(move |event| {
                apply_paired_hosts_list(&paired_state, event.hosts);
            })
            .await
            .unwrap();
            let status_state = state.clone();
            let status = bridge::listen_paired_host_connection_status(move |event| {
                apply_connection_status(
                    &status_state,
                    event.local_host_id,
                    event.status,
                    event.connection_instance_id,
                );
            })
            .await
            .unwrap();
            let container = make_container();
            let mounted = state.clone();
            let handle = mount_to(container.clone(), move || {
                provide_context(mounted);
                view! { <AppSurface /> }
            });
            next_tick().await;
            let result: Result<(), String> = async {
                let mut ownership_failures = Vec::new();
                let complete = js_sys::Function::new_with_args("root", r#"
                    return new Promise(resolve => {
                        const observer = new MutationObserver(() => {
                            if (!root.querySelector('[data-mobile-test="pairing-self-hosted-confirm"], [data-mobile-test="pairing-self-hosted-progress"]')) {
                                observer.disconnect(); resolve();
                            }
                        });
                        observer.observe(root, {childList:true, subtree:true});
                    });
                "#).call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
                container.query_selector("button[aria-label='Pair']").unwrap()
                    .ok_or("The direct confirmation must offer its real Pair action")?
                    .dyn_into::<HtmlElement>().unwrap().click();
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(complete)).await.unwrap();
                if state.app_mode.get_untracked() != AppMode::Workspace {
                    return Err("The direct Pair action did not complete into its workspace".into());
                }
                let created = IndexedDbHostStore.list().await.unwrap().into_iter()
                    .find(|record| record.direct.as_ref().is_some_and(|direct| direct.device_id == grant.device_id.0))
                    .ok_or("The Pair action must persist the redeemed device before navigation")?;
                if native {
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&created.local_host_id)
                        || container.query_selector("[data-mobile-test='home-view']").unwrap().is_none() {
                        return Err("Native Pair must open the newly created host's Home, not the previously selected host".into());
                    }
                    if state.active_project.get_untracked().is_some() || state.active_agent.get_untracked().is_some()
                        || state.native_chat_destination.get_untracked().is_some()
                        || state.draft_backend_override.get_untracked().is_some() || state.draft_custom_agent_id.get_untracked().is_some()
                        || !state.draft_session_settings.get_untracked().0.is_empty() {
                        return Err("Pair must retire previous-host project, draft options, chat selection and pending UI navigation without deleting its records".into());
                    }
                    if matches!(state.active_host_connection_status(), ConnectionStatus::Connected) {
                        return Err("Pair completion must not fabricate Connected before Welcome/bootstrap".into());
                    }
                    apply_paired_hosts_list(&state, IndexedDbHostStore.list_summaries().await.unwrap());
                    next_tick().await;
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&created.local_host_id) {
                        return Err("Persisted host-list replay must not steal the explicit Pair selection".into());
                    }
                    let intent = |intent: NativeIntent| {
                        let options = web_sys::CustomEventInit::new();
                        options.set_detail(&serde_wasm_bindgen::to_value(&intent).unwrap());
                        web_sys::window().unwrap().dispatch_event(&web_sys::CustomEvent::new_with_event_init_dict("tyde-native-intent", &options).unwrap()).unwrap();
                    };
                    intent(NativeIntent::Hosts);
                    next_tick().await;
                    if container.query_selector(".picker-pair-another").unwrap().is_none()
                        || state.active_local_host_id.get_untracked().as_ref() != Some(&created.local_host_id) {
                        return Err("The native Hosts destination must expose Pair another host without clearing selection".into());
                    }
                    let platform = js_sys::Reflect::get(&web_sys::window().unwrap(), &"__tydeNativeHost".into()).unwrap();
                    let projected: mobile_shell_types::native::NativePresentation = serde_wasm_bindgen::from_value(
                        js_sys::Reflect::get(&platform, &"presentation".into()).unwrap()).unwrap();
                    if projected.route != mobile_shell_types::native::NativeRoute::Hosts || !projected.workspace {
                        return Err("The host chooser must project a native navigation detail, not hide system Back".into());
                    }
                    intent(NativeIntent::Back);
                    next_tick().await;
                    if state.app_mode.get_untracked() != AppMode::Workspace
                        || container.query_selector("[data-mobile-test='home-view']").unwrap().is_none() {
                        return Err("Native Back from Hosts must restore the selected host's Home".into());
                    }
                    intent(NativeIntent::Hosts);
                    next_tick().await;
                    container.query_selector(".picker-pair-another").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    if container.query_selector("[data-mobile-test='pairing-scanner-paste']").unwrap().is_none() {
                        return Err("Pair another host must open the normal scanner/Paste link route".into());
                    }
                    container.query_selector("[data-mobile-test='pairing-scanner-cancel']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&created.local_host_id) {
                        return Err("Cancel pairing must preserve the selected host".into());
                    }
                    let paired_stream = protocol::StreamPath("/host/paired-selection".into());
                    state.host_streams.update(|streams| { streams.insert(created.local_host_id.clone(), paired_stream.clone()); });
                    state.sessions.set(vec![fixture_session(&created.local_host_id, "paired-pending-session")]);
                    intent(NativeIntent::Sessions);
                    next_tick().await;
                    container.query_selector("[data-mobile-test='session-resume']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    if state.native_chat_destination.get_untracked().as_ref().map(|target| &target.local_host_id)
                        != Some(&created.local_host_id) {
                        return Err("A real Resume must retain its typed pending destination before host selection".into());
                    }
                    state.active_project.set(Some(crate::state::ActiveProjectRef {
                        local_host_id: created.local_host_id.clone(), project_id: protocol::ProjectId("paired-host-project".into()),
                    }));
                    state.draft_backend_override.set(Some(protocol::BackendKind::Claude));
                    state.draft_custom_agent_id.set(Some(protocol::CustomAgentId("paired-host-custom".into())));
                    state.draft_session_settings.set(protocol::SessionSettingsValues(
                        [("model".into(), protocol::SessionSettingValue::String("paired-host-model".into()))].into_iter().collect()));
                    state.active_agent.set(Some(crate::state::ActiveAgentRef {
                        local_host_id: created.local_host_id.clone(), agent_id: protocol::AgentId("new-host-chat".into()),
                    }));
                    state.chat_origin_tab.set(MobileTab::Agents);
                    state.viewing_chat.set(true);
                    intent(NativeIntent::Agents);
                    next_tick().await;
                    let previous_composer = container.query_selector("[data-mobile-test='chat-input']").unwrap().unwrap()
                        .dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
                    previous_composer.set_value("Unsent text belongs to the current host");
                    previous_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
                    intent(NativeIntent::Hosts);
                    next_tick().await;
                    let rows = container.query_selector_all(".paired-host-card").unwrap();
                    let rows = (0..rows.length()).map(|index| rows.item(index).unwrap().dyn_into::<web_sys::Element>().unwrap()).collect::<Vec<_>>();
                    // Store events replay all records. Assert uniqueness for both exact owned identities,
                    // rather than assuming unrelated flows left the shared database empty.
                    let mut previous_open = None;
                    for record in [&old, &created] {
                        let origin = record.direct.as_ref().and_then(|direct| direct.native_origin.as_deref())
                            .ok_or("A native direct pairing must preserve its validated origin")?;
                        let matches = rows.iter().filter(|row| {
                            row.query_selector("[data-mobile-test='paired-host-origin']").unwrap()
                                .is_some_and(|text| text.text_content().as_deref() == Some(origin))
                            && row.query_selector("[data-mobile-test='paired-host-identity']").unwrap()
                                .is_some_and(|identity| identity.text_content().unwrap().contains(&record.credential_fingerprint))
                        }).collect::<Vec<_>>();
                        if matches.len() != 1 {
                            return Err("Each of the two exact persisted same-label host identities must have exactly one visible chooser row".into());
                        }
                        let row = matches[0];
                        let open = row.query_selector("[data-mobile-test='paired-host-open']").unwrap().unwrap();
                        let delete = row.query_selector("[data-mobile-test='paired-host-forget']").unwrap().unwrap();
                        let identity = format!("{}, {origin}, {}", record.host_label, record.credential_fingerprint);
                        if row.query_selector(".paired-host-label").unwrap().unwrap().text_content().as_deref() != Some("Tyde Host")
                            || open.get_attribute("aria-label").as_deref() != Some(format!("Open {identity}").as_str())
                            || delete.get_attribute("aria-label").as_deref() != Some(format!("Delete pairing for {identity}").as_str()) {
                            return Err("Both same-label host rows need exact, distinct visible identities and accessible Open/Delete actions".into());
                        }
                        if record.local_host_id == old.local_host_id { previous_open = Some(open); }
                    }
                    let open = previous_open.ok_or("The previous exact host must remain normally selectable")?.dyn_into::<HtmlElement>().unwrap();
                    open.click();
                    next_tick().await;
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&created.local_host_id) || !previous_composer.is_connected() || state.chat_input.get_untracked().is_empty() {
                        return Err("A host switch must not erase an unsent mounted draft before loader safety is evaluated".into());
                    }
                    // Resume now retains local request custody too. Settle its real
                    // transport boundary before asserting that an otherwise empty host can leave.
                    let outcomes = listen_submission_outcomes(&state).await.map_err(|_| "Could not install transport outcome listener")?;
                    let resume = state.pending_submissions.get_untracked().into_values()
                        .find(|record| record.local_host_id == created.local_host_id
                            && record.spawn_payload.as_ref().is_some_and(|payload|
                                matches!(payload.params, protocol::SpawnAgentParams::Resume { .. })))
                        .ok_or("The accepted Resume must retain its input holder")?;
                    bridge::test_emit_send_outcome(&created.local_host_id, resume.local_submission_id.0 as usize,
                        bridge::SubmissionTransportOutcome::TransportAcknowledged);
                    next_tick().await;
                    outcomes.remove();
                    // Explicitly finish/discard this fixture's owned draft before exercising the original cross-host routing guarantee.
                    state.set_chat_input(String::new());
                    state.draft_session_settings.set(Default::default());
                    state.draft_backend_override.set(None);
                    state.draft_custom_agent_id.set(None);
                    state.viewing_chat.set(false);
                    state.mobile_shell_error.set(None);
                    open.click();
                    next_tick().await;
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&old.local_host_id)
                        || state.app_mode.get_untracked() != AppMode::Workspace
                        || container.query_selector("[data-mobile-test='home-view']").unwrap().is_none() {
                        return Err("Open in the real chooser must use that exact record and restore Home".into());
                    }
                    if state.active_project.get_untracked().is_some() || state.native_chat_destination.get_untracked().is_some()
                        || state.active_agent.get_untracked().is_some() {
                        return Err("Cross-host Open must retire the previous project's and pending resume's UI ownership".into());
                    }
                    reset_inbound_seq_for_host(&created.local_host_id);
                    let late = fixture_user_agent("late-paired-resume", "paired-pending-session");
                    dispatch_envelope(&state, &created.local_host_id,
                        protocol::Envelope::from_payload(paired_stream, FrameKind::NewAgent, 0, &late).unwrap());
                    next_tick().await;
                    if !state.agents.get_untracked().iter().any(|agent| agent.local_host_id == created.local_host_id && agent.agent_id == late.agent_id)
                        || state.active_local_host_id.get_untracked().as_ref() != Some(&old.local_host_id)
                        || state.active_agent.get_untracked().is_some() || state.viewing_chat.get_untracked() {
                        return Err("A delayed server resume must retain its host's agent data without stealing the explicit other-host selection".into());
                    }
                    let previous_stream = protocol::StreamPath("/host/previous-selection".into());
                    state.host_streams.update(|streams| { streams.insert(old.local_host_id.clone(), previous_stream.clone()); });
                    state.sessions.set(vec![fixture_session(&old.local_host_id, "previous-resume")]);
                    intent(NativeIntent::Sessions);
                    next_tick().await;
                    container.query_selector("[data-mobile-test='session-resume']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let sent = bridge::test_sent_lines().into_iter().filter_map(|line| serde_json::from_str::<protocol::Envelope>(&line).ok())
                        .filter(|frame| frame.kind == FrameKind::SpawnAgent && frame.stream.spawn_parent().as_ref() == Some(&previous_stream)).collect::<Vec<_>>();
                    if sent.len() != 1 || sent[0].parse_payload::<protocol::SpawnAgentPayload>().unwrap().project_id.is_some() {
                        return Err("Resume must send through the selected host's real protocol seam without a different host's project".into());
                    }
                    // The capture transport needs its explicit acknowledgement;
                    // an unresolved Resume is intentionally not idle-safe work.
                    let outcomes = listen_submission_outcomes(&state).await.map_err(|_| "Could not install resume outcome listener")?;
                    let resume = state.pending_submissions.get_untracked().into_values()
                        .find(|record| record.local_host_id == old.local_host_id
                            && record.spawn_payload.as_ref().is_some_and(|payload|
                                matches!(payload.params, protocol::SpawnAgentParams::Resume { .. })))
                        .ok_or("The second accepted Resume must retain its input holder")?;
                    bridge::test_emit_send_outcome(&old.local_host_id, resume.local_submission_id.0 as usize,
                        bridge::SubmissionTransportOutcome::TransportAcknowledged);
                    next_tick().await;
                    outcomes.remove();
                    intent(NativeIntent::Agents);
                    next_tick().await;
                    if state.viewing_chat.get_untracked() || container.query_selector("[data-mobile-test='chat-input']").unwrap()
                        .is_some_and(|field| field.get_bounding_client_rect().height() > 0.0) {
                        return Err("Opening another host must not expose or route Send to the previous host's conversation".into());
                    }
                    let existing = fixture_user_agent("other-host-existing-chat", "other-host-existing-session");
                    dispatch_envelope(&state, &old.local_host_id,
                        protocol::Envelope::from_payload(previous_stream.clone(), FrameKind::NewAgent, 0, &existing).unwrap());
                    state.connection_statuses.update(|statuses| { statuses.insert(old.local_host_id.clone(), ConnectionStatus::Connected); });
                    next_tick().await;
                    container.query_selector("[role='button'][aria-label='Open chat with other-host-existing-chat']").unwrap()
                        .ok_or("The selected host's existing conversation must be normally openable")?
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let other_composer = container.query_selector("[data-mobile-test='chat-input']").unwrap().unwrap()
                        .dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
                    if !other_composer.value().is_empty() {
                        ownership_failures.push("Opening an existing conversation on a different host must not inherit the previous host's unsent text");
                    }
                    if !crate::native::can_leave_workspace(&state) {
                        return Err("The empty existing conversation must be safe before Rename opens".into());
                    }
                    intent(NativeIntent::RenameAgent);
                    next_tick().await;
                    let rename = container.query_selector("[data-mobile-test='chat-rename-input']").unwrap()
                        .ok_or("Native Rename must expose the actual retained edit")?
                        .dyn_into::<web_sys::HtmlInputElement>().unwrap();
                    rename.set_value("Retained rename text");
                    rename.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
                    intent(NativeIntent::Home);
                    next_tick().await;
                    if crate::native::can_leave_workspace(&state) || !rename.is_connected() {
                        return Err("Native Home must retain Rename and keep the client unsafe to replace".into());
                    }
                    intent(NativeIntent::Hosts);
                    next_tick().await;
                    let destination = created.direct.as_ref().unwrap().native_origin.as_deref().unwrap();
                    let cards = container.query_selector_all(".paired-host-card").unwrap();
                    let target = (0..cards.length()).map(|index| cards.item(index).unwrap().dyn_into::<web_sys::Element>().unwrap())
                        .find(|row| row.query_selector("[data-mobile-test='paired-host-origin']").unwrap()
                            .is_some_and(|node| node.text_content().as_deref() == Some(destination)))
                        .ok_or("The other exact persisted host must remain in the chooser")?;
                    target.query_selector("[data-mobile-test='paired-host-open']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    if state.active_local_host_id.get_untracked().as_ref() != Some(&old.local_host_id)
                        || !rename.is_connected() || rename.value() != "Retained rename text" {
                        return Err("An explicit cross-host Open must not discard the retained Rename edit".into());
                    }
                    intent(NativeIntent::Agents);
                    next_tick().await;
                    let retained_rename = container.query_selector("[data-mobile-test='chat-rename-input']").unwrap()
                        .ok_or("Returning to Agents must restore the same Rename edit")?;
                    if !retained_rename.is_same_node(Some(&rename)) {
                        return Err("The Rename input owner must not remount across native tabs/Hosts".into());
                    }
                    container.query_selector("[data-mobile-test='chat-rename-cancel']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    if !crate::native::can_leave_workspace(&state) {
                        return Err("Explicit Rename Cancel must release its unsaved-work fence".into());
                    }
                    state.mobile_shell_error.set(None);
                    other_composer.set_value("Explicit text for this host only");
                    other_composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
                    next_tick().await;
                    container.query_selector("[data-mobile-test='chat-send']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    // The primary send action is InterruptAndSend, carried by HumanInput.
                    let sent = bridge::test_sent_lines().into_iter().filter_map(|line| serde_json::from_str::<protocol::Envelope>(&line).ok())
                        .filter(|frame| frame.kind == FrameKind::HumanInput).collect::<Vec<_>>();
                    if sent.len() != 1 || sent[0].stream != existing.instance_stream
                        || sent[0].parse_payload::<protocol::HumanInputPayload>().unwrap().input.message != "Explicit text for this host only"
                        || sent[0].parse_payload::<protocol::HumanInputPayload>().unwrap().action != protocol::HumanInputAction::InterruptAndSend {
                        ownership_failures.push("The primary send action in the normally opened conversation must address the exact selected host's agent stream with only its explicit text");
                    }
                    intent(NativeIntent::Back);
                    next_tick().await;
                    let mut settings = empty_host_settings();
                    settings.default_backend = Some(protocol::BackendKind::Codex);
                    settings.enabled_backends = vec![protocol::BackendKind::Codex];
                    state.host_settings_by_host.update(|hosts| { hosts.insert(old.local_host_id.clone(), settings); });
                    state.connection_statuses.update(|statuses| { statuses.insert(old.local_host_id.clone(), ConnectionStatus::Connected); });
                    intent(NativeIntent::NewChat);
                    next_tick().await;
                    container.query_selector("[data-mobile-test='project-picker-none']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let backend = container.query_selector("[data-mobile-test='new-chat-backend']").unwrap().unwrap()
                        .dyn_into::<web_sys::HtmlSelectElement>().unwrap();
                    let agent = container.query_selector("[data-mobile-test='new-chat-agent']").unwrap().unwrap()
                        .dyn_into::<web_sys::HtmlSelectElement>().unwrap();
                    let settings = container.query_selector("[data-mobile-test='new-chat-session-settings']").unwrap().unwrap();
                    if !backend.value().is_empty() || agent.value() != "tyde-default"
                        || !settings.text_content().unwrap().contains("Backend defaults") {
                        return Err("The next host's displayed composer options must not contain previous-host configuration".into());
                    }
                    let composer = container.query_selector("[data-mobile-test='chat-input']").unwrap().unwrap()
                        .dyn_into::<web_sys::HtmlTextAreaElement>().unwrap();
                    composer.set_value("A separate host's new conversation");
                    composer.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
                    next_tick().await;
                    container.query_selector("[data-mobile-test='chat-send']").unwrap().unwrap()
                        .dyn_into::<HtmlElement>().unwrap().click();
                    next_tick().await;
                    let frames = bridge::test_sent_lines().into_iter().filter_map(|line| serde_json::from_str::<protocol::Envelope>(&line).ok())
                        .filter(|frame| frame.kind == FrameKind::SpawnAgent && frame.stream.spawn_parent().as_ref() == Some(&previous_stream)).collect::<Vec<_>>();
                    let payload = frames.last().ok_or("Send must cross the real protocol-send seam")?
                        .parse_payload::<protocol::SpawnAgentPayload>().unwrap();
                    if frames.len() != 2 || payload.custom_agent_id.is_some() || payload.project_id.is_some()
                        || !matches!(payload.params, protocol::SpawnAgentParams::New { backend_kind: protocol::BackendKind::Codex, session_settings: None, .. }) {
                        return Err("The next host's real SpawnAgent must not inherit a different host's custom agent, backend, model or project".into());
                    }
                } else if state.active_local_host_id.get_untracked().as_ref() != Some(&old.local_host_id)
                    || state.active_tab.get_untracked() != MobileTab::Settings
                    || container.query_selector("[data-mobile-test='bottom-nav']").unwrap().is_none()
                    || container.query_selector("[data-mobile-test='paired-host-origin']").unwrap().is_some() {
                    return Err("Native Pair navigation must not change the browser/PWA selection, tab or global navigation".into());
                }
                let selected_before_managed = state.active_local_host_id.get_untracked();
                let tab_before_managed = state.active_tab.get_untracked();
                complete_managed_pair_fixture(&state, &container, &boundary, &managed_response, false).await?;
                let managed = IndexedDbHostStore.list().await.unwrap().into_iter()
                    .find(|record| record.managed.as_ref().is_some_and(|managed| managed.pairing_id == managed_pairing_id && managed.device_id == managed_device_id))
                    .ok_or("Managed success must persist the exact redeemed identity before native navigation")?;
                if native {
                    if state.app_mode.get_untracked() != AppMode::Workspace
                        || state.active_local_host_id.get_untracked().as_ref() != Some(&managed.local_host_id)
                        || state.active_tab.get_untracked() != MobileTab::Home
                        || state.active_project.get_untracked().is_some() || state.native_chat_destination.get_untracked().is_some()
                        || container.query_selector("[data-mobile-test='home-view']").unwrap().is_none() {
                        return Err("Managed Pair completion must use its exact created typed record and the same native Home/ownership transition as direct Pair".into());
                    }
                    if matches!(state.active_host_connection_status(), ConnectionStatus::Connected) {
                        return Err("Managed Pair selection must not invent a completed relay/bootstrap connection".into());
                    }
                    let stopped = js_sys::Function::new_with_args("root", r#"
                        return new Promise(resolve => {
                            const settled = () => root.querySelector('[data-mobile-test="connection-banner-needs-action"]');
                            if (settled()) { resolve(); return; }
                            const observer = new MutationObserver(() => {
                                if (settled()) { observer.disconnect(); resolve(); }
                            });
                            observer.observe(root, {childList:true, subtree:true});
                        });
                    "#).call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
                    wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(stopped)).await.unwrap();
                } else if state.active_local_host_id.get_untracked() != selected_before_managed
                    || state.active_tab.get_untracked() != tab_before_managed
                    || container.query_selector("[data-mobile-test='bottom-nav']").unwrap().is_none() {
                    return Err("Returning a managed pairing identity must not alter the browser's existing selection/tab/navigation behavior".into());
                }
                if native {
                    let selected = state.active_local_host_id.get_untracked();
                    complete_managed_pair_fixture(&state, &container, &boundary, &failed_managed_response, true).await?;
                    let saved = IndexedDbHostStore.list().await.unwrap().into_iter()
                        .find(|record| record.managed.as_ref().is_some_and(|managed| managed.pairing_id == failed_pairing_id && managed.device_id == failed_device_id))
                        .ok_or("A pre-actor Keychain failure must preserve the saved pairing for explicit recovery")?;
                    let failure = container.query_selector("[data-mobile-test='pairing-failed-message']").unwrap();
                    if !matches!(state.app_mode.get_untracked(), AppMode::Pairing(crate::state::PairingScreen::Failed { .. }))
                        || failure.as_ref().and_then(|message| message.text_content()).as_deref()
                            != Some("Pairing was saved, but connection could not start: Native secret_read failed: Platform denied the secret read")
                        || state.active_local_host_id.get_untracked() != selected
                        || !state.paired_hosts.get_untracked().iter().any(|host| host.local_host_id == saved.local_host_id) {
                        return Err("Managed pre-actor platform failure must stay actionable, retain its pairing, and never navigate as a successful connection".into());
                    }
                    // Re-enter the production attach path with the persisted auto-connect record.
                    state.mobile_shell_error.set(None);
                    state.app_mode.set(AppMode::Workspace);
                    let denied_reads = js_sys::Reflect::get(&boundary.0, &"deniedReads".into()).unwrap().dyn_into::<js_sys::Map>().unwrap();
                    denied_reads.clear();
                    install_event_listeners(state.clone()).await;
                    next_tick().await;
                    if state.mobile_shell_error.get_untracked().is_some()
                        || !matches!(state.connection_statuses.get_untracked().get(&managed.local_host_id), Some(ConnectionStatus::Error(message)) if message == "Native secret_read failed: Platform denied the secret read")
                        || state.active_local_host_id.get_untracked().as_ref() != Some(&managed.local_host_id)
                        || denied_reads.size() != 1
                        || denied_reads.get(&managed.psk_keychain_key_id.as_ref().unwrap().0.clone().into()).as_f64() != Some(1.0) {
                        ownership_failures.push("Only the selected managed host's typed startup failure must surface; inactive pairing secrets must remain unread");
                    }
                    state.mobile_shell_error.set(None);
                    state.active_local_host_id.set(Some(saved.local_host_id.clone()));
                    state.connection_statuses.update(|statuses| { statuses.insert(saved.local_host_id.clone(), ConnectionStatus::Disconnected); });
                    next_tick().await;
                    let reconnect = container.query_selector("[data-mobile-test='connection-banner-reconnect']").unwrap()
                        .ok_or("The saved disconnected host must offer the normal Reconnect action")?;
                    // Failed replaces the old Disconnected component. Observe the
                    // current error/action, not the disposed button's attributes.
                    let completed = js_sys::Function::new_with_args("root,button", r#"
                        return new Promise(resolve => {
                            const settled = () => {
                                const error = root.querySelector('.connection-banner-inner.error .status-text');
                                const action = root.querySelector('[data-mobile-test="connection-banner-reconnect"]');
                                if (error && error.textContent === 'Native secret_read failed: Platform denied the secret read'
                                    && action && !action.disabled) { observer.disconnect(); resolve(); }
                            };
                            const observer = new MutationObserver(settled);
                            observer.observe(root, {childList:true,subtree:true,characterData:true,attributes:true,attributeFilter:['disabled']});
                            button.click(); settled();
                        });
                    "#).call2(&wasm_bindgen::JsValue::NULL, &container, &reconnect).unwrap();
                    wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(completed)).await.unwrap();
                    next_tick().await;
                    if state.mobile_shell_error.get_untracked().is_some()
                        || !matches!(state.connection_statuses.get_untracked().get(&saved.local_host_id), Some(ConnectionStatus::Error(message)) if message == "Native secret_read failed: Platform denied the secret read") {
                        ownership_failures.push("Reconnect must retain the connection owner's typed storage failure without a duplicate generic shell error");
                    }
                }
                if !ownership_failures.is_empty() { return Err(ownership_failures.join("; ")); }
                Ok(())
            }.await;
            paired.remove();
            status.remove();
            drop(handle);
            container.remove();
            for record in IndexedDbHostStore.list().await.unwrap() {
                if record.local_host_id == old.local_host_id
                    || record
                        .direct
                        .as_ref()
                        .is_some_and(|direct| direct.device_id == grant.device_id.0)
                    || record.managed.as_ref().is_some_and(|managed| {
                        (managed.pairing_id == managed_pairing_id
                            && managed.device_id == managed_device_id)
                            || (managed.pairing_id == failed_pairing_id
                                && managed.device_id == failed_device_id)
                    })
                {
                    if native {
                        // This is fixture teardown after unmount, not a user Delete.
                        // Native Delete is bootstrap-owned and covered across real
                        // documents in the retained-shell server/DOM scenario.
                        IndexedDbHostStore
                            .remove(&record.local_host_id)
                            .await
                            .unwrap();
                    } else {
                        bridge::forget_paired_host(&record.local_host_id)
                            .await
                            .unwrap();
                    }
                }
            }
            drop(boundary);
            if native {
                restore_loader_boundary();
            }
            assert!(result.is_ok(), "{}", result.unwrap_err());
        }
    }

    async fn complete_managed_pair_fixture(
        state: &AppState,
        container: &HtmlElement,
        boundary: &BrowserOverride,
        response: &serde_json::Value,
        fail_reads: bool,
    ) -> Result<(), String> {
        let begin = js_sys::Reflect::get(&boundary.0, &"beginManaged".into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        begin
            .call2(
                &wasm_bindgen::JsValue::NULL,
                &response.to_string().into(),
                &fail_reads.into(),
            )
            .unwrap();
        let mut offer = bridge::web::tests_support::sample_managed_payload();
        offer.host_label = "Tyde Host".into();
        offer.release_version =
            protocol::TydeReleaseVersion::parse(mobile_shell_types::native::NATIVE_CLIENT_RELEASE)
                .unwrap();
        state
            .app_mode
            .set(AppMode::Pairing(crate::state::PairingScreen::ServiceAuth {
                qr_uri: offer.to_uri().unwrap(),
                host_label: offer.host_label.clone(),
                auth: MobileServiceAuthState::Authenticated {
                    expires_at_ms: u64::MAX,
                },
            }));
        let ready = js_sys::Reflect::get(&boundary.0, &"redeemReady".into()).unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(ready))
            .await
            .unwrap();
        let completed = js_sys::Function::new_with_args("root", r#"
            if (!root.querySelector('[data-mobile-test="pairing-service-cancel"]')) throw new Error('Managed redemption must render its real in-flight screen');
            return new Promise(resolve => {
                const observer = new MutationObserver(() => {
                    if (!root.querySelector('[data-mobile-test="pairing-service-cancel"]')) {
                        observer.disconnect(); resolve();
                    }
                });
                observer.observe(root, {childList:true, subtree:true});
            });
        "#).call1(&wasm_bindgen::JsValue::NULL, container).map_err(|_| "Managed in-flight view is missing")?;
        let release = js_sys::Reflect::get(&boundary.0, &"releaseManaged".into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        release.call0(&wasm_bindgen::JsValue::NULL).unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(completed))
            .await
            .unwrap();
        Ok(())
    }

    struct BrowserOverride(wasm_bindgen::JsValue);

    impl Drop for BrowserOverride {
        fn drop(&mut self) {
            self.0
                .unchecked_ref::<js_sys::Function>()
                .call0(&wasm_bindgen::JsValue::NULL)
                .unwrap();
        }
    }

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn empty_host_settings() -> settings_model::HostSettings {
        settings_model::HostSettings {
            workbenches: Default::default(),
            resume_previous_agents: settings_model::default_resume_previous_agents(),
            pause_swarms_on_restart: false,
            review: Default::default(),
            self_improvement: Default::default(),
            enabled_backends: Vec::new(),
            default_backend: None,
            default_launch_profile_id: None,
            enable_mobile_connections: false,

            mobile_direct_hosting_enabled: false,
            mobile_direct_bind_addr: None,
            mobile_direct_public_origin: None,
            mobile_direct_bundle_dir: None,
            tyde_debug_mcp_enabled: false,
            tyde_agent_control_mcp_enabled: true,
            tyde_agent_control_max_depth: settings_model::default_agent_control_max_depth(),
            delegation_launch_profile_order:
                settings_model::default_delegation_launch_profile_order(),
            complexity_tiers_enabled: false,
            backend_tier_configs: Default::default(),
            background_agent_features: Default::default(),
            supervisor: Default::default(),
            usage_limits: Default::default(),
            code_intel: Default::default(),
            backend_config: Default::default(),
            launch_profiles: Default::default(),
            hermes_disabled_providers: Default::default(),
            voice: Default::default(),
            tychat: Default::default(),
            chatgpt_dots_enabled: false,
        }
    }

    fn fixture_user_agent(id: &str, session_id: &str) -> protocol::NewAgentPayload {
        protocol::NewAgentPayload {
            owner: None,
            swarm_membership: None,
            agent_id: protocol::AgentId(id.into()),
            name: id.into(),
            origin: protocol::AgentOrigin::User,
            tyde_permissions: Default::default(),
            backend_kind: protocol::BackendKind::Claude,
            launch_profile_id: None,
            workspace_roots: Vec::new(),
            custom_agent_id: None,
            team_id: None,
            team_member_id: None,
            project_id: None,
            parent_agent_id: None,
            session_id: Some(protocol::SessionId(session_id.into())),
            workflow: None,
            created_at_ms: 0,
            instance_stream: protocol::StreamPath(format!("/agent/{id}/instance")),
            activity_summary: Default::default(),
            activity: protocol::AgentActivity::Idle,
            review_recipient: false,
        }
    }

    fn fixture_session(host: &LocalHostId, id: &str) -> crate::state::SessionInfo {
        crate::state::SessionInfo {
            local_host_id: host.clone(),
            summary: protocol::SessionSummary {
                owner: None,
                id: protocol::SessionId(id.into()),
                backend_kind: protocol::BackendKind::Claude,
                launch_profile_id: None,
                workspace_roots: Vec::new(),
                project_id: None,
                alias: Some("A resumable session".into()),
                user_alias: None,
                parent_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                message_count: 0,
                token_count: None,
                resumable: true,
                compacted_from_session_id: None,
                compacted_to_session_id: None,
                compacted_at_ms: None,
                compaction_summary_preview: None,
            },
        }
    }

    fn fixture_host(id: &str, label: &str) -> PairedHostSummary {
        PairedHostSummary {
            local_host_id: LocalHostId(id.to_owned()),
            host_label: label.to_owned(),

            direct_origin: None,
            credential_fingerprint: "fp".to_owned(),
            auto_connect: false,
            last_connected_at_ms: None,
        }
    }

    fn resize_frame(frame: &web_sys::HtmlIFrameElement, width: i32, height: i32) {
        frame
            .set_attribute(
                "style",
                &format!("width:{width}px;height:{height}px;border:0"),
            )
            .unwrap();
    }

    fn set_frame_hidden(window: &web_sys::Window, hidden: bool) {
        js_sys::Function::new_with_args(
            "w,hidden",
            r#"
            for (const key of ['hidden', 'visibilityState']) delete w.document[key];
            if (hidden) {
                Object.defineProperty(w.document, 'hidden', {configurable:true, value:true});
                Object.defineProperty(w.document, 'visibilityState', {configurable:true, value:'hidden'});
            }
            w.document.dispatchEvent(new w.Event('visibilitychange'));
        "#,
        )
        .call2(&wasm_bindgen::JsValue::NULL, window, &hidden.into())
        .unwrap();
    }

    fn viewport_reading(window: &web_sys::Window, key: &str, value: i32) -> BrowserOverride {
        BrowserOverride(
            js_sys::Function::new_with_args(
                "w,key,value",
                r#"
                const viewport = w.visualViewport;
                const saved = Object.getOwnPropertyDescriptor(viewport, key);
                Object.defineProperty(viewport, key, {configurable:true, value});
                viewport.dispatchEvent(new w.Event('resize'));
                return () => {
                    if (saved) Object.defineProperty(viewport, key, saved);
                    else delete viewport[key];
                    viewport.dispatchEvent(new w.Event('resize'));
                };
            "#,
            )
            .call3(
                &wasm_bindgen::JsValue::NULL,
                window,
                &key.into(),
                &value.into(),
            )
            .unwrap(),
        )
    }

    async fn render_shell(frame: &web_sys::HtmlIFrameElement) {
        next_tick().await;
        for _ in 0..2 {
            let rendered = js_sys::Promise::new(&mut |resolve, _reject| {
                frame
                    .content_window()
                    .unwrap()
                    .request_animation_frame(&resolve)
                    .unwrap();
            });
            wasm_bindgen_futures::JsFuture::from(rendered)
                .await
                .unwrap();
        }
    }

    fn mobile_frame(width: i32, height: i32) -> (web_sys::HtmlIFrameElement, HtmlElement) {
        let document = web_sys::window().unwrap().document().unwrap();
        let frame = document
            .create_element("iframe")
            .unwrap()
            .dyn_into::<web_sys::HtmlIFrameElement>()
            .unwrap();
        resize_frame(&frame, width, height);
        document.body().unwrap().append_child(&frame).unwrap();
        let frame_document = frame.content_document().unwrap();
        let style = frame_document.create_element("style").unwrap();
        style.set_text_content(Some(concat!(
            include_str!("../vendor/web-shell/shell.css"),
            include_str!("../styles.css")
        )));
        frame_document.body().unwrap().append_child(&style).unwrap();
        let container = document
            .create_element("div")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        frame_document
            .body()
            .unwrap()
            .append_child(&container)
            .unwrap();
        (frame, container)
    }

    #[wasm_bindgen_test]
    async fn one_chat_mount_preserves_transcript_and_composer_draft() {
        let (frame, container) = mobile_frame(393, 852);
        let frame_document = frame.content_document().unwrap();
        let host = LocalHostId("composer-host".to_owned());
        let agent_id = protocol::AgentId("composer-agent".to_owned());
        let agent_ref = crate::state::AgentRef {
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
        };
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Connected);
        });
        state.host_settings_by_host.update(|settings| {
            settings.insert(host.clone(), empty_host_settings());
        });
        // Connected without a current-stream bootstrap correctly renders Home's
        // loading state, not the dashboard cards exercised below.
        let host_stream = protocol::StreamPath("/host/composer".to_owned());
        state.host_streams.update(|streams| {
            streams.insert(host.clone(), host_stream.clone());
        });
        state.bootstrapped_host_streams.update(|streams| {
            streams.insert(host.clone(), host_stream);
        });
        state.agents.set(vec![crate::state::AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
            name: "Composer agent".to_owned(),
            origin: protocol::AgentOrigin::User,
            backend_kind: protocol::BackendKind::Codex,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            // Keep a real Fork action while the lifecycle toggles idle/working.
            session_id: Some(protocol::SessionId("composer-session".to_owned())),
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: protocol::StreamPath("/agent/composer-agent/instance".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }]);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host,
            agent_id,
        }));
        state.agent_loaded.update(|loaded| {
            loaded.insert(agent_ref.clone());
        });
        state.push_chat_message_entry(
            &agent_ref,
            crate::state::ChatMessageEntry::new(protocol::ChatMessage {
                inline_images: Vec::new(),
                origin: None,
                message_id: None,
                timestamp: 0,
                sender: protocol::MessageSender::User,
                content: "Preserve this transcript".to_owned(),
                reasoning: None,
                tool_calls: Vec::new(),
                model_info: None,
                token_usage: None,
                context_breakdown: None,
                images: None,
            }),
        );
        let entry = state
            .chat_messages
            .with_untracked(|messages| messages[&agent_ref][0].clone());
        for _ in 0..40 {
            state.push_chat_message_entry(&agent_ref, entry.clone());
        }
        state.app_mode.set(AppMode::Workspace);
        state.viewing_chat.set(true);
        state.set_chat_input("preserved draft".to_owned());
        let state_for_mount = state.clone();
        let mount = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <AppSurface /> }
        });
        next_tick().await;

        let transcript = container
            .query_selector("[data-mobile-test='chat-transcript']")
            .unwrap()
            .expect("one chat mount keeps the transcript visible");
        assert!(
            transcript
                .text_content()
                .unwrap_or_default()
                .contains("Preserve this transcript")
        );
        let input = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .expect("one chat mount keeps the composer visible")
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        assert_eq!(input.value(), "preserved draft");

        let send = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .unwrap();
        let reachable = || {
            let rect = send.get_bounding_client_rect();
            frame_document
                .element_from_point(
                    (rect.x() + rect.width() / 2.0) as f32,
                    (rect.y() + rect.height() / 2.0) as f32,
                )
                .is_some_and(|hit| send.contains(Some(&hit)))
        };
        wasm_bindgen_test::console_log!(
            "Mounted shell geometry: shell={} send={} input={} content={}",
            container
                .query_selector(".mobile-app")
                .unwrap()
                .unwrap()
                .outer_html()
                .split('>')
                .next()
                .unwrap_or_default(),
            send.get_bounding_client_rect().bottom(),
            input.get_bounding_client_rect().bottom(),
            transcript.get_bounding_client_rect().bottom()
        );
        assert!(reachable(), "the shared shell composer is reachable");
        render_shell(&frame).await;
        let scroller: HtmlElement = container
            .query_selector("[data-mobile-test='chat-messages']")
            .unwrap()
            .unwrap()
            .unchecked_into();
        scroller.set_scroll_top(scroller.scroll_height());
        render_shell(&frame).await;
        let dock = container
            .query_selector("[data-mobile-test='chat-bottom-dock']")
            .unwrap()
            .unwrap();
        let shell = container.query_selector(".mobile-app").unwrap().unwrap();
        let assert_bottom_gap = |element: &web_sys::Element, expected: f64| {
            let gap = shell.get_bounding_client_rect().bottom()
                - element.get_bounding_client_rect().bottom();
            assert!(
                (gap - expected).abs() <= 1.0,
                "bottom chrome must keep the intended edge distance: expected={expected}, actual={gap}"
            );
        };
        // CSS safe-area inputs reproduce the measured iPhone spacing without
        // pretending an iframe supplies a physical keyboard or status bar.
        let safe_area = frame_document.create_element("style").unwrap();
        safe_area.set_text_content(Some(".mobile-app { --tws-safe-bottom: 34px; }"));
        frame_document
            .body()
            .unwrap()
            .append_child(&safe_area)
            .unwrap();
        render_shell(&frame).await;
        assert_bottom_gap(&dock, 26.0);
        let standalone_readings = || {
            BrowserOverride(js_sys::Function::new_with_args("w", r#"
                const entries = [[w.navigator, 'standalone', true],
                    [w.screen, 'height', 852],
                    [w.document.documentElement, 'clientHeight', 793],
                    [w.visualViewport, 'height', 793]];
                const clipStyle = w.document.createElement('style');
                clipStyle.textContent = 'html[data-tws-document], html[data-tws-document] body {height:793px}';
                w.document.body.append(clipStyle);
                const saved = entries.map(([object, key]) => Object.getOwnPropertyDescriptor(object, key));
                entries.forEach(([object, key, value]) => Object.defineProperty(object, key, {configurable:true, value}));
                w.dispatchEvent(new w.Event('resize'));
                return () => {
                    clipStyle.remove();
                    entries.forEach(([object, key], i) => {
                        if (saved[i]) Object.defineProperty(object, key, saved[i]);
                        else delete object[key];
                    });
                    w.dispatchEvent(new w.Event('resize'));
                };
            "#).call1(&wasm_bindgen::JsValue::NULL, &frame.content_window().unwrap()).unwrap())
        };
        let assert_physical_bottom = |element: &web_sys::Element, expected: f64| {
            let bottom = element.get_bounding_client_rect().bottom();
            wasm_bindgen_test::console_log!(
                "Standalone chrome bottom={bottom}, expected={expected}"
            );
            assert!(
                (bottom - expected).abs() <= 1.0,
                "standalone chrome reaches the physical edge: expected={expected}, actual={bottom}"
            );
        };
        let readings = standalone_readings();
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 59px; --tws-safe-bottom: 34px; }",
        ));
        render_shell(&frame).await;
        assert_physical_bottom(&dock, 852.0 - 26.0);
        for element in [
            frame_document.document_element().unwrap(),
            frame_document.body().unwrap().into(),
        ] {
            wasm_bindgen_test::console_log!(
                "Recovered paint surface: tag={}, height={}, inline_height={}, shell_height={}",
                element.tag_name(),
                element.get_bounding_client_rect().height(),
                element
                    .unchecked_ref::<HtmlElement>()
                    .style()
                    .get_property_value("height")
                    .unwrap(),
                shell.get_bounding_client_rect().height()
            );
            assert!(
                (element.get_bounding_client_rect().height() - 852.0).abs() <= 1.0,
                "the document paint surface must grow with the recovered shell"
            );
        }
        scroller.set_scroll_top(100);
        assert!(scroller.get_bounding_client_rect().top() >= 59.0);
        assert!(
            !frame_document
                .element_from_point(100.0, 30.0)
                .is_some_and(|hit| scroller.contains(Some(&hit))),
            "transcript is clipped below the status-bar clock"
        );
        assert!(
            reachable(),
            "recovered composer remains inside the paintable viewport"
        );
        input.focus().unwrap();
        render_shell(&frame).await;
        assert_physical_bottom(&dock, 852.0 - 26.0);
        assert!(reachable(), "uncontracted focused Send remains reachable");
        assert!(
            (frame_document
                .document_element()
                .unwrap()
                .get_bounding_client_rect()
                .height()
                - 852.0)
                .abs()
                <= 1.0,
            "focus must retain the recovered document paint surface"
        );
        let keyboard_readings = BrowserOverride(js_sys::Function::new_with_args("w", r#"
            const entries = [[w.screen, 'height', 932], [w.document.documentElement, 'clientHeight', 873],
                [w.visualViewport, 'height', 546], [w.visualViewport, 'offsetTop', 327],
                [w.visualViewport, 'pageTop', 386], [w, 'scrollY', 386]];
            const saved = entries.map(([object, key]) => Object.getOwnPropertyDescriptor(object, key));
            entries.forEach(([object, key, value]) => Object.defineProperty(object, key, {configurable:true, value}));
            const root = w.document.querySelector('.mobile-app');
            const transform = root.style.transform;
            root.style.transform = 'translateY(-327px)';
            w.dispatchEvent(new w.Event('resize'));
            return () => {
                root.style.transform = transform;
                entries.forEach(([object, key], i) => {
                    if (saved[i]) Object.defineProperty(object, key, saved[i]);
                    else delete object[key];
                });
                w.dispatchEvent(new w.Event('resize'));
            };
        "#).call1(&wasm_bindgen::JsValue::NULL, &frame.content_window().unwrap()).unwrap());
        render_shell(&frame).await;
        wasm_bindgen_test::console_log!(
            "Legacy keyboard shell top={}, composer bottom={}",
            shell.get_bounding_client_rect().top(),
            dock.get_bounding_client_rect().bottom()
        );
        assert!(
            shell.get_bounding_client_rect().top().abs() <= 1.0,
            "legacy keyboard pan must not shift the shell under the clock"
        );
        let header = container.query_selector(".chat-header").unwrap().unwrap();
        assert!(header.get_bounding_client_rect().top() >= 59.0);
        assert!(scroller.get_bounding_client_rect().top() >= 59.0);
        assert_physical_bottom(&dock, 546.0 - 10.0);
        assert!(
            reachable(),
            "keyboard-open visual Send center must hit Send"
        );
        assert_eq!(input.value(), "preserved draft");
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 0px; --tws-safe-bottom: 34px; }",
        ));
        js_sys::Function::new_with_args(
            "w",
            r#"
            Object.defineProperty(w.visualViewport, 'height', {configurable:true, value:487});
            Object.defineProperty(w.visualViewport, 'offsetTop', {configurable:true, value:386});
            w.document.querySelector('.mobile-app').style.transform = 'translateY(-386px)';
            w.dispatchEvent(new w.Event('resize'));
        "#,
        )
        .call1(
            &wasm_bindgen::JsValue::NULL,
            &frame.content_window().unwrap(),
        )
        .unwrap();
        render_shell(&frame).await;
        assert_physical_bottom(&dock, 487.0 - 10.0);
        assert!(reachable(), "fresh keyboard Send remains reachable");
        assert_eq!(input.value(), "preserved draft");
        drop(keyboard_readings);
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 59px; --tws-safe-bottom: 34px; }",
        ));
        input.blur().unwrap();
        render_shell(&frame).await;
        assert_physical_bottom(&dock, 852.0 - 26.0);
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 0px; --tws-safe-bottom: 34px; }",
        ));
        render_shell(&frame).await;
        assert_physical_bottom(&dock, 793.0 - 26.0);
        drop(readings);
        safe_area.set_text_content(Some(".mobile-app { --tws-safe-bottom: 0px; }"));
        render_shell(&frame).await;
        assert_bottom_gap(&dock, 8.0);
        // Linux WebKit loses the transcript end during resize. Disable Chrome's
        // automatic anchoring so this flow requires Tyde's scroll owner too.
        scroller
            .style()
            .set_property("overflow-anchor", "none")
            .unwrap();
        scroller.set_scroll_top(scroller.scroll_height());
        render_shell(&frame).await;
        for (width, height) in [(951, 585), (382, 580), (669, 867), (385, 571), (393, 852)] {
            resize_frame(&frame, width, height);
            render_shell(&frame).await;
            assert!(
                (scroller.scroll_height() - scroller.client_height() - scroller.scroll_top()).abs()
                    <= 1,
                "resizing a thread at its end must retain the latest message"
            );
        }
        let clearance =
            dock.get_bounding_client_rect().top() - transcript.get_bounding_client_rect().bottom();
        wasm_bindgen_test::console_log!("Transcript end clearance={clearance}");
        assert!(
            (clearance - 12.0).abs() <= 1.0,
            "exactly one measured end clearance, no empty typing spacer: {clearance}"
        );
        scroller.set_scroll_top(100);
        scroller
            .dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        state.push_chat_message_entry(&agent_ref, entry);
        render_shell(&frame).await;
        assert!(
            (scroller.scroll_top() - 100).abs() <= 1,
            "shared shell leaves history anchoring to Tyde"
        );
        input.focus().unwrap();
        input.set_selection_range(2, 8).unwrap();
        let original_input = input.clone();
        // Real iframe resizing replaces the retired controller's synthetic
        // --app-height writes. It proves layout, not native IME coverage.
        for (width, height) in [
            (393, 516),
            (852, 130),
            (852, 51),
            (320, 568),
            (430, 932),
            (932, 430),
            (382, 580),
            (669, 867),
            (951, 585),
            (1024, 768),
            (385, 571),
            (393, 852),
        ] {
            resize_frame(&frame, width, height);
            render_shell(&frame).await;
            let current = container
                .query_selector("[data-mobile-test='chat-input']")
                .unwrap()
                .unwrap();
            assert!(
                original_input.is_same_node(Some(&current)),
                "resize must retain the actual textarea"
            );
            assert_eq!(input.value(), "preserved draft");
            assert_eq!(input.selection_start().unwrap(), Some(2));
            assert_eq!(input.selection_end().unwrap(), Some(8));
            assert!(
                transcript.is_same_node(
                    container
                        .query_selector("[data-mobile-test='chat-transcript']")
                        .unwrap()
                        .as_ref()
                        .map(|element| element.as_ref())
                )
            );
            let header = container.query_selector(".chat-header").unwrap().unwrap();
            let header_bounds = header.get_bounding_client_rect();
            let dock_bounds = dock.get_bounding_client_rect();
            assert!(
                dock_bounds.width() <= 840.0,
                "the composer retains its readable rail"
            );
            // This browser fixture has no native-host marker. Its restored capsule
            // shares the composer rails, not the native-only full-width header.
            assert!(
                header_bounds.width() <= 840.0,
                "the browser header retains its readable rail"
            );
            assert!(
                (header_bounds.left() - dock_bounds.left()).abs() <= 1.0
                    && (header_bounds.right() - dock_bounds.right()).abs() <= 1.0,
                "browser header and composer must share the same rails"
            );
            for selector in [".chat-back-button", ".send-button"] {
                let control = container.query_selector(selector).unwrap().unwrap();
                let bounds = control.get_bounding_client_rect();
                assert!(
                    bounds.width() >= 44.0 && bounds.height() >= 44.0,
                    "{selector} must remain a full touch target"
                );
            }
            wasm_bindgen_test::console_log!(
                "Shell resize {width}x{height}: send_top={} send_bottom={} shell={} viewport={} document_h={}",
                send.get_bounding_client_rect().top(),
                send.get_bounding_client_rect().bottom(),
                container
                    .query_selector(".mobile-app")
                    .unwrap()
                    .unwrap()
                    .get_attribute("style")
                    .unwrap_or_default(),
                frame
                    .content_window()
                    .unwrap()
                    .visual_viewport()
                    .unwrap()
                    .height(),
                frame_document.document_element().unwrap().client_height()
            );
            let send_bounds = send.get_bounding_client_rect();
            let hit = frame_document.element_from_point(
                (send_bounds.x() + send_bounds.width() / 2.0) as f32,
                (send_bounds.y() + send_bounds.height() / 2.0) as f32,
            );
            wasm_bindgen_test::console_log!(
                "Composer hit test: send_left={} send_width={} hit_tag={:?} hit_class={:?} frame_hidden={}",
                send_bounds.left(),
                send_bounds.width(),
                hit.as_ref().map(web_sys::Element::tag_name),
                hit.as_ref().map(web_sys::Element::class_name),
                frame_document.hidden()
            );
            assert!(
                reachable(),
                "composer hit target is reachable at {width}x{height}"
            );
            assert_bottom_gap(&dock, if height < 181 { 2.0 } else { 8.0 });
            assert!(send.get_bounding_client_rect().bottom() <= f64::from(height));
            assert!(
                frame_document
                    .active_element()
                    .unwrap()
                    .is_same_node(Some(&input))
            );
        }
        // Background ends owned editing; return keeps the draft and selection
        // and waits for a tap instead of refocusing.
        assert!(!frame_document.hidden());
        let frame_window = frame.content_window().unwrap();
        for hidden in [true, false] {
            set_frame_hidden(&frame_window, hidden);
            render_shell(&frame).await;
            assert_eq!(frame_document.hidden(), hidden);
            assert!(
                !frame_document
                    .active_element()
                    .is_some_and(|active| active.is_same_node(Some(&input))),
                "hidden={hidden}: background must end composer editing without refocus"
            );
            assert_eq!(input.value(), "preserved draft");
            assert_eq!(state.chat_input.get_untracked(), "preserved draft");
            assert_eq!(input.selection_start().unwrap(), Some(2));
            assert_eq!(input.selection_end().unwrap(), Some(8));
        }
        // iOS can report a stale contracted viewport with no keyboard after a
        // foreign-keyboard round trip; unfocused, it must not strand the shell.
        let stale_contraction = viewport_reading(&frame_window, "height", 492);
        render_shell(&frame).await;
        assert_eq!(frame_window.visual_viewport().unwrap().height(), 492.0);
        assert!(
            (shell.get_bounding_client_rect().height() - 852.0).abs() <= 1.0,
            "unfocused stale contraction must keep the full shell: {}",
            shell.get_bounding_client_rect().height()
        );
        assert!(!shell.has_attribute("data-tws-keyboard"));
        drop(stale_contraction);
        render_shell(&frame).await;
        assert_bottom_gap(&dock, 8.0);
        assert!(reachable(), "returned composer remains reachable");
        input.focus().unwrap();
        assert_eq!(input.selection_start().unwrap(), Some(2));
        assert_eq!(input.selection_end().unwrap(), Some(8));
        // The old gate rejected a 307.19 ms sample despite correct Send hit
        // geometry. Assert before and after the reactive flush, not host speed.
        let set_input = js_sys::Function::new_with_args(
            "input,value",
            r#"
            input.value = value;
            input.dispatchEvent(new InputEvent('input', {bubbles:true, inputType:'insertText'}));
        "#,
        );
        let contact = js_sys::Function::new_with_args(
            "button,type,x,y",
            r#"
            button.dispatchEvent(new PointerEvent(type, {
                bubbles:true, pointerType:'touch', clientX:x, clientY:y, pointerId:1
            }));
        "#,
        );
        let center = || {
            let r = send.get_bounding_client_rect();
            (r.x() + r.width() / 2.0, r.y() + r.height() / 2.0)
        };
        let hit_at = |point: (f64, f64)| {
            frame_document
                .element_from_point(point.0 as f32, point.1 as f32)
                .unwrap()
        };
        let down_or_up = |kind: &str, point: (f64, f64)| {
            contact
                .call4(
                    &wasm_bindgen::JsValue::NULL,
                    &send,
                    &kind.into(),
                    &point.0.into(),
                    &point.1.into(),
                )
                .unwrap();
        };
        let hold_clock = BrowserOverride(
            js_sys::Function::new_no_args(
                r#"
            const set = window.setTimeout, clear = window.clearTimeout;
            const pending = new Map(); let id = 1000000000;
            window.setTimeout = function(callback, delay, ...args) {
                if (delay !== 450) return set.call(this, callback, delay, ...args);
                pending.set(++id, () => callback(...args)); return id;
            };
            window.clearTimeout = function(id) {
                if (!pending.delete(id)) clear.call(this, id);
            };
            return () => { window.setTimeout = set; window.clearTimeout = clear; };
        "#,
            )
            .call0(&wasm_bindgen::JsValue::NULL)
            .unwrap(),
        );
        let contact_guard = crate::bridge::test_defer_sends();
        for resize_during_contact in [false, true] {
            for (shape, draft) in [
                ("wrap", "a wrapped composing draft ".repeat(10)),
                ("shrink", "short".to_owned()),
                ("newline", "one\ntwo\nthree\nfour\nfive\nsix".to_owned()),
                ("shrink", "short".to_owned()),
                ("maxheight", "line\n".repeat(40)),
                ("shrink", "short".to_owned()),
            ] {
                let attempts_before = crate::bridge::test_send_attempts();
                let original_height = input.get_bounding_client_rect().height();
                let original_point = center();
                if resize_during_contact {
                    down_or_up("pointerdown", original_point);
                }
                set_input
                    .call2(&wasm_bindgen::JsValue::NULL, &input, &draft.clone().into())
                    .unwrap();
                let point = if resize_during_contact {
                    original_point
                } else {
                    center()
                };
                if !resize_during_contact {
                    down_or_up("pointerdown", point);
                }
                assert!(
                    reachable(),
                    "Send must be reachable synchronously during resize"
                );
                assert!(
                    send.contains(Some(&hit_at(point))),
                    "Contact must remain on Send before the reactive flush"
                );
                assert!(input.value() == draft && state.chat_input.get_untracked() == draft);
                next_tick().await;
                let height = input.get_bounding_client_rect().height();
                if shape == "shrink" {
                    assert!(height < original_height, "short draft must shrink");
                } else {
                    assert!(height > original_height, "multiline draft must grow");
                }
                if shape == "maxheight" {
                    let max = frame
                        .content_window()
                        .unwrap()
                        .get_computed_style(&input)
                        .unwrap()
                        .unwrap()
                        .get_property_value("max-height")
                        .unwrap()
                        .trim_end_matches("px")
                        .parse::<f64>()
                        .unwrap();
                    assert!(
                        (height - max).abs() <= 1.0,
                        "long draft reaches the CSS cap"
                    );
                    assert!(
                        f64::from(input.scroll_height()) > height,
                        "capped draft scrolls internally"
                    );
                }
                assert!(send.is_connected());
                assert!(
                    send.is_same_node(
                        container
                            .query_selector("[data-mobile-test='chat-send']")
                            .unwrap()
                            .as_ref()
                            .map(|element| element.as_ref())
                    )
                );
                assert!(!send.has_attribute("disabled"));
                assert!(
                    reachable(),
                    "current Send center remains reachable during resize"
                );
                assert!(
                    send.contains(Some(&hit_at(point))),
                    "original contact stays on Send during resize"
                );
                assert!(input.value() == draft && state.chat_input.get_untracked() == draft);
                down_or_up("pointerup", point);
                send.unchecked_ref::<HtmlElement>().click();
                next_tick().await;
                assert_eq!(crate::bridge::test_send_attempts(), attempts_before + 1);
                let lines = crate::bridge::test_sent_lines();
                assert_eq!(lines.len(), attempts_before + 1);
                let sent: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
                // Send now carries one typed cancel-and-deliver operation; the
                // original resized draft must survive inside that operation.
                assert_eq!(sent["kind"], "human_input");
                let submission: protocol::HumanInputPayload =
                    serde_json::from_value(sent["payload"].clone()).unwrap();
                assert_eq!(
                    submission.action,
                    protocol::HumanInputAction::InterruptAndSend
                );
                assert!(!submission.id.0.is_empty());
                assert!(
                    submission.input.message == draft.trim(),
                    "resized draft reaches local admission"
                );
                crate::bridge::test_resolve_next_send();
                next_tick().await;
                next_tick().await;
                assert!(input.value().is_empty());
                // Restore the shape for the next grow/shrink contact.
                set_input
                    .call2(&wasm_bindgen::JsValue::NULL, &input, &draft.into())
                    .unwrap();
                next_tick().await;
            }
        }
        set_input
            .call2(
                &wasm_bindgen::JsValue::NULL,
                &input,
                &"preserved draft".into(),
            )
            .unwrap();
        next_tick().await;
        crate::dispatch::reset_inbound_seq_for_host(&agent_ref.local_host_id);
        for (seq, activity) in [
            protocol::AgentActivity::Thinking,
            protocol::AgentActivity::Idle,
        ]
        .into_iter()
        .enumerate()
        {
            let attempts_before = crate::bridge::test_send_attempts();
            let point = center();
            down_or_up("pointerdown", point);
            crate::dispatch::dispatch_envelope(
                &state,
                &agent_ref.local_host_id,
                protocol::Envelope::from_payload(
                    protocol::StreamPath("/agent/composer-agent/instance".to_owned()),
                    protocol::FrameKind::AgentActivityChanged,
                    seq as u64,
                    &protocol::AgentActivityChangedPayload { activity },
                )
                .unwrap(),
            );
            crate::dispatch::apply_chat_event(
                &state,
                &agent_ref,
                protocol::ChatEvent::TypingStatusChanged(
                    activity == protocol::AgentActivity::Thinking,
                ),
            );
            crate::dispatch::apply_chat_event(
                &state,
                &agent_ref,
                protocol::ChatEvent::StreamStart(protocol::StreamStartData {
                    agent: "fixture".to_owned(),
                    model: None,
                }),
            );
            crate::dispatch::apply_chat_event(
                &state,
                &agent_ref,
                protocol::ChatEvent::StreamDelta(protocol::StreamTextDeltaData {
                    text: "streamed output".to_owned(),
                }),
            );
            next_tick().await;
            assert!(
                container
                    .query_selector("[data-mobile-test='chat-streaming']")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .unwrap()
                    .contains("streamed output")
            );
            assert!(send.is_connected());
            assert!(
                send.is_same_node(
                    container
                        .query_selector("[data-mobile-test='chat-send']")
                        .unwrap()
                        .as_ref()
                        .map(|element| element.as_ref())
                )
            );
            assert_eq!(send.text_content().unwrap().trim(), "Send");
            assert!(!send.has_attribute("disabled"));
            assert!(reachable() && send.contains(Some(&hit_at(point))));
            let ring = container
                .query_selector("[data-mobile-test='chat-thinking-ring']")
                .unwrap();
            assert_eq!(
                ring.is_some(),
                activity == protocol::AgentActivity::Thinking
            );
            if let Some(ring) = ring {
                let style = frame
                    .content_window()
                    .unwrap()
                    .get_computed_style(&ring)
                    .unwrap()
                    .unwrap();
                assert_eq!(style.get_property_value("pointer-events").unwrap(), "none");
            }
            assert!(
                container
                    .query_selector("[data-mobile-test='chat-thinking']")
                    .unwrap()
                    .is_none(),
                "the restored working edge never adds a transcript status row"
            );
            down_or_up("pointerup", point);
            send.unchecked_ref::<HtmlElement>().click();
            next_tick().await;
            assert_eq!(crate::bridge::test_send_attempts(), attempts_before + 1);
            let lines = crate::bridge::test_sent_lines();
            assert_eq!(lines.len(), attempts_before + 1);
            let sent: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
            assert_eq!(sent["kind"], "human_input");
            let submission: protocol::HumanInputPayload =
                serde_json::from_value(sent["payload"].clone()).unwrap();
            assert_eq!(
                submission.action,
                protocol::HumanInputAction::InterruptAndSend,
                "lifecycle must not change the single cancel-and-deliver operation"
            );
            assert!(!submission.id.0.is_empty());
            assert_eq!(submission.input.message, "preserved draft");
            crate::bridge::test_resolve_next_send();
            next_tick().await;
            next_tick().await;
            set_input
                .call2(
                    &wasm_bindgen::JsValue::NULL,
                    &input,
                    &"preserved draft".into(),
                )
                .unwrap();
            next_tick().await;
            wasm_bindgen_test::console_log!(
                "LIFECYCLE_CONTACT activity={:?} node_same=true center_hit=true original_hit=true human_input=1",
                activity
            );
        }
        let attempts_before_overlays = crate::bridge::test_send_attempts();
        // A menu intentionally catches the first outside tap. Closing it must remove interception.
        let toggle = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .unwrap();
        for iteration in 0..2 {
            let point = center();
            toggle
                .dispatch_event(&web_sys::MouseEvent::new("contextmenu").unwrap())
                .unwrap();
            next_tick().await;
            for (edge, activity) in [
                protocol::AgentActivity::Thinking,
                protocol::AgentActivity::Idle,
            ]
            .into_iter()
            .enumerate()
            {
                crate::dispatch::dispatch_envelope(
                    &state,
                    &agent_ref.local_host_id,
                    protocol::Envelope::from_payload(
                        protocol::StreamPath("/agent/composer-agent/instance".to_owned()),
                        protocol::FrameKind::AgentActivityChanged,
                        2 + iteration * 2 + edge as u64,
                        &protocol::AgentActivityChangedPayload { activity },
                    )
                    .unwrap(),
                );
                next_tick().await;
                assert_eq!(
                    container
                        .query_selector("[data-mobile-test='chat-send-menu-steer']")
                        .unwrap()
                        .is_some(),
                    activity == protocol::AgentActivity::Thinking,
                    "Steer is a lifecycle-dependent menu item, not the stable primary"
                );
                assert!(send.is_connected());
                assert!(
                    send.is_same_node(Some(
                        &container
                            .query_selector("[data-mobile-test='chat-send']")
                            .unwrap()
                            .unwrap()
                    ))
                );
            }
            let backdrop = container
                .query_selector("[data-mobile-test='chat-send-menu-backdrop']")
                .unwrap()
                .unwrap();
            assert!(
                backdrop.is_same_node(Some(&hit_at(point))),
                "open menu deliberately intercepts original Send contact"
            );
            assert!(backdrop.is_same_node(Some(&hit_at(center()))));
            hit_at(point).unchecked_ref::<HtmlElement>().click();
            next_tick().await;
            assert!(!backdrop.is_connected());
            assert!(
                reachable() && send.contains(Some(&hit_at(point))),
                "closed menu must leave no stale interceptor"
            );
        }
        crate::dispatch::apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                tool_call_id: "contact-background".to_owned(),
                execution_mode: protocol::ToolExecutionMode::Background,
                cancellable: false,
                update: protocol::ToolProgressUpdate::Other {
                    payload: serde_json::json!({"description":"Background task"}),
                },
            }),
        );
        next_tick().await;
        let drawer_toggle = container
            .query_selector("[data-mobile-test='activity-toggle']")
            .unwrap()
            .unwrap();
        let point = center();
        for open in [true, false] {
            drawer_toggle.unchecked_ref::<HtmlElement>().click();
            next_tick().await;
            assert_eq!(
                drawer_toggle.get_attribute("aria-expanded").as_deref(),
                Some(if open { "true" } else { "false" })
            );
            assert!(
                reachable() && send.contains(Some(&hit_at(point))),
                "drawer transition must not intercept Send"
            );
            render_shell(&frame).await;
            let settled = js_sys::Function::new_with_args(
                "document",
                r#"
                return Promise.all(document.getAnimations()
                    .filter(animation => animation.effect.getComputedTiming().iterations !== Infinity)
                    .map(animation => animation.finished));
            "#,
            )
            .call1(&wasm_bindgen::JsValue::NULL, &frame_document)
            .unwrap();
            wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(settled))
                .await
                .unwrap();
            render_shell(&frame).await;
            assert!(
                reachable() && send.contains(Some(&hit_at(point))),
                "settled drawer must not intercept Send"
            );
        }
        wasm_bindgen_test::console_log!(
            "OVERLAY_CONTACT menu_open=intercept menu_closed=reachable drawer_open_closed=reachable"
        );
        assert_eq!(
            crate::bridge::test_send_attempts(),
            attempts_before_overlays,
            "overlay disclosure and dismissal do not submit"
        );
        drop(contact_guard);
        drop(hold_clock);
        input.blur().unwrap();
        state.active_agent.set(None);
        render_shell(&frame).await;
        let options = container
            .query_selector("[data-mobile-test='new-chat-options']")
            .unwrap()
            .unwrap();
        let intro = container
            .query_selector("[data-mobile-test='chat-empty-new']")
            .unwrap()
            .unwrap();
        assert_eq!(scroller.scroll_top(), 0, "new-chat setup starts at the top");
        // Air measured landscape safe insets of 47px/62px. Supply the CSS
        // inputs, not a claim that an iframe reproduces native keyboards.
        for (width, height, safe) in [
            (320, 369, 0),
            (440, 956, 0),
            (844, 142, 47),
            (844, 390, 47),
            (956, 86, 62),
            (956, 82, 62),
            (956, 330, 62),
            (440, 956, 0),
        ] {
            safe_area.set_text_content(Some(&format!(
                ".mobile-app {{ --tws-safe-bottom: 0px; --tws-safe-left: {safe}px; --tws-safe-right: {safe}px; }}"
            )));
            resize_frame(&frame, width, height);
            render_shell(&frame).await;
            assert!(
                options.get_bounding_client_rect().bottom()
                    <= intro.get_bounding_client_rect().top(),
                "new-chat setup and introduction share non-overlapping flow"
            );
            for element in [&options, &intro, &dock] {
                let rect = element.get_bounding_client_rect();
                assert!(
                    rect.left() >= f64::from(safe) && rect.right() <= f64::from(width - safe),
                    "new-chat content stays inside horizontal safe insets at {width}x{height}"
                );
            }
            assert!(reachable(), "new-chat Send stays reachable after resize");
            assert!(
                input.is_same_node(
                    container
                        .query_selector("[data-mobile-test='chat-input']")
                        .unwrap()
                        .as_ref()
                        .map(|element| element.as_ref())
                ),
                "new-chat setup must not replace the composer"
            );
            let input_bounds = input.get_bounding_client_rect();
            let send_bounds = send.get_bounding_client_rect();
            assert!(input_bounds.height() >= 44.0);
            assert!(
                input_bounds.top() >= 0.0 && input_bounds.bottom() <= f64::from(height),
                "the whole new-chat input fits the usable viewport"
            );
            assert!(
                send_bounds.top() >= 0.0 && send_bounds.bottom() <= f64::from(height),
                "the whole new-chat Send fits the usable viewport"
            );
            for selector in [
                "new-chat-project",
                "new-chat-backend",
                "new-chat-agent",
                "new-chat-session-settings",
            ] {
                let control = container
                    .query_selector(&format!("[data-mobile-test='{selector}']"))
                    .unwrap()
                    .unwrap();
                control.scroll_into_view();
                render_shell(&frame).await;
                let rect = control.get_bounding_client_rect();
                assert!(
                    rect.left() >= f64::from(safe) && rect.right() <= f64::from(width - safe),
                    "new-chat {selector} stays inside horizontal safe insets"
                );
                assert!(
                    frame_document
                        .element_from_point(
                            (rect.x() + rect.width() / 2.0) as f32,
                            (rect.y() + rect.height() / 2.0) as f32,
                        )
                        .is_some_and(|hit| control.contains(Some(&hit))),
                    "new-chat {selector} is scroll-reachable at {width}x{height}"
                );
            }
            intro.scroll_into_view();
            render_shell(&frame).await;
            let rect = intro.get_bounding_client_rect();
            assert!(
                rect.top() < dock.get_bounding_client_rect().top()
                    && rect.bottom() > scroller.get_bounding_client_rect().top(),
                "introduction remains scroll-reachable"
            );
        }
        resize_frame(&frame, 393, 852);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: agent_ref.local_host_id.clone(),
            agent_id: agent_ref.agent_id.clone(),
        }));
        render_shell(&frame).await;
        assert!(!options.is_connected() && !intro.is_connected());
        state.viewing_chat.set(false);
        state.active_tab.set(MobileTab::Home);
        render_shell(&frame).await;
        wasm_bindgen_test::console_log!(
            "Dashboard stale-focus fixture: loading={} heading_present={}",
            container
                .query_selector("[data-mobile-test='home-loading']")
                .unwrap()
                .is_some(),
            container
                .query_selector(".home-hero-host")
                .unwrap()
                .is_some()
        );
        let stale_contraction = viewport_reading(&frame_window, "height", 492);
        let heading = container
            .query_selector(".home-hero-host")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        assert!(heading.get_bounding_client_rect().height() > 0.0);
        heading.focus().unwrap();
        render_shell(&frame).await;
        assert!(
            !frame_document
                .active_element()
                .is_some_and(|active| active.is_same_node(Some(&heading))),
            "a non-interactive heading must not acquire input ownership"
        );
        assert!(
            (shell.get_bounding_client_rect().height() - 852.0).abs() <= 1.0,
            "non-interactive headings must not reclaim a stale contraction"
        );
        assert!(!shell.has_attribute("data-tws-keyboard"));
        let nav = container
            .query_selector("[data-mobile-test='bottom-nav']")
            .unwrap()
            .unwrap();
        assert!(nav.get_bounding_client_rect().height() >= 44.0);
        drop(stale_contraction);
        let readings = standalone_readings();
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 59px; --tws-safe-bottom: 34px; }",
        ));
        for tab in [
            MobileTab::Home,
            MobileTab::Agents,
            MobileTab::Sessions,
            MobileTab::Settings,
        ] {
            state.active_tab.set(tab);
            render_shell(&frame).await;
            let nav = container
                .query_selector("[data-mobile-test='bottom-nav']")
                .unwrap()
                .unwrap();
            let bounds = nav.get_bounding_client_rect();
            assert!(bounds.height() >= 44.0);
            assert_bottom_gap(&nav, 26.0);
            assert_physical_bottom(&nav, 852.0 - 26.0);
            let pane = container.query_selector(".tws-content").unwrap().unwrap();
            assert!(pane.get_bounding_client_rect().top() >= 59.0);
            assert!(
                frame_document
                    .element_from_point(
                        (bounds.x() + bounds.width() / 2.0) as f32,
                        (bounds.bottom() - 6.0) as f32
                    )
                    .is_some_and(|hit| nav.contains(Some(&hit)))
            );
            safe_area.set_text_content(Some(
                ".mobile-app { --tws-safe-top: 0px; --tws-safe-bottom: 34px; }",
            ));
            render_shell(&frame).await;
            assert_physical_bottom(&nav, 793.0 - 26.0);
            safe_area.set_text_content(Some(
                ".mobile-app { --tws-safe-top: 59px; --tws-safe-bottom: 34px; }",
            ));
        }
        drop(readings);
        safe_area.set_text_content(Some(".mobile-app { --tws-safe-bottom: 0px; }"));
        let theme_control = container
            .query_selector("[data-mobile-test='settings-theme']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlSelectElement>()
            .unwrap();
        for (theme, ink, fill) in [
            ("light", "rgb(33, 41, 46)", "rgb(245, 247, 247)"),
            ("dark", "rgb(232, 232, 232)", "rgb(36, 36, 36)"),
        ] {
            theme_control.set_value(theme);
            theme_control
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            next_tick().await;
            let style = frame_window
                .get_computed_style(&theme_control)
                .unwrap()
                .unwrap();
            assert_eq!(style.get_property_value("color").unwrap(), ink);
            assert_eq!(style.get_property_value("background-color").unwrap(), fill);
        }
        for (width, height) in [(669, 867), (1024, 768), (385, 571), (669, 867)] {
            resize_frame(&frame, width, height);
            render_shell(&frame).await;
            assert!(
                theme_control.is_same_node(
                    container
                        .query_selector("[data-mobile-test='settings-theme']")
                        .unwrap()
                        .as_ref()
                        .map(|element| element.as_ref())
                )
            );
            let sections = container.query_selector_all(".settings-section").unwrap();
            let first: web_sys::Element = sections.item(0).unwrap().unchecked_into();
            let second: web_sys::Element = sections.item(1).unwrap().unchecked_into();
            let first = first.get_bounding_client_rect();
            let second = second.get_bounding_client_rect();
            if width >= 640 {
                assert!(
                    (first.top() - second.top()).abs() <= 1.0 && second.left() > first.right(),
                    "wide settings must use two readable, non-overlapping columns"
                );
            } else {
                assert!(
                    second.top() >= first.bottom(),
                    "Split View must restore the single-column settings list"
                );
            }
            let nav = container
                .query_selector("[data-mobile-test='bottom-nav']")
                .unwrap()
                .unwrap();
            assert!(
                nav.get_bounding_client_rect().width() <= 480.0,
                "wide navigation stays a compact dock"
            );
        }
        resize_frame(&frame, 594, 368);
        safe_area.set_text_content(Some(
            ".mobile-app { --tws-safe-top: 20px; --tws-safe-bottom: 21px; --tws-safe-left: 62px; --tws-safe-right: 47px; }",
        ));
        let sheet_viewport = viewport_reading(&frame_window, "height", 180);
        for session_settings in [false, true] {
            state.project_picker_open.set(!session_settings);
            state.session_settings_open.set(session_settings);
            render_shell(&frame).await;
            let selector = if session_settings {
                ".session-settings-sheet"
            } else {
                ".project-sheet"
            };
            let sheet = container.query_selector(selector).unwrap().unwrap();
            let bounds = sheet.get_bounding_client_rect();
            let shell_bounds = shell.get_bounding_client_rect();
            assert!((shell_bounds.height() - 180.0).abs() <= 1.0);
            assert!(
                bounds.left() >= 62.0
                    && bounds.right() <= 594.0 - 47.0
                    && bounds.top() >= shell_bounds.top() + 20.0
                    && bounds.bottom() <= shell_bounds.bottom() - 21.0,
                "landscape sheets must respect the shell's contracted viewport and safe edges"
            );
        }
        drop(sheet_viewport);
        state.session_settings_open.set(false);
        safe_area.set_text_content(Some(".mobile-app { --tws-safe-bottom: 0px; }"));
        resize_frame(&frame, 852, 130);
        render_shell(&frame).await;
        let nav = container
            .query_selector("[data-mobile-test='bottom-nav']")
            .unwrap()
            .unwrap();
        assert_eq!(
            nav.get_bounding_client_rect().height(),
            0.0,
            "compact shell covers tabs rather than competing with content"
        );
        resize_frame(&frame, 393, 852);
        render_shell(&frame).await;
        assert!(
            nav.get_bounding_client_rect().height() >= 44.0,
            "tabs return after expansion"
        );
        assert_bottom_gap(&nav, 8.0);

        fn assert_manipulation_gesture_policy(
            document: &web_sys::Document,
            required_selectors: &[&str],
        ) {
            let window = document.default_view().unwrap();
            for root in [
                document.document_element().unwrap(),
                document.body().unwrap().into(),
            ] {
                let style = window.get_computed_style(&root).unwrap().unwrap();
                assert_eq!(
                    style.get_property_value("touch-action").unwrap(),
                    "manipulation",
                    "document root surface {} must disable double-tap zoom via touch-action: manipulation",
                    root.tag_name()
                );
            }
            for selector in required_selectors {
                let element = document
                    .query_selector(selector)
                    .unwrap()
                    .unwrap_or_else(|| panic!("expected mounted mobile surface {selector}"));
                let style = window.get_computed_style(&element).unwrap().unwrap();
                assert_eq!(
                    style.get_property_value("touch-action").unwrap(),
                    "manipulation",
                    "mobile surface {selector} must use touch-action: manipulation"
                );
            }
            let app_root = document
                .query_selector(".mobile-app")
                .unwrap()
                .expect("expected mounted .mobile-app root")
                .unchecked_into::<HtmlElement>();
            assert!(
                app_root.onclick().is_some(),
                ".mobile-app root must install a direct onclick listener so WebKit iOS potentialTapAtPosition resolves a click-responding ancestor with touch-action: manipulation inside WKChildScrollView scrollers"
            );
            let all = document
                .query_selector_all(".mobile-app, .mobile-app *")
                .unwrap();
            assert!(all.length() > 0, "expected mounted .mobile-app subtree");
            for index in 0..all.length() {
                let element = all
                    .item(index)
                    .unwrap()
                    .unchecked_into::<web_sys::Element>();
                let style = window.get_computed_style(&element).unwrap().unwrap();
                assert_eq!(
                    style.get_property_value("touch-action").unwrap(),
                    "manipulation",
                    "every rendered mobile element and overflow scroller must keep touch-action: manipulation (tag={}, class={})",
                    element.tag_name(),
                    element.class_name()
                );
            }
        }

        async fn focus_readable_control(
            document: &web_sys::Document,
            selector: &str,
            minimum_font: f64,
        ) -> HtmlElement {
            let control = document
                .query_selector(selector)
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap();
            let window = document.default_view().unwrap();
            let style = window.get_computed_style(&control).unwrap().unwrap();
            let font = style.get_property_value("font-size").unwrap();
            assert!(
                font.trim_end_matches("px").parse::<f64>().unwrap() >= minimum_font,
                "native editing text must not trigger iOS focus magnification: {selector}, {font}"
            );
            assert_eq!(
                style.get_property_value("touch-action").unwrap(),
                "manipulation",
                "editable control must also suppress double-tap page zoom: {selector}"
            );
            control.focus().unwrap();
            next_tick().await;
            window
                .dispatch_event(&web_sys::Event::new("pageshow").unwrap())
                .unwrap();
            next_tick().await;
            assert!(
                document
                    .active_element()
                    .unwrap()
                    .is_same_node(Some(&control)),
                "page restoration must retain the same focused control"
            );
            assert!(control.get_bounding_client_rect().height() > 0.0);
            control
        }

        state.active_tab.set(MobileTab::Sessions);
        next_tick().await;
        assert_manipulation_gesture_policy(
            &frame_document,
            &[
                ".mobile-app",
                ".tws-content",
                ".tws-bottom",
                "[data-mobile-test='bottom-nav']",
                "[data-mobile-test='nav-tab-home']",
                "[data-mobile-test='nav-tab-agents']",
                "[data-mobile-test='nav-tab-sessions']",
                "[data-mobile-test='nav-tab-settings']",
                "[data-mobile-test='sessions-view']",
            ],
        );

        state.viewing_chat.set(true);
        next_tick().await;
        assert_manipulation_gesture_policy(
            &frame_document,
            &[
                ".mobile-app",
                ".chat-header",
                "[data-mobile-test='chat-back']",
                "[data-mobile-test='chat-more']",
                "[data-mobile-test='chat-messages']",
                "[data-mobile-test='chat-transcript']",
                ".chat-message",
                "[data-mobile-test='chat-bottom-dock']",
                "[data-mobile-test='chat-input-container']",
                "[data-mobile-test='chat-input']",
                "[data-mobile-test='chat-send']",
            ],
        );
        let live_scroller = frame_document
            .query_selector("[data-mobile-test='chat-messages']")
            .unwrap()
            .unwrap();
        let scroller_style = frame
            .content_window()
            .unwrap()
            .get_computed_style(&live_scroller)
            .unwrap()
            .unwrap();
        assert_eq!(
            scroller_style.get_property_value("overflow-y").unwrap(),
            "auto",
            "chat scroller must preserve ordinary vertical scrolling"
        );
        let live_transcript = frame_document
            .query_selector("[data-mobile-test='chat-transcript']")
            .unwrap()
            .unwrap();
        let transcript_style = frame
            .content_window()
            .unwrap()
            .get_computed_style(&live_transcript)
            .unwrap()
            .unwrap();
        assert_ne!(
            transcript_style.get_property_value("user-select").unwrap(),
            "none",
            "chat transcript must preserve text selection"
        );
        focus_readable_control(&frame_document, "[data-mobile-test='chat-input']", 16.0).await;
        for selector in [
            "[data-mobile-test='chat-more']",
            "[data-mobile-test='chat-menu-rename']",
        ] {
            container
                .query_selector(selector)
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
        }
        focus_readable_control(
            &frame_document,
            "[data-mobile-test='chat-rename-input']",
            16.0,
        )
        .await;
        container
            .query_selector("[data-mobile-test='chat-rename-cancel']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        state.viewing_chat.set(false);
        state.active_tab.set(MobileTab::Sessions);
        next_tick().await;
        let search = focus_readable_control(
            &frame_document,
            "[data-mobile-test='sessions-search']",
            16.0,
        )
        .await;
        let search = search.dyn_into::<web_sys::HtmlInputElement>().unwrap();
        search.set_value("No matching session");
        search
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        focus_readable_control(
            &frame_document,
            "[data-mobile-test='sessions-search']",
            16.0,
        )
        .await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty-search']")
                .unwrap()
                .is_some()
        );
        assert!(search.value() == "No matching session");
        state.active_tab.set(MobileTab::Settings);
        next_tick().await;
        for selector in [
            "[data-mobile-test='settings-theme']",
            "[data-mobile-test='settings-tool-output']",
        ] {
            focus_readable_control(&frame_document, selector, 16.0).await;
        }
        state
            .app_mode
            .set(AppMode::Pairing(PairingScreen::ManualPaste));
        next_tick().await;
        focus_readable_control(&frame_document, ".pairing-paste-input", 16.0).await;
        frame_document
            .document_element()
            .unwrap()
            .unchecked_ref::<HtmlElement>()
            .style()
            .set_property("font-size", "20px")
            .unwrap();
        focus_readable_control(&frame_document, ".pairing-paste-input", 20.0).await;
        let app_root = container
            .query_selector(".mobile-app")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        app_root.style().set_property("font-size", "24px").unwrap();
        focus_readable_control(&frame_document, ".pairing-paste-input", 24.0).await;
        drop(mount);
        assert!(
            app_root.onclick().is_none(),
            "unmount clears .mobile-app direct onclick listener"
        );
        assert!(
            !frame_document
                .document_element()
                .unwrap()
                .has_attribute("data-tws-document"),
            "unmount releases document ownership"
        );
        frame.remove();
        let platform_override = BrowserOverride(js_sys::Function::new_no_args(r#"
            const p=Object.getOwnPropertyDescriptor(navigator,'platform');
            const s=Object.getOwnPropertyDescriptor(navigator,'standalone');
            Object.defineProperty(navigator,'platform',{configurable:true,value:'iPhone'});
            Object.defineProperty(navigator,'standalone',{configurable:true,value:true});
            return () => {
                if(p)Object.defineProperty(navigator,'platform',p);else delete navigator.platform;
                if(s)Object.defineProperty(navigator,'standalone',s);else delete navigator.standalone;
            };
        "#).call0(&wasm_bindgen::JsValue::NULL).unwrap());
        let window = web_sys::window().unwrap();
        let history = window.history().unwrap();
        let original_url = window.location().href().unwrap();
        let legacy_url = web_sys::Url::new(&original_url).unwrap();
        legacy_url.search_params().set("tyde-send-diagnostics", "1");
        history
            .replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&legacy_url.href()))
            .unwrap();
        let privacy_container = make_container();
        let privacy_state = AppState::new();
        let host = LocalHostId("privacy-host".to_owned());
        privacy_state.active_local_host_id.set(Some(host.clone()));
        privacy_state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Connected);
        });
        let mount_state = privacy_state.clone();
        let privacy_mount = mount_to(privacy_container.clone(), move || {
            provide_context(mount_state);
            view! { <AppSurface /> }
        });
        history
            .replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&original_url))
            .unwrap();
        let assert_no_capture = || {
            assert!(
                privacy_container
                    .query_selector("[data-mobile-test='send-diagnostics-status'], [data-mobile-test='send-diagnostics-panel']")
                    .unwrap()
                    .is_none(),
                "device diagnostics must have no app or Settings surface"
            );
            assert_eq!(
                js_sys::eval("typeof window.__TYDE_SEND_DIAGNOSTICS__")
                    .unwrap()
                    .as_string()
                    .as_deref(),
                Some("undefined"),
                "iOS standalone must not create a recorder, even with the legacy opt-in"
            );
        };
        for mode in [
            AppMode::Onboarding,
            AppMode::Pairing(crate::state::PairingScreen::ManualPaste),
            AppMode::Workspace,
        ] {
            privacy_state.app_mode.set(mode);
            next_tick().await;
            assert_no_capture();
        }
        privacy_state.active_tab.set(MobileTab::Settings);
        next_tick().await;
        assert_no_capture();
        privacy_state.viewing_chat.set(true);
        next_tick().await;
        let field = privacy_container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        field.set_value("Private draft");
        field
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(field.value(), "Private draft");
        assert_no_capture();
        for status in [
            ConnectionStatus::Disconnected,
            ConnectionStatus::Connecting,
            ConnectionStatus::Bootstrapping,
            ConnectionStatus::Error("fixture connection failure".to_owned()),
            ConnectionStatus::Connected,
        ] {
            privacy_state.connection_statuses.update(|statuses| {
                statuses.insert(host.clone(), status);
            });
            next_tick().await;
            assert_eq!(field.value(), "Private draft");
            assert_no_capture();
        }
        drop(privacy_mount);
        privacy_container.remove();
        drop(platform_override);
    }

    /// **The real disconnect lifecycle must leave the user somewhere they can act.**
    ///
    /// `apply_disconnect` used to clear `active_agent` and `viewing_chat`, which
    /// unmounted `ChatView` outright. Every terminal recovery state inside the
    /// chat was therefore unreachable in the one lifecycle that actually happens:
    /// the chat-level test could set a `Disconnected` status directly and see the
    /// recovery, but a genuine `HostDisconnected` event teleported the user away
    /// before anything could render it.
    ///
    /// So this drives the *real* handler into a *real* mounted `ChatView`.
    ///
    /// Server state must still be dropped — nothing stale may be presented as
    /// authoritative — while the navigation pointer survives, so the user stays
    /// in the conversation and is offered the reconnect that fixes it.
    #[wasm_bindgen_test]
    async fn a_real_disconnect_leaves_an_actionable_recovery_in_the_open_chat() {
        let container = make_container();
        let host = LocalHostId("host-disconnect".to_owned());
        let host_for_mount = host.clone();
        let handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle_for_mount = handle.clone();
        let mount = mount_to(container.clone(), move || {
            let state = AppState::new();
            let agent_ref = crate::state::AgentRef {
                local_host_id: host_for_mount.clone(),
                agent_id: protocol::AgentId("agent-1".to_owned()),
            };
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.connection_statuses.update(|m| {
                m.insert(host_for_mount.clone(), ConnectionStatus::Connected);
            });
            state.host_streams.update(|m| {
                m.insert(
                    host_for_mount.clone(),
                    protocol::StreamPath("/host/h1".to_owned()),
                );
            });
            state.agents.set(vec![crate::state::AgentInfo {
                owner: None,
                local_host_id: host_for_mount.clone(),
                agent_id: protocol::AgentId("agent-1".to_owned()),
                name: "Coder".to_owned(),
                origin: protocol::AgentOrigin::User,
                backend_kind: protocol::BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: None,
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: protocol::StreamPath("/agent/a1/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_for_mount.clone(),
                agent_id: protocol::AgentId("agent-1".to_owned()),
            }));
            state.viewing_chat.set(true);
            // The chat is mid-load: the latch is set and no snapshot has landed.
            // This is exactly the state the user reported as an endless spinner.
            state.agent_load_requests.update(|m| {
                m.insert(agent_ref);
            });
            *handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <crate::components::ChatView /> }
        });
        next_tick().await;
        let state = handle.borrow().as_ref().unwrap().clone();
        let legacy_agent_ref = crate::state::AgentRef {
            local_host_id: host.clone(),
            agent_id: protocol::AgentId("agent-1".to_owned()),
        };
        state.agent_compactions.update(|compactions| {
            compactions.insert(
                legacy_agent_ref.clone(),
                protocol::types::AgentCompactNotifyPayload {
                    status: protocol::types::AgentCompactStatus::Completed,
                    switch_to: None,
                    old_agent_id: legacy_agent_ref.agent_id.clone(),
                    old_session_id: Some(protocol::SessionId("old-session".to_owned())),
                    new_agent_id: Some(protocol::AgentId("replacement-agent".to_owned())),
                    new_session_id: Some(protocol::SessionId("new-session".to_owned())),
                    summary_preview: None,
                    message: None,
                },
            );
        });

        // A message the user discarded *before* the drop. Its tombstone is the only
        // thing stopping the tool card that sent it from going back to claiming it
        // is on its way to the agent — so a disconnect must not take it.
        let discarded = crate::state::SubmissionOriginId(999);
        state.hold_submission(crate::state::PendingSubmission {
            human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
            failure_reason: None,
            action: protocol::HumanInputAction::Send,
            local_submission_id: crate::bridge::LocalSubmissionId(99),
            origin: discarded,
            local_host_id: host.clone(),
            connection_instance_id: Some(7),
            spawn_payload: None,
            target: crate::state::SubmissionTarget::NewChat,
            text: "thrown away".to_owned(),
            images: Vec::new(),
            tool_response: None,
            state: crate::state::PendingSubmissionState::NotSent,
        });
        state.withdraw_submission(
            crate::bridge::LocalSubmissionId(99),
            crate::state::SubmissionWithdrawal::Discarded,
        );

        // A message that was in flight when the link died — it must survive, because
        // its record is the only holder of the user's text.
        state.hold_submission(crate::state::PendingSubmission {
            human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
            failure_reason: None,
            action: protocol::HumanInputAction::Send,
            local_submission_id: crate::bridge::LocalSubmissionId(1),
            origin: state.mint_submission_origin(),
            local_host_id: host.clone(),
            connection_instance_id: Some(7),
            spawn_payload: None,
            target: crate::state::SubmissionTarget::NewChat,
            text: "do not lose me".to_owned(),
            images: Vec::new(),
            tool_response: None,
            state: crate::state::PendingSubmissionState::QueuedLocally,
        });

        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading-spinner']")
                .unwrap()
                .is_some(),
            "precondition: the chat is showing a loading spinner"
        );

        // The real thing.
        apply_disconnect(&state, &host, Some("link dropped".to_owned()));
        next_tick().await;
        next_tick().await;

        // The user is still standing in their conversation.
        assert!(
            state.viewing_chat.get_untracked(),
            "a dropped connection must not teleport the user out of the chat they \
             were reading"
        );
        assert!(
            state.active_agent.get_untracked().is_some(),
            "the navigation pointer is not server state and must survive the drop"
        );

        // Stale server state is *not* kept around pretending to be authoritative.
        assert!(
            state.agents.get_untracked().is_empty(),
            "the agent snapshot is server state and must be dropped"
        );
        assert!(
            state.agent_loaded.get_untracked().is_empty(),
            "a bootstrap from a dead stream must not still count as loaded"
        );
        assert!(
            state.agent_load_requests.get_untracked().is_empty(),
            "the load latch must clear so the next connection re-loads the agent"
        );
        assert!(
            state
                .agent_compactions
                .with_untracked(|compactions| !compactions.contains_key(&legacy_agent_ref)),
            "disconnect clears the non-bootstrap legacy redirect from the dead snapshot"
        );

        // And the spinner is gone, replaced by something the user can act on.
        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading-spinner']")
                .unwrap()
                .is_none(),
            "a bootstrap that can never arrive must not still render as loading"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-empty']")
                .unwrap()
                .is_none(),
            "the conversation is not empty — we simply no longer know what is in it. \
             Calling it empty is a lie the user would act on"
        );
        let failed = container
            .query_selector("[data-mobile-test='chat-load-failed']")
            .unwrap()
            .expect("the real disconnect lifecycle must render the terminal recovery");
        assert_eq!(
            failed.get_attribute("role").as_deref(),
            Some("alert"),
            "a screen reader told 'Loading conversation' must be told how it ended"
        );
        let reconnect = container
            .query_selector("[data-mobile-test='chat-load-failed-reconnect']")
            .unwrap()
            .expect("the terminal state must offer the action that fixes it");
        assert!(
            !reconnect.has_attribute("disabled"),
            "the reconnect must be reachable"
        );

        // The in-flight message is still recoverable.
        assert_eq!(
            state.pending_submissions.get_untracked().len(),
            1,
            "a disconnect must never destroy a held submission — that record is the \
             only copy of the user's text"
        );
        // And the truth about the one the user threw away survives too. A disconnect
        // is not teardown: only forgetting the host is, and until then a tool card
        // that discarded its reply must keep saying so rather than reverting to
        // "queued locally".
        assert_eq!(
            state.submission_lifecycle(discarded),
            crate::state::SubmissionLifecycle::Withdrawn(
                crate::state::SubmissionWithdrawal::Discarded
            ),
            "a dropped connection must not resurrect the 'queued locally' lie about a \
             message the user discarded"
        );
        drop(mount);
    }

    #[wasm_bindgen_test]
    fn protocol_errors_surface_when_host_frame_cannot_parse() {
        let state = AppState::new();
        let host = LocalHostId("host-parse-error".to_owned());

        handle_host_line_event(
            &state,
            bridge::HostLineEvent {
                host_id: host.0.clone(),
                line: r#"{"stream":"/host/test","kind":"unknown_frame","seq":0,"payload":{}}"#
                    .to_owned(),
                connection_instance_id: None,
                delivery_id: None,
            },
        );

        assert!(matches!(
            state.connection_statuses.get_untracked().get(&host),
            Some(ConnectionStatus::Error(message)) if message.contains("Failed to parse host frame")
        ));
        let error = state
            .mobile_shell_error
            .get_untracked()
            .expect("shell error");
        assert_eq!(error.code, MobileAccessErrorCode::TransportFailed);
        assert!(error.message.contains("unknown_frame"));
    }

    // ── apply_connection_status tests ──────────────────────────────────

    /// Second `Connected` with no instance id and status already Connected +
    /// host_stream present uses the legacy heuristic: same stream, no re-Hello.
    #[wasm_bindgen_test]
    fn connected_status_replay_does_not_replace_host_stream() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-connected-replay".to_owned());

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            None,
        );
        let first_stream = state
            .host_stream_untracked(&host)
            .expect("connected host should have stream");

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            None,
        );
        let second_stream = state
            .host_stream_untracked(&host)
            .expect("connected host should still have stream");

        assert_eq!(second_stream, first_stream);
    }

    /// `prepare_frontend_reattach` clears host streams so the next Connected
    /// event creates a new one.  This function is no longer called from
    /// `install_event_listeners`; the test documents its inherent behavior.
    #[wasm_bindgen_test]
    fn frontend_reattach_forces_connected_status_to_refresh_host_stream() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-frontend-reattach".to_owned());

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            None,
        );
        let first_stream = state
            .host_stream_untracked(&host)
            .expect("connected host should have stream");

        prepare_frontend_reattach(&state);
        assert!(
            state.host_stream_untracked(&host).is_none(),
            "reattach must drop the old host stream so the next Connected status sends Hello"
        );

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            None,
        );
        let second_stream = state
            .host_stream_untracked(&host)
            .expect("reattached connected host should have a stream");

        assert_ne!(second_stream, first_stream);
    }

    /// An `IncompatibleProtocol` reject makes the status a sticky
    /// `UpdateRequired` that transport reconnect churn cannot overwrite:
    /// neither `Connecting` nor `Connected` may replace it or re-run the
    /// Connected branch (which would allocate a host stream and re-send Hello,
    /// only to be rejected again — the "spinning forever" bug).
    #[wasm_bindgen_test]
    fn update_required_status_is_sticky_over_transport_reconnect() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-update-required".to_owned());
        let update_required = ConnectionStatus::UpdateRequired {
            host_protocol: 31,
            app_protocol: 30,
            release_version: None,
        };

        // Simulate the outcome of dispatching a Reject { IncompatibleProtocol }.
        state.connection_statuses.update(|m| {
            m.insert(host.clone(), update_required.clone());
        });

        // Transport keeps reconnecting underneath the app-level rejection.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(9),
        );
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Disconnected {
                reason: "socket dropped".to_owned(),
            },
            None,
        );

        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&update_required),
            "transport reconnect statuses must not overwrite a sticky UpdateRequired",
        );
        assert!(
            state.host_stream_untracked(&host).is_none(),
            "the Connected branch must not run under UpdateRequired: no stream, no re-Hello",
        );
        assert!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .is_none(),
            "no connection instance should be tracked while an update is required",
        );
        // `host_snapshot_pending` must be false so Home renders the actionable
        // error instead of an indefinite loading skeleton.
        state.active_local_host_id.set(Some(host.clone()));
        assert!(
            !state.host_snapshot_pending(),
            "an update-required host must not read as a pending snapshot (no spinner)",
        );
    }

    /// A transport-level host error must NOT overwrite a sticky
    /// `UpdateRequired`: doing so would let the next transport `Connected`
    /// re-send Hello and reopen the reject loop.
    #[wasm_bindgen_test]
    fn host_error_does_not_overwrite_update_required() {
        let state = AppState::new();
        let host = LocalHostId("host-error-vs-update".to_owned());
        let update_required = ConnectionStatus::UpdateRequired {
            host_protocol: 31,
            app_protocol: 30,
            release_version: None,
        };
        state.connection_statuses.update(|m| {
            m.insert(host.clone(), update_required.clone());
        });

        apply_host_error(&state, host.clone(), "MQTT connection dropped".to_owned());

        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&update_required),
            "a host error must not clobber the sticky UpdateRequired",
        );

        // A plain host on the same path is still recorded as an Error.
        let other = LocalHostId("host-plain-error".to_owned());
        apply_host_error(&state, other.clone(), "socket closed".to_owned());
        assert!(matches!(
            state.connection_statuses.get_untracked().get(&other),
            Some(ConnectionStatus::Error(msg)) if msg == "socket closed"
        ));
    }

    /// The real flow: `Connected` allocates a host stream / instance id / sends
    /// Hello, then the host answers with `Reject(IncompatibleProtocol)`.
    /// Dispatching the reject through the actual frame path must (a) make the
    /// status a sticky `UpdateRequired` carrying the host build, (b) tear down
    /// the runtime connection state (stream + instance id), and (c) survive the
    /// transport reconnect churn without re-allocating a stream — the loop is
    /// broken end-to-end, not just on a synthetic status insert.
    #[wasm_bindgen_test]
    fn connected_then_incompatible_reject_clears_runtime_and_is_sticky() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-connected-reject".to_owned());

        // 1. Transport connects: stream + instance id allocated, Hello sent.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(9),
        );
        let stream = state
            .host_stream_untracked(&host)
            .expect("Connected must allocate a host stream");
        assert_eq!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .copied(),
            Some(9),
        );

        // 2. Host answers Hello with an incompatible-protocol reject, on the
        //    same host stream, at seq 0 — dispatched through the real line path.
        let reject = protocol::RejectPayload {
            code: protocol::RejectCode::IncompatibleProtocol,
            message: "protocol 30 is no longer supported".to_owned(),
            server_protocol_version: protocol::PROTOCOL_VERSION + 1,
            server_tyde_version: protocol::TYDE_VERSION,
            release_version: Some(protocol::TydeReleaseVersion::parse("0.8.19-beta.15").unwrap()),
        };
        let envelope =
            protocol::Envelope::from_payload(stream, protocol::FrameKind::Reject, 0, &reject)
                .expect("build reject envelope");
        handle_host_line_event(
            &state,
            bridge::HostLineEvent {
                host_id: host.0.clone(),
                line: serde_json::to_string(&envelope).expect("serialize reject"),
                connection_instance_id: None,
                delivery_id: None,
            },
        );

        // 3a. Sticky UpdateRequired carrying the reject's protocol + build.
        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::UpdateRequired {
                host_protocol: protocol::PROTOCOL_VERSION + 1,
                app_protocol: protocol::PROTOCOL_VERSION,
                release_version: Some(
                    protocol::TydeReleaseVersion::parse("0.8.19-beta.15").unwrap()
                ),
            }),
        );
        // 3b. Runtime connection state torn down.
        assert!(
            state.host_stream_untracked(&host).is_none(),
            "the reject must clear the stale host stream",
        );
        assert!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .is_none(),
            "the reject must clear the stale connection-instance id",
        );

        // 4. Transport keeps reconnecting: no new stream, no re-Hello, status
        //    unchanged — the spinning-forever loop stays broken.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(10),
        );
        assert!(
            state.host_stream_untracked(&host).is_none(),
            "a post-reject Connected must not re-allocate a stream or re-send Hello",
        );
        assert!(matches!(
            state.connection_statuses.get_untracked().get(&host),
            Some(ConnectionStatus::UpdateRequired { .. })
        ));
    }

    // ── New instance-id lifecycle tests ────────────────────────────────

    /// Same `connection_instance_id` on a second Connected event: no new
    /// host stream, no seq reset — the frontend is already attached to this
    /// exact MQTT connection.
    #[wasm_bindgen_test]
    fn same_instance_id_connected_replay_preserves_stream() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-same-instance".to_owned());

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(7),
        );
        let first_stream = state
            .host_stream_untracked(&host)
            .expect("first Connected should allocate a stream");
        assert_eq!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .copied(),
            Some(7),
            "instance id should be recorded"
        );

        // Replay same instance id (simulates frontend_attached() when the
        // native manager keeps the connection alive).
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(7),
        );
        let second_stream = state
            .host_stream_untracked(&host)
            .expect("stream must survive same-instance replay");

        assert_eq!(
            second_stream, first_stream,
            "same-instance replay must not replace the host stream"
        );
        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::Bootstrapping),
        );
    }

    /// A status replay for an already-known connection must never clear
    /// reactive state. When the native side preserves a connection the
    /// frontend receives a Connected replay with the same instance id; the
    /// stream and data must survive.
    #[wasm_bindgen_test]
    fn frontend_attach_alone_does_not_clear_state() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-attach-no-clear".to_owned());

        // Simulate an established connection with some host-scoped data.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(3),
        );
        let established_stream = state
            .host_stream_untracked(&host)
            .expect("established connection must have a stream");

        // Seed a project so we can assert it survives.
        use crate::state::ProjectInfo;
        state.projects.update(|v| {
            v.push(ProjectInfo {
                local_host_id: host.clone(),
                project: protocol::Project {
                    id: protocol::ProjectId("proj-1".to_owned()),
                    name: "Persist Me".to_owned(),
                    source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                    sort_order: 0,
                },
            });
        });

        // Simulate receiving a Connected status replay with the same
        // instance id after telling native that this frontend already knows
        // about the connection.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(3),
        );

        assert_eq!(
            state.host_stream_untracked(&host).as_ref(),
            Some(&established_stream),
            "frontend attach alone must not replace the host stream"
        );
        let projects = state.projects.get_untracked();
        assert!(
            projects.iter().any(|p| p.local_host_id == host),
            "project data must survive a same-instance Connected replay"
        );
    }

    /// A new `connection_instance_id` on a Connected event allocates a new
    /// host stream (so Hello is sent) but does NOT wipe existing reactive
    /// state — that arrives and replaces atomically via host_bootstrap.
    #[wasm_bindgen_test]
    fn new_instance_id_sends_new_hello_without_pre_clearing_state() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-new-instance".to_owned());

        // Establish with instance 1.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(1),
        );
        let first_stream = state
            .host_stream_untracked(&host)
            .expect("first connection must have a stream");

        // Seed a project to verify it survives the new-instance transition.
        use crate::state::ProjectInfo;
        state.projects.update(|v| {
            v.push(ProjectInfo {
                local_host_id: host.clone(),
                project: protocol::Project {
                    id: protocol::ProjectId("proj-x".to_owned()),
                    name: "Keep Me".to_owned(),
                    source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                    sort_order: 0,
                },
            });
        });

        // MQTT reconnect: new instance id.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(2),
        );
        let second_stream = state
            .host_stream_untracked(&host)
            .expect("new-instance Connected must allocate a fresh stream");

        assert_ne!(
            second_stream, first_stream,
            "new instance id must produce a different host stream (new Hello)"
        );
        assert_eq!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .copied(),
            Some(2),
            "tracked instance id must advance to the new value"
        );
        // Data must NOT have been pre-cleared; bootstrap will replace it.
        let projects = state.projects.get_untracked();
        assert!(
            projects.iter().any(|p| p.local_host_id == host),
            "existing data must survive the new-instance transition; bootstrap clears it"
        );
    }

    #[wasm_bindgen_test]
    fn same_instance_replay_before_new_bootstrap_stays_bootstrapping() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-replay-before-bootstrap".to_owned());
        let old_stream = protocol::StreamPath("/host/old-bootstrap".to_owned());

        state.host_streams.update(|m| {
            m.insert(host.clone(), old_stream.clone());
        });
        state.bootstrapped_host_streams.update(|m| {
            m.insert(host.clone(), old_stream);
        });
        state.host_settings_by_host.update(|m| {
            m.insert(host.clone(), empty_host_settings());
        });
        state.active_connection_instance_ids.update(|m| {
            m.insert(host.clone(), 1);
        });
        state.connection_statuses.update(|m| {
            m.insert(host.clone(), ConnectionStatus::Connected);
        });

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(2),
        );
        let new_stream = state
            .host_stream_untracked(&host)
            .expect("new instance must allocate a stream");
        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::Bootstrapping),
            "new instance must wait for its own HostBootstrap"
        );
        assert!(
            !state.host_bootstrap_applied_for_current_stream_untracked(&host),
            "old HostBootstrap state must not match the new stream"
        );

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(2),
        );

        assert_eq!(
            state.host_stream_untracked(&host),
            Some(new_stream),
            "duplicate same-instance Connected must preserve the active stream"
        );
        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::Bootstrapping),
            "duplicate same-instance Connected must not use stale HostSettings as proof of bootstrap"
        );
    }

    /// `Connecting` after a previous Connected keeps all reactive state
    /// visible so the UI shows stale projections during reconnect.
    #[wasm_bindgen_test]
    fn connecting_after_connected_preserves_stale_state() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-connecting-stale".to_owned());

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(5),
        );
        let stream = state
            .host_stream_untracked(&host)
            .expect("connected host must have a stream");

        // Seed a project.
        use crate::state::ProjectInfo;
        state.projects.update(|v| {
            v.push(ProjectInfo {
                local_host_id: host.clone(),
                project: protocol::Project {
                    id: protocol::ProjectId("proj-stale".to_owned()),
                    name: "Stale But Visible".to_owned(),
                    source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                    sort_order: 0,
                },
            });
        });

        // Simulate the MQTT drop: manager emits Connecting while retrying.
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connecting,
            None,
        );

        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::Connecting),
            "status must reflect the reconnecting state"
        );
        assert_eq!(
            state.host_stream_untracked(&host).as_ref(),
            Some(&stream),
            "host stream must survive a Connecting transition"
        );
        let projects = state.projects.get_untracked();
        assert!(
            projects.iter().any(|p| p.local_host_id == host),
            "project data must remain visible while reconnecting"
        );
        assert_eq!(
            state
                .active_connection_instance_ids
                .get_untracked()
                .get(&host)
                .copied(),
            Some(5),
            "tracked instance id must survive a Connecting transition"
        );
    }

    /// Terminal `Disconnected` and `Failed` statuses clear all per-host
    /// reactive state exactly as they did before.
    #[wasm_bindgen_test]
    fn terminal_disconnected_and_failed_clear_state() {
        let _send_guard = bridge::test_clean_sends();
        // ── Disconnected ─────────────────────────────────────────────
        {
            let state = AppState::new();
            let host = LocalHostId("host-term-disconnected".to_owned());

            apply_connection_status(
                &state,
                host.clone(),
                PairedHostConnectionStatus::Connected,
                Some(9),
            );
            use crate::state::ProjectInfo;
            state.projects.update(|v| {
                v.push(ProjectInfo {
                    local_host_id: host.clone(),
                    project: protocol::Project {
                        id: protocol::ProjectId("p".to_owned()),
                        name: "Gone".to_owned(),
                        source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                        sort_order: 0,
                    },
                });
            });

            apply_connection_status(
                &state,
                host.clone(),
                PairedHostConnectionStatus::Disconnected {
                    reason: "user disconnect".to_owned(),
                },
                None,
            );

            assert!(
                state.host_stream_untracked(&host).is_none(),
                "Disconnected must clear the host stream"
            );
            assert!(
                state.projects.get_untracked().is_empty(),
                "Disconnected must clear projects"
            );
            assert!(
                state
                    .active_connection_instance_ids
                    .get_untracked()
                    .get(&host)
                    .is_none(),
                "Disconnected must clear the tracked instance id"
            );
        }

        // ── Failed ───────────────────────────────────────────────────
        {
            let state = AppState::new();
            let host = LocalHostId("host-term-failed".to_owned());

            apply_connection_status(
                &state,
                host.clone(),
                PairedHostConnectionStatus::Connected,
                Some(11),
            );
            use crate::state::ProjectInfo;
            state.projects.update(|v| {
                v.push(ProjectInfo {
                    local_host_id: host.clone(),
                    project: protocol::Project {
                        id: protocol::ProjectId("q".to_owned()),
                        name: "Also Gone".to_owned(),
                        source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                        sort_order: 0,
                    },
                });
            });

            apply_connection_status(
                &state,
                host.clone(),
                PairedHostConnectionStatus::Failed {
                    code: protocol::MobileAccessErrorCode::TransportFailed,
                    message: "fatal error".to_owned(),
                },
                None,
            );

            assert!(
                state.host_stream_untracked(&host).is_none(),
                "Failed must clear the host stream"
            );
            assert!(
                state.projects.get_untracked().is_empty(),
                "Failed must clear projects"
            );
            assert!(
                state
                    .active_connection_instance_ids
                    .get_untracked()
                    .get(&host)
                    .is_none(),
                "Failed must clear the tracked instance id"
            );
        }
    }

    #[wasm_bindgen_test]
    fn host_line_delivery_ids_are_deduplicated() {
        let host = LocalHostId("host-line-dedupe".to_owned());

        assert!(mark_host_line_seen(&host, 42));
        assert!(!mark_host_line_seen(&host, 42));
        assert!(mark_host_line_seen(&host, 43));
    }

    #[wasm_bindgen_test]
    fn stale_host_lines_from_previous_connection_are_ignored() {
        let _send_guard = bridge::test_clean_sends();
        let state = AppState::new();
        let host = LocalHostId("host-stale-line".to_owned());

        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(1),
        );
        apply_connection_status(
            &state,
            host.clone(),
            PairedHostConnectionStatus::Connected,
            Some(2),
        );

        handle_host_line_event(
            &state,
            bridge::HostLineEvent {
                host_id: host.0.clone(),
                line: r#"{"not":"an envelope from the active connection"}"#.to_owned(),
                connection_instance_id: Some(1),
                delivery_id: Some(12),
            },
        );

        assert_eq!(
            state.connection_statuses.get_untracked().get(&host),
            Some(&ConnectionStatus::Bootstrapping),
            "stale line must not poison the active connection"
        );
        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "stale line must be dropped before parse/protocol validation"
        );
    }

    /// A boot `AuthFailed` callback must not discard a still-valid pending
    /// managed QR: it rides into the `ServiceAuth` screen so `ServiceAuthCard`
    /// renders the sign-in buttons and one tap retries — no re-scan.
    #[wasm_bindgen_test]
    fn boot_auth_failed_with_pending_managed_qr_keeps_service_auth_screen() {
        let screen = boot_pairing_screen(
            "tyde-pair://v2?offer".to_owned(),
            PairingOffer::ManagedService {
                host_label: "Mike's MacBook Pro".to_owned(),
            },
            Some(MobileServiceAuthState::AuthFailed {
                message: "Tyggs sign-in failed: oauth_no_linked_account".to_owned(),
            }),
        );
        match screen {
            PairingScreen::ServiceAuth {
                qr_uri,
                host_label,
                auth: MobileServiceAuthState::AuthFailed { message },
            } => {
                assert_eq!(
                    qr_uri, "tyde-pair://v2?offer",
                    "the pending QR must be kept"
                );
                assert_eq!(host_label, "Mike's MacBook Pro");
                assert!(message.contains("oauth_no_linked_account"), "{message}");
            }
            other => panic!("expected ServiceAuth carrying AuthFailed, got {other:?}"),
        }

        // Without a callback the managed arm starts from Idle, as before.
        let screen = boot_pairing_screen(
            "tyde-pair://v2?offer".to_owned(),
            PairingOffer::ManagedService {
                host_label: "Mike's MacBook Pro".to_owned(),
            },
            None,
        );
        assert!(matches!(
            screen,
            PairingScreen::ServiceAuth {
                auth: MobileServiceAuthState::Idle,
                ..
            }
        ));
    }

    #[wasm_bindgen_test]
    fn boot_handoff_without_pending_qr_keeps_success_out_of_sign_in_flow() {
        let state = AppState::new();
        apply_boot_auth_without_pending(
            &state,
            MobileServiceAuthState::Authenticated { expires_at_ms: 42 },
        );

        assert_eq!(
            state.app_mode.get_untracked(),
            AppMode::Onboarding,
            "successful boot auth must return to onboarding rather than another sign-in screen"
        );

        apply_boot_auth_without_pending(
            &state,
            MobileServiceAuthState::AuthFailed {
                message: "Tyggs sign-in failed: oauth_no_linked_account".to_owned(),
            },
        );
        assert!(matches!(
            state.app_mode.get_untracked(),
            AppMode::Pairing(PairingScreen::Failed { message })
                if message.contains("oauth_no_linked_account")
        ));

        apply_boot_auth_without_pending(
            &state,
            MobileServiceAuthState::PassRequired {
                message: "A Tyggs Pass is required.".to_owned(),
                paywall_url: "https://tyggs.com/pass/checkout".to_owned(),
            },
        );
        assert!(matches!(
            state.app_mode.get_untracked(),
            AppMode::Pairing(PairingScreen::ServiceAuthStatus {
                auth: MobileServiceAuthState::PassRequired { paywall_url, .. },
            }) if paywall_url == "https://tyggs.com/pass/checkout"
        ));

        apply_boot_auth_without_pending(
            &state,
            MobileServiceAuthState::ServiceUnavailable {
                message: "Try again shortly.".to_owned(),
                retryable: true,
            },
        );
        assert!(matches!(
            state.app_mode.get_untracked(),
            AppMode::Pairing(PairingScreen::ServiceAuthStatus {
                auth: MobileServiceAuthState::ServiceUnavailable {
                    retryable: true,
                    ..
                },
            })
        ));
    }

    /// Empty `paired_hosts` → onboarding screen. Adding a host while
    /// `app_mode` is `Onboarding` flips the mode to `Workspace`, which renders
    /// the picker for the new host.
    #[wasm_bindgen_test]
    async fn routes_between_onboarding_and_picker_based_on_paired_hosts() {
        let container = make_container();
        let state_handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let state_handle_for_mount = state_handle.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            *state_handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state.clone());
            install_app_mode_effect(state.clone());
            view! {
                {move || {
                    let mode = state.app_mode.get();
                    match mode {
                        AppMode::Onboarding => view! { <crate::components::OnboardingView /> }
                            .into_any(),
                        AppMode::Pairing(screen) => view! {
                            <crate::components::PairingFlow screen=screen />
                        }
                        .into_any(),
                        AppMode::Workspace => view! { <WorkspaceShell /> }.into_any(),
                        AppMode::HostPicker => view! { <components::PairedHostsPicker /> }.into_any(),
                    }
                }}
            }
        });
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("Welcome to Tyde"),
            "expected onboarding view, got: {text}"
        );

        let state = state_handle.borrow().as_ref().unwrap().clone();
        state
            .paired_hosts
            .set(vec![fixture_host("h1", "Living Room")]);
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            !text.contains("Welcome to Tyde"),
            "onboarding should be gone after pairing, got: {text}"
        );
        assert!(
            text.contains("Pick a Host") || text.contains("Living Room"),
            "expected picker view, got: {text}"
        );
    }
}
