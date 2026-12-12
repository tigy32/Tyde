use leptos::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::actions::begin_new_chat;
use crate::components::center_zone::{MIN_SPLIT_WIDTH, announce, reveal_tab, workspace_width};
use crate::send;
use crate::state::{
    AppState, CENTER_TABS_DISABLED_REASON, MoveTabEligibility, MoveTabResult, OpenTarget, PaneId,
    SidebarTab, TabContent, TabId, root_display_name,
};

use protocol::{
    ProjectFileView, ProjectFileViewState, ProjectFileWindow, ProjectId, ProjectPath, WorkflowId,
    WorkflowInputSpec, WorkflowSourceScope,
};

/// Every command the app can execute. Typed rather than string-keyed so
/// execution is an exhaustive match with no unknown-command fallback: adding a
/// command that nothing can run, or running one that does not exist, is a
/// compile error (dev-docs/32 §12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandId {
    NewChat,
    ToggleLeftPanel,
    ToggleRightPanel,
    ToggleBottomPanel,
    OpenWorkflows,
    OpenAgentMonitor,
    GoToHome,
    GettingStarted,
    GoToChat,
    ToggleSettings,
    SendFeedback,
    CompactContext,
    FocusPrimaryPane,
    FocusSecondaryPane,
    CloseEditorPane,
    CloseOtherPane,
}

/// Everything the binding table can name. Commands live in one typed space so
/// the global-handler generator can prove it installs only `Global` chords.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionId {
    Command(CommandId),
}

/// A key chord, described once and used for three things: matching a real
/// keyboard event, rendering a platform-correct hint, and proving at test time
/// that no two `Global` bindings collide and that no `Global` binding claims a
/// composer chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    /// True when the chord requires the platform command modifier (⌘ on macOS,
    /// Ctrl elsewhere). One field, because these are the same chord.
    pub cmd_or_ctrl: bool,
    pub shift: bool,
    /// `KeyboardEvent.key`, plus any alternate spelling the same physical key
    /// produces under Shift (US layout turns `\` into `|`).
    pub key: &'static str,
    pub shifted_key: Option<&'static str>,
}

impl Chord {
    const fn cmd(key: &'static str) -> Self {
        Self {
            cmd_or_ctrl: true,
            shift: false,
            key,
            shifted_key: None,
        }
    }

    pub fn matches(&self, event: &web_sys::KeyboardEvent) -> bool {
        let cmd_or_ctrl = event.ctrl_key() || event.meta_key();
        if cmd_or_ctrl != self.cmd_or_ctrl || event.shift_key() != self.shift {
            return false;
        }
        let pressed = event.key();
        pressed.eq_ignore_ascii_case(self.key)
            || self
                .shifted_key
                .is_some_and(|alternate| pressed.eq_ignore_ascii_case(alternate))
    }

    /// The hint shown in menus and palette rows, derived from the same chord
    /// that does the matching — so displayed and actual shortcuts cannot drift.
    ///
    /// Reads the running platform, so it only means anything in a browser. The
    /// formatting itself lives in [`Chord::hint_for`], which is pure.
    pub fn hint(&self) -> String {
        self.hint_for(ModifierStyle::current())
    }

    /// Render the hint for an explicit platform style.
    ///
    /// Pure: no browser, no globals, no detection — the platform is an input.
    /// That is what lets the display rules (uppercase keycaps, symbol vs word
    /// modifiers) be tested natively, on both platforms, instead of only in the
    /// one the test happens to run on.
    pub fn hint_for(&self, style: ModifierStyle) -> String {
        let mut hint = String::new();
        if self.cmd_or_ctrl {
            hint.push_str(style.command());
        }
        if self.shift {
            hint.push_str(style.shift());
        }
        // A single letter is shown as the user sees it on the keycap: ⌘N, not
        // ⌘n. Multi-character keys ("Enter") and symbols ("\\") are unchanged.
        let mut chars = self.key.chars();
        match (chars.next(), chars.next()) {
            (Some(single), None) if single.is_alphabetic() => {
                hint.extend(single.to_uppercase());
            }
            _ => hint.push_str(self.key),
        }
        hint
    }
}

/// How a platform prints modifier keys on its keycaps.
///
/// A value, not a lookup: every rendering path takes one, so the browser is
/// consulted exactly once (in [`ModifierStyle::current`]) rather than from
/// inside a formatter that would then be unusable anywhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifierStyle {
    /// Apple keyboards: ⌘ and ⇧ glyphs, no separator.
    Symbols,
    /// Everywhere else: `Ctrl+`, `Shift+`.
    Words,
}

impl ModifierStyle {
    /// The style of the platform actually running the app.
    ///
    /// **Browser-only.** It reads the user agent, which exists in no other
    /// context; calling it from a native build is a programming error and will
    /// panic on the `js_sys` import rather than quietly guessing a platform.
    /// Native tests must use [`Chord::hint_for`] with an explicit style.
    pub fn current() -> Self {
        let apple = web_sys::window()
            .map(|window| window.navigator())
            .and_then(|navigator| navigator.user_agent().ok())
            .is_some_and(|agent| agent.contains("Mac") || agent.contains("iPhone"));
        if apple { Self::Symbols } else { Self::Words }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Symbols => "⌘",
            Self::Words => "Ctrl+",
        }
    }

    fn shift(self) -> &'static str {
        match self {
            Self::Symbols => "⇧",
            Self::Words => "Shift+",
        }
    }
}

/// Where a chord is listened for. Only `Global` bindings exist: they are
/// installed on the window by `app.rs`, generated from this table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// Installed on the window by `app.rs`, generated from this table.
    Global(Chord),
}

impl Binding {
    /// The chord — for rendering a hint or installing a listener.
    pub fn chord(self) -> Chord {
        match self {
            Self::Global(chord) => chord,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommandDescriptor {
    pub id: CommandId,
    pub name: &'static str,
    pub binding: Option<Binding>,
}

impl CommandDescriptor {
    /// The shortcut a row or menu displays. Browser-only, like [`Chord::hint`]:
    /// it renders for the running platform. Anything that needs a hint without a
    /// browser — a native test — goes through [`Chord::hint_for`] with an
    /// explicit [`ModifierStyle`], which is the pure formatter this delegates to.
    pub fn shortcut_hint(&self) -> Option<String> {
        self.binding.map(|binding| binding.chord().hint())
    }
}

/// The single source for command execution, shortcut display, and — through
/// `global_bindings()` — the window keydown handler itself.
pub const COMMANDS: &[CommandDescriptor] = &[
    CommandDescriptor {
        id: CommandId::GettingStarted,
        name: "Getting started",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::NewChat,
        name: "New Chat",
        binding: Some(Binding::Global(Chord::cmd("n"))),
    },
    CommandDescriptor {
        id: CommandId::ToggleLeftPanel,
        name: "Toggle Left Panel",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::ToggleRightPanel,
        name: "Toggle Right Panel",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::OpenWorkflows,
        name: "Open Workflows",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::OpenAgentMonitor,
        name: "Open Agent Monitor",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::ToggleBottomPanel,
        name: "Toggle Bottom Panel",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::GoToHome,
        name: "Go to Home",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::GoToChat,
        name: "Go to Chat",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::FocusPrimaryPane,
        name: "Focus Primary Pane",
        binding: Some(Binding::Global(Chord::cmd("1"))),
    },
    CommandDescriptor {
        id: CommandId::FocusSecondaryPane,
        name: "Focus Secondary Pane",
        binding: Some(Binding::Global(Chord::cmd("2"))),
    },
    CommandDescriptor {
        id: CommandId::CloseEditorPane,
        name: "Close Editor Pane",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::CloseOtherPane,
        name: "Return to Single Pane",
        binding: None,
    },
    // `Ctrl+,` has always toggled the settings panel (the pre-split
    // `app.rs` keydown arm did `settings_open.update(|v| *v = !*v)`), while the
    // palette row opened it. One typed command cannot honestly do both, so it
    // keeps the shortcut's long-standing behavior and the palette row is named
    // for what it does.
    CommandDescriptor {
        id: CommandId::ToggleSettings,
        name: "Toggle Settings",
        binding: Some(Binding::Global(Chord::cmd(","))),
    },
    CommandDescriptor {
        id: CommandId::SendFeedback,
        name: "Send Feedback",
        binding: None,
    },
    CommandDescriptor {
        id: CommandId::CompactContext,
        name: "Compact Context",
        binding: None,
    },
];

pub fn command_descriptor(id: CommandId) -> &'static CommandDescriptor {
    COMMANDS
        .iter()
        .find(|descriptor| descriptor.id == id)
        .expect("every CommandId has a descriptor")
}

/// The binding for a command. One lookup, so a caller that only wants to
/// *render a hint* never has to reach into the descriptor itself.
pub fn binding_for(action: ActionId) -> Option<Binding> {
    match action {
        ActionId::Command(id) => command_descriptor(id).binding,
    }
}

/// The chords the window keydown handler is allowed to install. `app.rs`
/// generates its handler from exactly this list, so a contextual chord cannot
/// leak into the global scope by hand-editing a `match` arm.
pub fn global_bindings() -> impl Iterator<Item = (CommandId, Chord)> {
    COMMANDS.iter().filter_map(|descriptor| {
        descriptor
            .binding
            .map(|Binding::Global(chord)| (descriptor.id, chord))
    })
}

/// Resolve a keyboard event against the generated global table.
pub fn global_command_for(event: &web_sys::KeyboardEvent) -> Option<CommandId> {
    global_bindings().find_map(|(id, chord)| chord.matches(event).then_some(id))
}

/// Whether a command can run right now, and — when it cannot — the specific
/// reason a user is shown instead of a silently missing control
/// (dev-docs/32 §9, §12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandAvailability {
    Enabled,
    Disabled(&'static str),
}

impl CommandAvailability {
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled)
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Enabled => None,
            Self::Disabled(reason) => Some(reason),
        }
    }
}

/// Width of the center workspace, when it has been measured. `None` means no
/// measurement exists yet (a headless mount, or before the first observer
/// callback); width-dependent commands stay available rather than being
/// disabled by a measurement that never arrived.
fn width_allows_split(workspace_width: Option<f64>) -> bool {
    workspace_width.is_none_or(|width| width >= MIN_SPLIT_WIDTH)
}

pub fn command_availability(
    state: &AppState,
    id: CommandId,
    _workspace_width: Option<f64>,
) -> CommandAvailability {
    let is_split = state.center_zone.with(|center_zone| center_zone.is_split());
    match id {
        CommandId::FocusPrimaryPane => CommandAvailability::Enabled,
        CommandId::FocusSecondaryPane | CommandId::CloseEditorPane | CommandId::CloseOtherPane => {
            if is_split {
                CommandAvailability::Enabled
            } else {
                CommandAvailability::Disabled("There is only one pane.")
            }
        }
        CommandId::NewChat
        | CommandId::ToggleLeftPanel
        | CommandId::ToggleRightPanel
        | CommandId::ToggleBottomPanel
        | CommandId::OpenWorkflows
        | CommandId::OpenAgentMonitor
        | CommandId::GettingStarted
        | CommandId::GoToHome
        | CommandId::GoToChat
        | CommandId::ToggleSettings
        | CommandId::SendFeedback => CommandAvailability::Enabled,
        // Shares the one capability + gate selector with the agent card
        // and the team controls, so the palette can never offer a
        // compaction the other surfaces refuse (or vice versa).
        CommandId::CompactContext => match state.active_agent.get() {
            None => CommandAvailability::Disabled("No active chat."),
            Some(agent) => match crate::actions::compaction_control_state(state, &agent) {
                crate::actions::CompactionControlState::Enabled => CommandAvailability::Enabled,
                crate::actions::CompactionControlState::Disabled(reason) => {
                    CommandAvailability::Disabled(reason)
                }
            },
        },
    }
}

/// Shared with the state layer rather than re-typed here, so a control's
/// disabled reason and a refused action's reason cannot drift apart.
const TABS_DISABLED_REASON: &str = CENTER_TABS_DISABLED_REASON;
const NO_OTHER_PANE_REASON: &str =
    "Split the workspace first — there is no other pane to move this to.";
const NO_TAB_REASON: &str = "Open a tab to move.";

/// The pane a tab would move into: the other side of the pane that holds it.
fn move_target(state: &AppState, tab: TabId) -> Option<PaneId> {
    state
        .center_zone
        .with(|center_zone| center_zone.locate_tab(tab).map(PaneId::other))
}

/// Why a specific tab can or cannot move to the other pane.
///
/// The eligibility question is answered by the state layer's typed
/// `MoveTabEligibility` *before* acting, and its `disabled_reason()` is the text
/// the user sees — so the reason shown on a disabled control and the reason a
/// refused move reports are literally the same value. Only the two conditions
/// the layout cannot express (tabs disabled, no second pane) are decided here.
pub fn move_tab_availability(state: &AppState, tab: Option<TabId>) -> CommandAvailability {
    if !state.tabs_enabled.get() {
        return CommandAvailability::Disabled(TABS_DISABLED_REASON);
    }
    if !state.center_zone.with(|center_zone| center_zone.is_split()) {
        return CommandAvailability::Disabled(NO_OTHER_PANE_REASON);
    }
    let Some(tab) = tab.or_else(|| {
        state
            .center_zone
            .with(|center_zone| center_zone.active_tab_id())
    }) else {
        return CommandAvailability::Disabled(NO_TAB_REASON);
    };
    let Some(target) = move_target(state, tab) else {
        return CommandAvailability::Disabled(NO_TAB_REASON);
    };
    match state.move_tab_eligibility(target, tab).disabled_reason() {
        Some(reason) => CommandAvailability::Disabled(reason),
        None => CommandAvailability::Enabled,
    }
}

/// Move a tab, and let the typed result decide what the user is told: a
/// successful move is announced, and a refusal announces the state layer's own
/// reason instead of failing silently. Every move path — command, menu, drag —
/// funnels through here, so they cannot report different things.
pub fn move_tab(state: &AppState, target: PaneId, tab: TabId) -> MoveTabResult {
    let label = state.center_zone.with_untracked(|center_zone| {
        center_zone
            .tab(tab)
            .map(|tab| tab.label.clone())
            .unwrap_or_default()
    });
    let result = state.move_tab_to(target, tab);
    match result.disabled_reason() {
        Some(reason) => announce(reason),
        None => announce(format!(
            "Moved {label} to the {} pane.",
            match target {
                PaneId::Primary => "primary",
                PaneId::Secondary => "secondary",
            }
        )),
    }
    result
}

/// The occurrence of `tab`'s resource that already sits in the other pane, as
/// reported by the typed eligibility check. A refused move or drag highlights
/// it, so "already open over there" is something the user can see and not only
/// read.
pub fn conflicting_occurrence(state: &AppState, tab: TabId) -> Option<(PaneId, TabId)> {
    let target = move_target(state, tab)?;
    match state.move_tab_eligibility(target, tab) {
        MoveTabEligibility::ResourceAlreadyInTarget { existing } => Some((target, existing)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum PaletteResult {
    File {
        name: String,
        path: ProjectPath,
        display_path: String,
        root_label: String,
    },
    Command {
        entry_index: usize,
    },
    WorkflowRun {
        host_id: String,
        workflow_id: WorkflowId,
        project_id: Option<ProjectId>,
        name: String,
        inputs: Vec<WorkflowInputSpec>,
    },
}

fn fuzzy_score(query: &str, target: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(0);
    }
    let query_lower = query.to_lowercase();
    let target_lower = target.to_lowercase();

    if target_lower.starts_with(&query_lower) {
        return Some(100);
    }

    let words: Vec<&str> = target_lower.split(['/', '.', '_', '-', ' ']).collect();
    for word in &words {
        if word.starts_with(&query_lower) {
            return Some(75);
        }
    }

    if target_lower.contains(&query_lower) {
        return Some(50);
    }

    None
}

/// Run a command. Refuses to act when the command is unavailable, so a stale
/// menu row, a shortcut pressed in the wrong context, and a palette selection
/// all fail the same way — visibly disabled, never a surprise mutation.
pub fn execute_command(state: &AppState, id: CommandId, workspace_width: Option<f64>) {
    let availability = untrack(|| command_availability(state, id, workspace_width));
    if let CommandAvailability::Disabled(reason) = availability {
        // Refusing silently is what makes a disabled control feel broken. Every
        // refusal — shortcut, menu item, palette row — says the same specific
        // thing through the one polite live region.
        log::debug!("command {id:?} is unavailable: {reason}");
        announce(reason);
        return;
    }
    match id {
        CommandId::NewChat => {
            begin_new_chat(state, None);
        }
        CommandId::ToggleLeftPanel => state.toggle_dock(crate::state::SidebarSide::Left),
        CommandId::ToggleRightPanel => state.toggle_dock(crate::state::SidebarSide::Right),
        CommandId::ToggleBottomPanel => state.toggle_dock(crate::state::SidebarSide::Bottom),
        CommandId::OpenWorkflows => {
            state.settings_open.set(false);
            state.activate_sidebar_tab(SidebarTab::Workflows);
        }
        CommandId::OpenAgentMonitor => {
            state.open_tab(TabContent::AgentMonitor, "Agent Monitor".to_owned(), true);
        }
        CommandId::GettingStarted => {
            state.settings_open.set(false);
            state.help_tour_step.set(None);
            state.getting_started_open.set(true);
        }
        CommandId::GoToHome => {
            state.open_tab(TabContent::Home, "Home".to_string(), false);
        }
        // "Go to Chat" means: take me to the chat I would be typing into.
        // In priority order — the chat that owns the composer (which may be in
        // either pane), then a chat hidden behind another tab in the focused
        // pane, then a chat in the other pane. Only when the workspace holds no
        // chat at all does this create one, and it creates exactly one draft.
        CommandId::GoToChat => {
            // In narrow mode only the focused pane is on screen — the other pane
            // is `display: none`. Its chat may still own the composer, but the
            // user cannot see that composer, so treating it as "the chat you are
            // already typing into" would throw them into a pane they did not
            // know existed. When the workspace can only show one pane, the chat
            // in *that* pane wins, exactly as in an unsplit workspace.
            let narrow = state.center_zone.with_untracked(|center_zone| {
                center_zone.is_split() && !width_allows_split(workspace_width)
            });
            let target = state.center_zone.with_untracked(|center_zone| {
                let focused = center_zone.focused_id();
                let newest_chat_in = |pane| {
                    center_zone.pane(pane).and_then(|pane| {
                        pane.tabs
                            .iter()
                            .rev()
                            .find(|tab| matches!(tab.content, TabContent::Chat { .. }))
                            .map(|tab| tab.id)
                    })
                };
                if !narrow && let Some((_, owner)) = center_zone.composer_owner() {
                    return Some(owner);
                }
                newest_chat_in(focused).or_else(|| newest_chat_in(focused.other()))
            });
            match target {
                Some(tab) => {
                    reveal_tab(state, tab);
                }
                None => begin_new_chat(state, None),
            }
        }
        CommandId::FocusPrimaryPane => {
            state.focus_pane(PaneId::Primary);
        }
        CommandId::FocusSecondaryPane => {
            state.focus_pane(PaneId::Secondary);
        }
        CommandId::CloseEditorPane => {
            let focused = state
                .center_zone
                .with_untracked(|center_zone| center_zone.focused_id());
            state.close_pane(focused);
        }
        CommandId::CloseOtherPane => state.close_other_pane(),
        CommandId::ToggleSettings => {
            state.command_palette_open.set(false);
            state.settings_open.update(|open| *open = !*open);
        }
        CommandId::CompactContext => {
            let Some(agent) = state.active_agent.get_untracked() else {
                return;
            };
            let state = state.clone();
            let name = state.agents.with_untracked(|agents| {
                agents
                    .iter()
                    .find(|candidate| {
                        candidate.host_id == agent.host_id && candidate.agent_id == agent.agent_id
                    })
                    .map(|candidate| candidate.name.clone())
                    .unwrap_or_else(|| "this agent".to_owned())
            });
            wasm_bindgen_futures::spawn_local(async move {
                crate::actions::request_context_compaction(state, agent, name).await;
            });
        }
        CommandId::SendFeedback => {
            state.command_palette_open.set(false);
            state.feedback_open.set(true);
        }
    }
}

/// Perform the select action for a given result index.
/// Uses expect_context to avoid capturing the non-Copy AppState.
fn do_select(
    results: Memo<Vec<PaletteResult>>,
    idx: usize,
    workspace_width: Option<f64>,
    notice: RwSignal<Option<&'static str>>,
) {
    let state = expect_context::<AppState>();
    let items = results.get();
    if idx >= items.len() {
        return;
    }
    match &items[idx] {
        PaletteResult::File { path, .. } => {
            crate::actions::open_project_path_at(&state, path.clone(), OpenTarget::Focused);
        }
        PaletteResult::Command { entry_index } => {
            let id = COMMANDS[*entry_index].id;
            if let CommandAvailability::Disabled(reason) =
                untrack(|| command_availability(&state, id, workspace_width))
            {
                notice.set(Some(reason));
                announce(reason);
                return;
            }
            execute_command(&state, id, workspace_width);
        }
        PaletteResult::WorkflowRun {
            host_id,
            workflow_id,
            project_id,
            name,
            inputs,
        } => {
            // A workflow that declares inputs must collect them first: route it
            // through the same global inputs modal the panel uses, instead of
            // firing the trigger with an empty input map. Inputless workflows
            // run in one step.
            if inputs.is_empty() {
                let host_stream = state
                    .host_streams
                    .with_untracked(|streams| streams.get(host_id).cloned());
                if let Some(host_stream) = host_stream {
                    let host_id = host_id.clone();
                    let workflow_id = workflow_id.clone();
                    let project_id = project_id.clone();
                    spawn_local(async move {
                        if let Err(error) = send::trigger_workflow(
                            &host_id,
                            host_stream,
                            workflow_id,
                            project_id,
                            std::collections::HashMap::new(),
                        )
                        .await
                        {
                            log::error!("failed to trigger workflow from palette: {error}");
                        }
                    });
                }
            } else {
                state
                    .workflow_run_request
                    .set(Some(crate::state::WorkflowRunRequest {
                        host_id: host_id.clone(),
                        workflow_id: workflow_id.clone(),
                        project_id: project_id.clone(),
                        name: name.clone(),
                        inputs: inputs.clone(),
                    }));
            }
        }
    }
    state.command_palette_open.set(false);
}

#[component]
pub fn CommandPalette() -> impl IntoView {
    let state = expect_context::<AppState>();
    let open = state.command_palette_open;
    let file_views = state.file_views;
    let file_view_epochs = state.file_view_epochs;
    let active_project = state.active_project;
    let workflow_state = state.clone();
    let project_state = state.clone();
    let open_project = Callback::new(move |_: web_sys::MouseEvent| {
        project_state.command_palette_open.set(false);
        crate::components::host_browser::open_project_browser(&project_state);
    });

    let input = RwSignal::new(String::new());
    let selected_index = RwSignal::new(0usize);

    let is_command_mode = Memo::new(move |_| input.get().starts_with('>'));
    let file_window = RwSignal::new(None::<(crate::state::ActiveProjectRef, ProjectFileWindow)>);
    let desired_file_view = Memo::new(move |_| {
        let project = active_project.get();
        ProjectFileView::QuickOpen {
            query: input.get().trim().to_owned(),
            window: file_window.with(|selected| {
                selected
                    .as_ref()
                    .filter(|(owner, _)| Some(owner) == project.as_ref())
                    .map(|(_, window)| window.clone())
                    .unwrap_or(ProjectFileWindow::First)
            }),
        }
    });
    let file_epoch = Memo::new(move |_| {
        active_project
            .get()
            .and_then(|project| file_view_epochs.with(|epochs| epochs.get(&project).copied()))
    });
    Effect::new(
        move |previous: Option<Option<(crate::state::ActiveProjectRef, ProjectFileView)>>| {
            let current = if open.get() && !is_command_mode.get() {
                active_project.get().map(|project| {
                    file_epoch.get();
                    (project, desired_file_view.get())
                })
            } else {
                None
            };
            if let Some(Some((project, view))) = previous
                && current
                    .as_ref()
                    .is_none_or(|(current, _)| *current != project)
            {
                crate::send::project_file_view(project, view, false);
            }
            if let Some((project, view)) = current.clone() {
                crate::send::project_file_view(project, view, true);
            }
            current
        },
    );
    let file_page = Memo::new(move |_| {
        let project = active_project.get()?;
        let desired = desired_file_view.get();
        file_views.with(|map| {
            map.get(&project)?
                .iter()
                .find(|page| page.view == desired)
                .map(|page| (project.clone(), page.state.clone()))
        })
    });

    let results: Memo<Vec<PaletteResult>> = Memo::new(move |_| {
        let query_raw = input.get();
        let command_mode = query_raw.starts_with('>');

        if command_mode {
            let query = query_raw[1..].trim();
            let mut scored: Vec<(PaletteResult, u32)> = COMMANDS
                .iter()
                .enumerate()
                .filter_map(|(i, cmd)| {
                    if query.is_empty() {
                        Some((PaletteResult::Command { entry_index: i }, 0))
                    } else {
                        fuzzy_score(query, cmd.name)
                            .map(|s| (PaletteResult::Command { entry_index: i }, s))
                    }
                })
                .collect();
            let active_project_ref = workflow_state.active_project.get();
            let active_host_id = active_project_ref
                .as_ref()
                .map(|active| active.host_id.clone())
                .or_else(|| workflow_state.selected_host_id.get());
            if let Some(host_id) = active_host_id {
                let active_project_id = active_project_ref
                    .as_ref()
                    .map(|active| active.project_id.clone());
                let summaries = workflow_state
                    .workflow_summaries
                    .with(|map| map.get(&host_id).cloned().unwrap_or_default());
                // Run only the workflows effective for the active context: a
                // project workflow shadows the same-id global in its project, so
                // the palette never lists or triggers the wrong definition.
                let workflows = crate::components::workflows_panel::effective_summaries(
                    &summaries,
                    active_project_id.as_ref(),
                );
                for workflow in workflows {
                    let label = format!("Run Workflow {}", workflow.name);
                    let Some(score) = (if query.is_empty() {
                        Some(0)
                    } else {
                        fuzzy_score(query, &label).or_else(|| fuzzy_score(query, &workflow.id.0))
                    }) else {
                        continue;
                    };
                    let project_id = match &workflow.source.scope {
                        WorkflowSourceScope::Project { project_id, .. } => Some(project_id.clone()),
                        WorkflowSourceScope::Global => active_project_id.clone(),
                    };
                    scored.push((
                        PaletteResult::WorkflowRun {
                            host_id: host_id.clone(),
                            workflow_id: workflow.id,
                            project_id,
                            name: workflow.name,
                            inputs: workflow.inputs,
                        },
                        score,
                    ));
                }
            }
            scored.sort_by_key(|score| std::cmp::Reverse(score.1));
            scored
                .into_iter()
                .take(10)
                .map(|(result, _)| result)
                .collect()
        } else {
            match file_page.get() {
                Some((_, ProjectFileViewState::Ready { entries, .. })) => entries
                    .into_iter()
                    .map(|entry| {
                        let display_path = protocol::visible_file_path(&entry.path.relative_path);
                        let name = display_path
                            .rsplit('/')
                            .next()
                            .unwrap_or(&display_path)
                            .to_owned();
                        PaletteResult::File {
                            name,
                            root_label: root_display_name(&entry.path.root),
                            path: entry.path,
                            display_path,
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
    });

    let result_count = Memo::new(move |_| results.get().len());
    let width = workspace_width();
    // The last refusal, shown inline on the still-open surface.
    let notice: RwSignal<Option<&'static str>> = RwSignal::new(None);

    let on_keydown = move |ev: web_sys::KeyboardEvent| match ev.key().as_str() {
        "Escape" => {
            ev.prevent_default();
            open.set(false);
        }
        "ArrowDown" => {
            ev.prevent_default();
            notice.set(None);
            let count = result_count.get();
            if count > 0 {
                selected_index.update(|i: &mut usize| *i = (*i + 1) % count);
            }
        }
        "ArrowUp" => {
            ev.prevent_default();
            notice.set(None);
            let count = result_count.get();
            if count > 0 {
                selected_index.update(|i: &mut usize| {
                    *i = if *i == 0 { count - 1 } else { *i - 1 };
                });
            }
        }
        "Enter" => {
            ev.prevent_default();
            do_select(
                results,
                selected_index.get_untracked(),
                width.get_untracked(),
                notice,
            );
        }
        _ => {}
    };

    let on_input = move |ev: web_sys::Event| {
        let target = ev.target().unwrap();
        let el: web_sys::HtmlInputElement = target.unchecked_into();
        input.set(el.value());
        file_window.set(None);
        selected_index.set(0);
        notice.set(None);
    };

    let on_backdrop_click = move |_| {
        open.set(false);
    };

    let input_ref = NodeRef::<leptos::html::Input>::new();

    Effect::new(move |_| {
        if open.get() {
            input.set(String::new());
            file_window.set(None);
            selected_index.set(0);
            notice.set(None);
            if let Some(el) = input_ref.get() {
                let _ = el.focus();
            }
        }
    });

    let mode_label = move || {
        if is_command_mode.get() {
            "Commands"
        } else {
            "Files"
        }
    };

    view! {
        <Show when=move || open.get()>
            <div class="cp-overlay" on:click=on_backdrop_click>
                <div class="cp-modal" on:click=|ev: web_sys::MouseEvent| ev.stop_propagation()>
                    <div class="cp-header">
                        <input
                            node_ref=input_ref
                            class="cp-input"
                            type="text"
                            placeholder="Search files... (type > for commands)"
                            on:input=on_input
                            on:keydown=on_keydown
                            prop:value=move || input.get()
                            spellcheck="false"
                            {..leptos::attr::custom::custom_attribute("autocorrect", "off")}
                            autocapitalize="none"
                            autocomplete="off"
                        />
                        <span class="cp-mode-badge">{mode_label}</span>
                    </div>
                    // A refused action explains itself here, on the surface the
                    // user is still looking at, and is announced politely.
                    <Show when=move || notice.get().is_some()>
                        <div class="cp-notice" role="status" data-testid="cp-notice">
                            {move || notice.get().unwrap_or_default()}
                        </div>
                    </Show>
                    <div class="cp-results">
                        {move || {
                            results.get().into_iter().enumerate().map(|(idx, result)| {
                                let is_selected = move || selected_index.get() == idx;
                                let on_click = move |_ev: web_sys::MouseEvent| {
                                    selected_index.set(idx);
                                    do_select(results, idx, width.get_untracked(), notice);
                                };
                                match result {
                                    PaletteResult::File {
                                        name,
                                        display_path,
                                        root_label,
                                        ..
                                    } => {
                                        // Enter opens the file in the focused pane; splits are
                                        // created by dragging tabs, not from this row.
                                        view! {
                                            <div
                                                class="cp-result-item"
                                                class:selected=is_selected
                                                aria-keyshortcuts="Enter"
                                                on:click=on_click
                                            >
                                                <span class="cp-file-name">{name}</span>
                                                <span class="cp-root-label">{root_label}</span>
                                                <span class="cp-file-path">{display_path}</span>
                                                <Show when=is_selected>
                                                    <span class="cp-row-hints" data-testid="cp-row-hints">
                                                        <kbd class="cp-cmd-shortcut">"Enter"</kbd>
                                                        <span class="cp-hint-label">"Open"</span>
                                                    </span>
                                                </Show>
                                            </div>
                                        }.into_any()
                                    }
                                    PaletteResult::Command { entry_index } => {
                                        let cmd = &COMMANDS[entry_index];
                                        let name = cmd.name;
                                        // Hint and matcher come from the one typed chord, so the
                                        // key a user is told to press is the key that runs.
                                        let shortcut = cmd.shortcut_hint();
                                        let command_id = cmd.id;
                                        let reason_id = format!("cp-reason-{entry_index}");
                                        // A command that can't run right now stays listed, stays
                                        // selectable, and explains itself instead of disappearing.
                                        let availability_state = expect_context::<AppState>();
                                        let availability = Memo::new(move |_| {
                                            command_availability(
                                                &availability_state,
                                                command_id,
                                                width.get(),
                                            )
                                        });
                                        let disabled = move || !availability.get().is_enabled();
                                        let reason = move || {
                                            availability.get().reason().unwrap_or_default().to_owned()
                                        };
                                        let described_by = {
                                            let reason_id = reason_id.clone();
                                            move || disabled().then(|| reason_id.clone())
                                        };
                                        view! {
                                            <div
                                                class="cp-result-item"
                                                class:selected=is_selected
                                                class:disabled=disabled
                                                aria-disabled=move || disabled().then_some("true")
                                                aria-describedby=described_by
                                                title=reason
                                                // Selection (and therefore Enter) still reaches a
                                                // disabled row: `do_select` refuses it and states
                                                // the reason, rather than the row being inert.
                                                on:click=on_click
                                            >
                                                <span class="cp-cmd-name">{name}</span>
                                                <Show when=disabled>
                                                    <span class="cp-cmd-reason" id=reason_id.clone()>
                                                        {reason}
                                                    </span>
                                                </Show>
                                                {shortcut.map(|hint| view! {
                                                    <kbd class="cp-cmd-shortcut">{hint}</kbd>
                                                })}
                                            </div>
                                        }.into_any()
                                    }
                                    PaletteResult::WorkflowRun { name, .. } => {
                                        view! {
                                            <div
                                                class="cp-result-item"
                                                class:selected=is_selected
                                                on:click=on_click
                                            >
                                                <span class="cp-cmd-name">{format!("Run Workflow: {name}")}</span>
                                                <span class="cp-file-path">"Workflows"</span>
                                            </div>
                                        }.into_any()
                                    }
                                }
                            }).collect_view()
                        }}
                        {move || if is_command_mode.get() {
                            results.get().is_empty().then(|| view! { <div class="cp-empty">"No results"</div> }).into_any()
                        } else if active_project.get().is_none() {
                            view! { <button class="cp-empty" on:click=move |event| open_project.run(event)>"Open project"</button> }.into_any()
                        } else {
                            match file_page.get() {
                                None | Some((_, ProjectFileViewState::Loading)) => view! { <div class="cp-empty" role="status">"Searching…"</div> }.into_any(),
                                Some((_, ProjectFileViewState::Unavailable { message })) => view! { <div role="alert">{message}</div> }.into_any(),
                                Some((project, ProjectFileViewState::Ready { entries, previous, next })) => {
                                    let choose_window = Callback::new(move |window: ProjectFileWindow| {
                                        selected_index.set(0);
                                        file_window.set(Some((project.clone(), window)));
                                    });
                                    view! {
                                    {entries.is_empty().then(|| view! { <div class="cp-empty">"No results"</div> })}
                                    <div class="fe-pages">
                                        {previous.map(|cursor| view! { <button on:click=move |_| { choose_window.run(ProjectFileWindow::Before(cursor.clone())); }>"Previous"</button> })}
                                        {next.map(|cursor| view! { <button on:click=move |_| { choose_window.run(ProjectFileWindow::After(cursor.clone())); }>"Next"</button> })}
                                    </div>
                                }.into_any()
                                },
                                Some((_, ProjectFileViewState::Closed)) => ().into_any(),
                                Some((_, ProjectFileViewState::DirectoryMissing)) => view! { <div role="alert">"Directory no longer exists"</div> }.into_any(),
                            }
                        }}
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::ActiveProjectRef;
    use crate::wasm_test_support::mount_to;
    use protocol::ProjectRootPath;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    async fn settle() {
        for _ in 0..3 {
            let promise = js_sys::Promise::new(&mut |resolve, _reject| {
                web_sys::window()
                    .unwrap()
                    .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                    .unwrap();
            });
            let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        }
    }

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    fn chord_event(key: &str, ctrl: bool, shift: bool) -> web_sys::KeyboardEvent {
        let init = web_sys::KeyboardEventInit::new();
        init.set_key(key);
        init.set_ctrl_key(ctrl);
        init.set_shift_key(shift);
        web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &init).unwrap()
    }

    /// The other half of the display contract, asserted where a real
    /// `KeyboardEvent` exists: uppercasing the *hint* must not change what the
    /// chord *matches*. A browser reports whichever case the platform sends.
    #[wasm_bindgen_test]
    async fn a_letter_chord_matches_either_case() {
        let chord = Chord::cmd("n");
        assert!(
            chord.matches(&chord_event("n", true, false)),
            "the key as typed"
        );
        assert!(
            chord.matches(&chord_event("N", true, false)),
            "and as the platform may report it — display uppercases, matching \
             must not care"
        );
        assert!(
            !chord.matches(&chord_event("n", false, false)),
            "the modifier is still required"
        );
        assert!(
            !chord.matches(&chord_event("m", true, false)),
            "and it is still the right key"
        );

        // The generated global table routes either case to the same command.
        assert_eq!(
            global_command_for(&chord_event("N", true, false)),
            Some(CommandId::NewChat)
        );
    }

    /// `Ctrl+,` has always toggled the settings panel — that is what the
    /// pre-split global keydown arm did. The typed table must route the chord
    /// to a command that still toggles, not to one that only opens.
    #[wasm_bindgen_test]
    async fn ctrl_comma_routes_globally_and_still_toggles_settings() {
        let state = AppState::new();

        assert_eq!(
            global_command_for(&chord_event(",", true, false)),
            Some(CommandId::ToggleSettings),
            "the generated global handler routes Ctrl+, to the settings command"
        );

        execute_command(&state, CommandId::ToggleSettings, None);
        assert!(
            state.settings_open.get_untracked(),
            "the first press opens settings"
        );
        execute_command(&state, CommandId::ToggleSettings, None);
        assert!(
            !state.settings_open.get_untracked(),
            "the second press closes it again — the shortcut toggles, as it \
             always has"
        );
    }

    /// The selected result row advertises its single activation: Enter opens the
    /// file in the focused pane. Splits are created by dragging tabs, so the row
    /// must not advertise (or expose to assistive tech) an open-to-the-side chord.
    #[wasm_bindgen_test]
    async fn the_selected_result_row_advertises_open_only() {
        let container = make_container();
        let state = AppState::new();
        state.active_project.set(Some(ActiveProjectRef {
            host_id: "h1".to_owned(),
            project_id: ProjectId("proj-1".to_owned()),
        }));
        state.file_views.update(|views| {
            views.insert(
                state.active_project.get_untracked().unwrap(),
                vec![protocol::ProjectFileViewStatePayload {
                    view: ProjectFileView::QuickOpen {
                        query: String::new(),
                        window: ProjectFileWindow::First,
                    },
                    state: ProjectFileViewState::Ready {
                        entries: vec![protocol::ProjectFileCursor {
                            path: ProjectPath {
                                root: ProjectRootPath("/repo".to_owned()),
                                relative_path: "main.rs".to_owned(),
                            },
                            kind: protocol::ProjectFileKind::File,
                            score: 0,
                        }],
                        previous: None,
                        next: None,
                    },
                }],
            );
        });
        state.command_palette_open.set(true);

        let state_for_mount = state.clone();
        let _handle = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <CommandPalette /> }
        });
        settle().await;

        // Only the File-kind entry is openable: a directory is not a result.
        assert_eq!(
            container
                .query_selector_all(".cp-result-item")
                .unwrap()
                .length(),
            1,
            "the server file result is offered for opening"
        );
        let row: HtmlElement = container
            .query_selector(".cp-result-item")
            .unwrap()
            .expect("the file result row")
            .dyn_into()
            .unwrap();
        assert!(
            row.text_content().unwrap_or_default().contains("main.rs"),
            "and it is the file, not the directory"
        );
        assert_eq!(
            row.get_attribute("aria-keyshortcuts").as_deref(),
            Some("Enter"),
            "the row exposes only its single Enter activation to assistive \
             technology — no open-to-the-side chord remains"
        );

        let hints = container
            .query_selector("[data-testid=\"cp-row-hints\"]")
            .unwrap()
            .expect("the selected row shows its hint")
            .text_content()
            .unwrap_or_default();
        assert!(
            hints.contains("Open"),
            "the open activation is named, got {hints:?}"
        );
        assert!(
            !hints.contains("Side"),
            "splits are drag-only: the row must not advertise Open to the Side, \
             got {hints:?}"
        );
        let child = state.active_project.get_untracked().unwrap();
        let mut parent_page = state.file_views.get_untracked()[&child][0].clone();
        state.file_views.update(|views| {
            if let ProjectFileViewState::Ready { entries, next, .. } =
                &mut views.get_mut(&child).unwrap()[0].state
            {
                *next = entries.first().cloned();
            }
        });
        settle().await;
        let next = (0..container.query_selector_all("button").unwrap().length())
            .filter_map(|index| container.query_selector_all("button").unwrap().item(index))
            .find(|button| button.text_content().as_deref() == Some("Next"))
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        next.click();
        settle().await;
        let parent = ActiveProjectRef {
            host_id: child.host_id,
            project_id: ProjectId("parent".into()),
        };
        if let ProjectFileViewState::Ready { entries, .. } = &mut parent_page.state {
            entries[0].path = ProjectPath {
                root: ProjectRootPath("/parent".into()),
                relative_path: "earlier.rs".into(),
            };
        }
        state.file_views.update(|views| {
            views.insert(parent.clone(), vec![parent_page]);
        });
        state.active_project.set(Some(parent));
        settle().await;
        assert!(
            container.text_content().unwrap().contains("earlier.rs"),
            "switching from a paged child starts the parent's canonical First page"
        );
        assert!(!container.text_content().unwrap().contains("Searching…"));
        state.active_project.set(None);
        settle().await;
        assert!(
            !container.text_content().unwrap().contains("Searching…"),
            "no project means no pending search"
        );
        assert!(
            (0..container.query_selector_all("button").unwrap().length())
                .filter_map(|index| container.query_selector_all("button").unwrap().item(index))
                .any(|button| button.text_content().as_deref() == Some("Open project")),
            "the missing prerequisite is an action, not an endless spinner"
        );
    }
}
