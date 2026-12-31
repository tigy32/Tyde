//! Browser (PWA) bridge backend.
//!
//! Direct-to-wasm host I/O: transport + connection manager ([`connection`]),
//! IndexedDB persistence ([`store`]), QR scanning ([`qr`]), and an in-process
//! event hub ([`events`]).

mod connection;
mod direct;
mod events;
pub(crate) mod idb;
mod qr;
mod service;
mod store;

use host_config::HostLineEvent;
use mobile_pairing::{
    MobilePairingQrOffer, mobile_pairing_qr_protocol_version, parse_mobile_pairing_qr_offer,
};
use mobile_shell_types::{
    KnownConnectionInstance, LocalHostId, PairedHostConnectionStatusEvent, PairedHostSummary,
};
use protocol::PROTOCOL_VERSION;

use crate::state::PairingOffer;

use super::{
    Accepted, ConnectionInvalidation, InvalidationRejected, SendRejected,
    SubmissionTransportOutcomeEvent, UnlistenHandle,
};
use store::{IndexedDbHostStore, IndexedDbPskStore, PskStore, WebPairedHostRecord};

pub use qr::{ensure_camera_permission, scan_qr};
pub use service::{
    AuthProvider, RedeemOutcome, authenticate as authenticate_managed,
    complete_boot_auth_callback as complete_boot_managed_auth_callback, native_sign_in,
    probe_auth as probe_managed_auth,
};

#[cfg(all(test, target_arch = "wasm32"))]
pub use connection::{
    TEST_CONNECTION_INSTANCE_ID, TestSendGuard, test_capture_sends, test_clean_sends,
    test_defer_sends, test_emit_send_outcome, test_outgoing_queue, test_reject_sends,
    test_resolve_next_send, test_send_attempts, test_sent_lines,
};

// ── Paired-host queries ───────────────────────────────────────────────────

pub async fn list_paired_hosts() -> Result<Vec<PairedHostSummary>, String> {
    IndexedDbHostStore.list_summaries().await
}

pub async fn list_paired_host_connection_statuses()
-> Result<Vec<PairedHostConnectionStatusEvent>, String> {
    Ok(connection::manager().connection_statuses())
}

/// The browser delivers host lines straight to the live listener, so there is
/// never a detached backlog to drain (see [`connection`] module docs).
pub async fn list_pending_host_lines() -> Result<Vec<HostLineEvent>, String> {
    Ok(Vec::new())
}

// ── Pairing ───────────────────────────────────────────────────────────────

/// sessionStorage key under which the web loader (`web/loader/loader.js`)
/// stashes the full raw `tyde-pair://…` pairing URI before it boots this
/// bundle, so first-time pairing can complete without a second scan. MUST stay
/// in sync with `PAIR_URI_KEY` in the loader.
const PENDING_PAIRING_URI_KEY: &str = "tyde.pair.uri";

/// Reads and CLEARS the pending pairing URI the loader stashed (if any).
///
/// The URI is returned raw and unparsed — callers run the authoritative
/// [`classify_pairing_offer`] themselves; the loader is trusted only to have
/// routed us here, not to have validated the payload. The key is always cleared
/// so a stale URI cannot replay on a later reload.
pub fn take_pending_pairing_uri() -> Option<String> {
    let storage = web_sys::window()?.session_storage().ok()??;
    let value = storage.get_item(PENDING_PAIRING_URI_KEY).ok()??;
    // Clear regardless of contents so a malformed/forged stash cannot persist.
    let _ = storage.remove_item(PENDING_PAIRING_URI_KEY);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Classifies a scanned/pasted pairing URI into the typed [`PairingOffer`] the
/// pairing flow renders from. Managed (`tyde-pair://v2`) offers drive the
/// `tycode.dev` auth + redeem sequence; legacy (`tyde-pair://v1`) public-broker
/// offers fail closed to a repair-required screen — never a silent legacy
/// connect (locked decision #8). A protocol-version mismatch triggers the same
/// loader self-heal reboot the legacy path uses, then returns an error so this
/// bundle never proceeds.
pub async fn classify_pairing_offer(qr_uri: &str) -> Result<PairingOffer, String> {
    if crate::native::is_native() {
        match super::loader::native_admission("nativePreparePairing", qr_uri).await {
            super::loader::BrowserOutcome::Matching => {}
            super::loader::BrowserOutcome::Unavailable { reason } => {
                return Err(reason.message().into());
            }
            _ => return Err("The exact host client is loading".into()),
        }
    }

    if let Some(version) = mobile_pairing_qr_protocol_version(qr_uri)
        .map_err(|error| format!("invalid mobile pairing URI: {error}"))?
        && version != PROTOCOL_VERSION
    {
        log::info!(
            "mobile_pairing_schema_handoff host_protocol={version} client_protocol={PROTOCOL_VERSION}"
        );
        request_loader_repair(qr_uri);
        return Err(
            "Switching to the client for this host. If this page does not reload, open the \
             pairing QR with your phone's Camera app."
                .to_owned(),
        );
    }
    let offer = parse_mobile_pairing_qr_offer(qr_uri)
        .map_err(|error| format!("invalid mobile pairing URI: {error}"))?;
    match offer {
        MobilePairingQrOffer::ManagedService(payload) => {
            let host_label = normalize_host_label(payload.host_label.clone())?;
            Ok(PairingOffer::ManagedService { host_label })
        }
        MobilePairingQrOffer::Direct(payload) => {
            if crate::native::is_native() {
                crate::native::direct_origin(qr_uri)?;
            }
            let host_label = normalize_host_label(payload.host_label.clone())?;
            Ok(PairingOffer::SelfHosted { host_label })
        }
        MobilePairingQrOffer::LegacyRepairRequired => Ok(PairingOffer::RepairRequired {
            message: LEGACY_QR_REPAIR_MESSAGE.to_owned(),
        }),
    }
}

/// Redeems against the pinned native host link or this browser document's origin.
/// Returns the exact persisted record after starting its existing connection
/// actor; this is not protocol Welcome/bootstrap or Connected authority.
pub async fn redeem_self_hosted_and_connect(qr_uri: &str) -> Result<LocalHostId, String> {
    let offer = parse_mobile_pairing_qr_offer(qr_uri)
        .map_err(|error| format!("invalid mobile pairing URI: {error}"))?;
    let MobilePairingQrOffer::Direct(payload) = offer else {
        return Err("this pairing code is not for a self-hosted Tyde".to_owned());
    };
    let host_label = normalize_host_label(payload.host_label.clone())?;
    let native_origin = if crate::native::is_native() {
        Some(crate::native::direct_origin(qr_uri)?)
    } else {
        None
    };
    let origin = match &native_origin {
        Some(origin) => origin.clone(),
        None => direct::document_origin()?,
    };

    let grant = direct::redeem_direct_offer(
        &origin,
        &protocol::MobileDirectPairRequest {
            offer_id: payload.offer_id.clone(),
            offer_secret: payload.offer_secret.clone(),
            device_label: default_device_label(),
        },
    )
    .await?;

    let token_key_id = store::store_device_token(&grant.device_token.0).await?;
    let record = WebPairedHostRecord {
        local_host_id: LocalHostId(uuid::Uuid::new_v4().to_string()),
        host_label,

        psk_keychain_key_id: None,
        credential_fingerprint: store::direct_credential_fingerprint(&origin, &grant.device_id),
        auto_connect: true,
        last_connected_at_ms: None,
        managed: None,
        direct: Some(store::DirectPairingRecord {
            native_origin,
            device_id: grant.device_id.0.clone(),
            device_token_key_id: token_key_id.clone(),
        }),
    };
    let local_host_id = record.local_host_id.clone();

    if let Err(message) = IndexedDbHostStore.insert(record).await {
        let _ = store::delete_device_secret(&token_key_id).await;
        return Err(message);
    }

    if crate::native::is_native() {
        connection::manager().disconnect_others(&local_host_id)?;
        super::loader::native_pairing_saved(&local_host_id).await?;
        super::loader::save_selection(Some(&local_host_id))
            .map_err(|reason| reason.message().to_owned())?;
    }
    emit_paired_hosts_changed().await;
    connection::manager().connect(local_host_id.clone()).await?;
    Ok(local_host_id)
}

/// Label a freshly paired phone shows up as in the host's device list until the
/// user renames it.
fn default_device_label() -> String {
    web_sys::window()
        .and_then(|window| window.navigator().platform().ok())
        .map(|platform| platform.trim().to_owned())
        .filter(|platform| !platform.is_empty())
        .unwrap_or_else(|| "Phone".to_owned())
}

/// Redeems a managed offer with `tycode.dev` and connects to the managed relay.
/// Thin re-export of the [`service`] seam so the pairing flow calls it through
/// the `bridge` façade like every other host action.
pub async fn redeem_managed_and_connect(qr_uri: &str) -> Result<LocalHostId, RedeemOutcome> {
    service::redeem_and_connect(qr_uri).await
}

/// User-facing copy for a legacy public-broker QR that fails closed. Kept in one
/// place so the scan-time and stored-record repair surfaces stay consistent.
const LEGACY_QR_REPAIR_MESSAGE: &str = "This is an older Tyde pairing code that used the shared public broker, which is no longer supported. Open Tyde on your computer, open the Mobile tab in Settings (Settings → Mobile), turn on mobile access again, and scan the new QR code to re-pair.";

// ── Connection control ────────────────────────────────────────────────────

pub async fn connect_paired_host(local_host_id: &LocalHostId) -> Result<(), String> {
    connection::manager().connect(local_host_id.clone()).await
}

pub async fn reconnect_paired_host(local_host_id: &LocalHostId) -> Result<(), String> {
    connection::manager().reconnect(local_host_id.clone()).await
}

pub async fn disconnect_paired_host(local_host_id: &LocalHostId) -> Result<(), String> {
    connection::manager().disconnect(local_host_id.clone())
}

pub async fn forget_paired_host(local_host_id: &LocalHostId) -> Result<(), String> {
    if crate::native::is_native() {
        return match super::loader::native_admission("nativeForgetHost", &local_host_id.0).await {
            super::loader::BrowserOutcome::Reloading => Ok(()),
            super::loader::BrowserOutcome::Unavailable { reason } => Err(reason.message().into()),
            _ => Err("Native pairing removal did not start".into()),
        };
    }
    let host_store = IndexedDbHostStore;
    let record = host_store
        .get(local_host_id)
        .await?
        .ok_or_else(|| format!("paired host {local_host_id} was not found"))?;
    // Best-effort disconnect (ignore "no active connection").
    let _ = connection::manager().disconnect(local_host_id.clone());
    // Drop the in-memory managed relay grant so a forgotten host can't reuse it.

    // Attempt every deletion so a single failure can't strand the rest, and
    // report all failures explicitly rather than silently ignoring them
    // (finding #8). The PSK and the managed device pairing secret both live in
    // the secret store; the record itself lives in the host store.
    let mut failures: Vec<String> = Vec::new();
    if let Some(key_id) = record.psk_keychain_key_id.as_ref()
        && let Err(error) = IndexedDbPskStore.delete(key_id).await
    {
        failures.push(format!("PSK ({key_id}): {error}"));
    }
    if let Some(direct) = record.direct.as_ref()
        && let Err(error) = store::delete_device_secret(&direct.device_token_key_id).await
    {
        failures.push(format!(
            "device token ({}): {error}",
            direct.device_token_key_id
        ));
    }
    if let Some(managed) = record.managed.as_ref()
        && let Err(error) = store::delete_device_secret(&managed.device_secret_key_id).await
    {
        failures.push(format!(
            "device secret ({}): {error}",
            managed.device_secret_key_id
        ));
    }
    if let Err(error) = host_store.remove(local_host_id).await {
        failures.push(format!("host record: {error}"));
    }
    emit_paired_hosts_changed().await;

    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "paired host {local_host_id} was only partially forgotten; retry to finish cleanup ({})",
            failures.join("; ")
        ))
    }
}

/// Web-only: start the Tyggs sign-in through `tycode.dev`. When `resume_qr_uri`
/// is `Some` (mid-pairing), the scanned URI is stashed so the flow resumes after
/// the redirect; when `None` (reconnecting an already-paired host), only the
/// sign-in redirect happens. The selected provider is validated against the
/// loader config before the page navigates to the `tycode.dev`-hosted OAuth
/// start URL; `tycode.dev` completes the Tyggs dance and sets the session cookie
/// — no Tyggs secret ever reaches JS.
pub fn tyggs_auth_providers() -> Result<Vec<AuthProvider>, String> {
    service::auth_providers()
}

pub fn begin_tyggs_sign_in(
    provider: AuthProvider,
    resume_qr_uri: Option<&str>,
) -> Result<(), String> {
    if crate::native::is_native() {
        return Err("Native sign-in must use the system authentication session".into());
    }
    let url = service::tyggs_sign_in_url(provider)?;
    if let Some(qr_uri) = resume_qr_uri {
        stash_pending_pairing_uri(qr_uri);
    }
    let window = web_sys::window().ok_or("no window to start sign-in")?;
    window
        .location()
        .set_href(&url)
        .map_err(|error| format!("failed to start Tyggs sign-in: {}", js_error_string(&error)))
}

/// Stashes the raw pairing URI in the same sessionStorage slot the loader uses,
/// so [`take_pending_pairing_uri`] resumes pairing when the OAuth redirect
/// returns to this bundle.
fn stash_pending_pairing_uri(qr_uri: &str) {
    let Some(storage) =
        web_sys::window().and_then(|window| window.session_storage().ok().flatten())
    else {
        return;
    };
    let _ = storage.set_item(PENDING_PAIRING_URI_KEY, qr_uri);
}

fn js_error_string(value: &wasm_bindgen::JsValue) -> String {
    value.as_string().unwrap_or_else(|| format!("{value:?}"))
}

pub async fn set_paired_host_auto_connect(
    local_host_id: &LocalHostId,
    auto_connect: bool,
) -> Result<(), String> {
    IndexedDbHostStore
        .set_auto_connect(local_host_id, auto_connect)
        .await?;
    emit_paired_hosts_changed().await;
    Ok(())
}

pub async fn send_host_line(
    local_host_id: &LocalHostId,
    line: &str,
    custody: Option<crate::recovery::InputCustody>,
) -> Result<Accepted, SendRejected> {
    #[cfg(all(feature = "ui-fixtures", debug_assertions))]
    if crate::fixtures::is_requested() {
        return crate::fixtures::capture_send(local_host_id, line, custody).await;
    }

    connection::manager()
        .send_line(local_host_id.clone(), line.to_owned(), custody)
        .await
}

pub async fn send_voice_frame(
    local_host_id: &LocalHostId,
    frame: protocol::ProtocolFrame,
) -> Result<(), SendRejected> {
    connection::manager()
        .send_frame(local_host_id.clone(), frame)
        .await
}

pub fn invalidate_host_connection(
    local_host_id: &LocalHostId,
    reason: ConnectionInvalidation,
) -> Result<(), InvalidationRejected> {
    connection::manager().invalidate(local_host_id, reason)
}

/// No-op: the browser path never assigns delivery ids, so there is nothing to
/// acknowledge (see [`connection`] module docs).
pub async fn ack_host_line(_local_host_id: &LocalHostId, _delivery_id: u64) -> Result<(), String> {
    Ok(())
}

/// Replays current statuses and auto-connects any `auto_connect` host that is
/// not already live — the browser equivalent of the Tauri boot flow's
/// auto-connect, which has no separate process to do it here.
pub async fn frontend_attached(
    _known_connection_instance_ids: &[KnownConnectionInstance],
) -> Result<(), String> {
    let manager = connection::manager();
    manager.frontend_attached();
    let records = IndexedDbHostStore.list().await?;
    for record in records.into_iter().filter(|record| record.auto_connect) {
        if crate::native::is_native()
            && (!super::loader::native_owns_host(&record.local_host_id)?
                || super::loader::read_selection()
                    .map_err(|reason| reason.message().to_owned())?
                    .as_ref()
                    != Some(&record.local_host_id))
        {
            continue;
        }
        if let Err(error) = manager.connect(record.local_host_id.clone()).await {
            log::error!("auto-connect for {} failed: {error}", record.local_host_id);
        }
    }
    // Connection startup errors have already emitted the host's typed Failed
    // state; a second shell-level error would hide its recovery action.
    Ok(())
}

pub async fn wasm_log(level: &str, message: &str) {
    match level {
        "error" => log::error!("[web] {message}"),
        "warn" => log::warn!("[web] {message}"),
        "trace" => log::trace!("[web] {message}"),
        _ => log::info!("[web] {message}"),
    }
}

// ── Event listeners ───────────────────────────────────────────────────────

pub async fn listen_host_line(
    callback: impl Fn(HostLineEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(events::on_host_line(callback)))
}

pub async fn listen_host_disconnected(
    callback: impl Fn(host_config::HostDisconnectedEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(events::on_host_disconnected(
        callback,
    )))
}

pub async fn listen_host_error(
    callback: impl Fn(host_config::HostErrorEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(events::on_host_error(
        callback,
    )))
}

pub async fn listen_paired_hosts_changed(
    callback: impl Fn(mobile_shell_types::PairedHostsChangedEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(
        events::on_paired_hosts_changed(callback),
    ))
}

pub async fn listen_paired_host_connection_status(
    callback: impl Fn(PairedHostConnectionStatusEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(events::on_connection_status(
        callback,
    )))
}

pub async fn listen_mobile_shell_error(
    callback: impl Fn(mobile_shell_types::MobileShellError) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(events::on_shell_error(
        callback,
    )))
}

pub async fn listen_submission_transport_outcome(
    callback: impl Fn(SubmissionTransportOutcomeEvent) + 'static,
) -> Result<UnlistenHandle, String> {
    Ok(UnlistenHandle::from_cleanup(
        connection::on_submission_transport_outcome(callback),
    ))
}

// ── Pairing helpers ────────────────────────────────────────────────────────

async fn emit_paired_hosts_changed() {
    match IndexedDbHostStore.list_summaries().await {
        Ok(hosts) => {
            events::emit_paired_hosts_changed(mobile_shell_types::PairedHostsChangedEvent { hosts })
        }
        Err(error) => log::warn!("failed to emit paired hosts changed: {error}"),
    }
}

/// Dispatch the PWA loader's `tyde:repair-needed` event with the raw pairing URI
/// so the loader forgets the stale bundle and reboots into the version-matched
/// one (see `web/loader/loader.js` `onRepairNeeded`). Best-effort: any failure
/// (no window, CustomEvent unavailable) just leaves the returned `Err` to be
/// shown.
///
/// wasm-only: `web_sys::window()` is a wasm-bindgen import that panics on a
/// native target, and `parse_and_validate` runs in native unit tests, so the
/// non-wasm build gets a no-op stub.
#[cfg(target_arch = "wasm32")]
fn request_loader_repair(qr_uri: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let init = web_sys::CustomEventInit::new();
    init.set_detail(&wasm_bindgen::JsValue::from_str(qr_uri));
    if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict("tyde:repair-needed", &init) {
        let _ = window.dispatch_event(&event);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn request_loader_repair(_qr_uri: &str) {}

/// Historical bundles still emit this event; retain its browser compatibility
/// fixture without exposing an unconditional reload path to current dispatch.
#[cfg(all(test, target_arch = "wasm32"))]
pub fn request_loader_repair_version(release_version: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let init = web_sys::CustomEventInit::new();
    init.set_detail(&wasm_bindgen::JsValue::from_str(release_version));
    if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict("tyde:repair-version", &init)
    {
        let _ = window.dispatch_event(&event);
    }
}

fn normalize_host_label(host_label: String) -> Result<String, String> {
    let trimmed = host_label.trim().to_owned();
    if trimmed.is_empty() {
        return Err("mobile pairing QR host_label must not be empty".to_owned());
    }
    Ok(trimmed)
}

/// Shared managed-offer fixtures for the web-bridge wasm tests (this module and
/// [`service`]). Kept here so both test suites build identical managed URIs.
#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) mod tests_support {
    pub(crate) use super::service::isolated_test_auth;
    pub(crate) use super::store::{
        DirectPairingRecord, IndexedDbHostStore, IndexedDbPskStore, PskStore, WebPairedHostRecord,
        delete_device_secret,
    };
    use mobile_pairing::{
        ManagedMobilePairingQrPayload, ManagedMobilePairingQrPayloadParams, PreSharedKey,
    };
    use protocol::{MobilePairingOfferId, PROTOCOL_VERSION, TydeReleaseVersion};

    pub async fn store_reconnect_host() -> mobile_shell_types::LocalHostId {
        use super::store::{
            IndexedDbPskStore, ManagedPairingRecord, PskStore, store_device_secret,
        };
        let local_host_id = mobile_shell_types::LocalHostId(uuid::Uuid::new_v4().to_string());
        let key = IndexedDbPskStore
            .store(&PreSharedKey::from_slice(&[53; 32]).unwrap())
            .await
            .unwrap();
        let secret = store_device_secret("reconnect-fixture-device-secret")
            .await
            .unwrap();
        IndexedDbHostStore
            .insert(WebPairedHostRecord {
                local_host_id: local_host_id.clone(),
                host_label: "Reconnect host".to_owned(),
                psk_keychain_key_id: Some(key),
                credential_fingerprint: "reconnect-fixture".to_owned(),
                auto_connect: false,
                last_connected_at_ms: None,
                direct: None,
                managed: Some(ManagedPairingRecord {
                    pairing_id: "pair_reconnect".to_owned(),
                    device_id: "dev_reconnect".to_owned(),
                    device_secret_key_id: secret,
                }),
            })
            .await
            .unwrap();
        // Exercise the real IndexedDB upgrade path with an older saved record.
        // The existing reconnect flow must keep its identity and PSK usable.
        let raw = super::idb::get(super::idb::STORE_HOSTS, "all")
            .await
            .unwrap()
            .unwrap();
        let mut records: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let record = records
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|record| record["localHostId"] == local_host_id.0)
            .unwrap();
        record["broker"] =
            serde_json::json!({"url":"wss://retired.invalid/mqtt","auth":{"kind":"anonymous"}});
        record["room"] = serde_json::json!("AAAAAAAAAAAAAAAAAAAAAA");
        record["managed"]["broker"] = serde_json::json!({
            "endpoint":"wss://retired.invalid/mqtt", "provider":"aws_iot_core",
            "region":"us-west-2", "authorizer_name":"retired"
        });
        super::idb::put(super::idb::STORE_HOSTS, "all", &records.to_string())
            .await
            .unwrap();
        local_host_id
    }

    /// A managed v2 offer with deterministic room + PSK, so tests can assert the
    /// scanned rendezvous material is preserved through redeem/persistence.
    pub fn sample_managed_payload() -> ManagedMobilePairingQrPayload {
        ManagedMobilePairingQrPayload::new_with_key(ManagedMobilePairingQrPayloadParams {
            protocol_version: PROTOCOL_VERSION,
            release_version: TydeReleaseVersion::parse("0.8.19").expect("release version"),
            offer_id: MobilePairingOfferId::new("offer_01J").expect("offer id"),
            offer_secret: "offer_secret_from_qr".to_owned(),

            psk: PreSharedKey::from_slice(&[6_u8; 32]).expect("psk"),
            host_label: "Living Room".to_owned(),
            expires_at_ms: 4_102_444_800_000,
        })
    }

    pub fn sample_managed_uri() -> String {
        sample_managed_payload()
            .to_uri()
            .expect("encode managed pairing uri")
    }

    /// A managed URI whose embedded protocol version deliberately mismatches this
    /// build, to exercise the loader self-heal path.
    pub fn mismatched_protocol_managed_uri() -> String {
        let mut payload = ManagedMobilePairingQrPayload::new(
            PROTOCOL_VERSION,
            TydeReleaseVersion::parse("0.8.19").expect("release version"),
            MobilePairingOfferId::new("offer_01J").expect("offer id"),
            "offer_secret_from_qr".to_owned(),
            "Living Room".to_owned(),
            4_102_444_800_000,
        );
        payload.protocol_version = PROTOCOL_VERSION + 1;
        payload.to_uri().expect("encode managed pairing uri")
    }

    pub fn legacy_public_broker_uri() -> String {
        "tyde-pair://v1?legacy-retired".to_owned()
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use wasm_bindgen_test::*;

    use super::*;

    wasm_bindgen_test_configure!(run_in_browser);

    fn valid_uri() -> String {
        tests_support::sample_managed_uri()
    }

    #[wasm_bindgen_test]
    fn parse_and_validate_accepts_https_fragment_qr_value() {
        let uri = valid_uri();
        let wrapped = format!("https://tycode.dev/tyde/#{uri}");
        assert!(mobile_pairing::ManagedMobilePairingQrPayload::from_uri(&wrapped).is_err());
        let payload = service::parse_managed_offer(&wrapped).expect("https fragment pairing uri");
        assert_eq!(payload.host_label, "Living Room");
        assert_eq!(payload.protocol_version, PROTOCOL_VERSION);
    }

    fn mismatched_protocol_uri() -> String {
        tests_support::mismatched_protocol_managed_uri()
    }

    /// On a protocol mismatch the web bridge still rejects (strict check), AND it
    /// dispatches the loader's `tyde:repair-needed` event carrying the raw URI so
    /// the PWA loader can reboot into the version-matched bundle.
    #[wasm_bindgen_test]
    async fn protocol_mismatch_rejects_and_dispatches_repair_needed() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let window = web_sys::window().expect("window");
        let uri = mismatched_protocol_uri();

        let captured: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let captured_cb = captured.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
            if let Ok(custom) = event.dyn_into::<web_sys::CustomEvent>() {
                *captured_cb.borrow_mut() = custom.detail().as_string();
            }
        });
        window
            .add_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("add listener");

        let result = classify_pairing_offer(&uri).await;
        assert!(result.is_err(), "strict protocol check still rejects");

        window
            .remove_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("remove listener");

        assert_eq!(
            captured.borrow().as_deref(),
            Some(uri.as_str()),
            "repair-needed must carry the raw pairing URI for the loader to reboot",
        );
    }

    /// A protocol-matching URI must NOT dispatch repair-needed.
    #[wasm_bindgen_test]
    async fn matching_protocol_does_not_dispatch_repair_needed() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let window = web_sys::window().expect("window");
        let fired = Rc::new(RefCell::new(false));
        let fired_cb = fired.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
            *fired_cb.borrow_mut() = true;
        });
        window
            .add_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("add listener");

        let _ = classify_pairing_offer(&valid_uri())
            .await
            .expect("valid uri parses");

        window
            .remove_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("remove listener");

        assert!(!*fired.borrow(), "no repair on a matching protocol");
    }

    /// The reconnect self-heal dispatches `tyde:repair-version` carrying the
    /// host's release version so the loader can reboot an already-paired host
    /// into the version-matched bundle without a re-scan.
    #[wasm_bindgen_test]
    fn request_loader_repair_version_dispatches_event_with_version() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let window = web_sys::window().expect("window");
        let captured: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let captured_cb = captured.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
            if let Ok(custom) = event.dyn_into::<web_sys::CustomEvent>() {
                *captured_cb.borrow_mut() = custom.detail().as_string();
            }
        });
        window
            .add_event_listener_with_callback("tyde:repair-version", cb.as_ref().unchecked_ref())
            .expect("add listener");

        crate::bridge::request_loader_repair_version("0.8.19-beta.15");

        window
            .remove_event_listener_with_callback("tyde:repair-version", cb.as_ref().unchecked_ref())
            .expect("remove listener");

        assert_eq!(
            captured.borrow().as_deref(),
            Some("0.8.19-beta.15"),
            "repair-version must carry the release version for the loader to reboot",
        );
    }

    /// A managed (`tyde-pair://v2`) offer classifies as connectable managed
    /// service, carrying the host label for the auth screen.
    #[wasm_bindgen_test]
    async fn classify_managed_offer_returns_managed_service() {
        let uri = tests_support::sample_managed_uri();
        match classify_pairing_offer(&uri)
            .await
            .expect("classify managed")
        {
            PairingOffer::ManagedService { host_label } => assert_eq!(host_label, "Living Room"),
            other => panic!("expected managed service, got {other:?}"),
        }
    }

    /// A legacy (`tyde-pair://v1`) public-broker offer classifies as repair
    /// required — never a connectable offer.
    #[wasm_bindgen_test]
    async fn classify_legacy_public_broker_offer_requires_repair() {
        let uri = tests_support::legacy_public_broker_uri();
        match classify_pairing_offer(&uri).await.expect("classify legacy") {
            PairingOffer::RepairRequired { message } => {
                assert!(!message.is_empty(), "repair message must be actionable");
                assert!(
                    message.contains("Settings → Mobile"),
                    "repair must point at the tab that contains pairing: {message}"
                );
                assert!(
                    message.contains("Mobile tab in Settings"),
                    "spoken wording must not depend on the arrow glyph: {message}"
                );
                assert!(
                    !message.contains("Settings → Hosts"),
                    "the Hosts tab is a dead-end recovery path: {message}"
                );
            }
            other => panic!("expected repair required, got {other:?}"),
        }
    }

    /// The `https://tycode.dev/tyde/#<managed-uri>` loader-wrapped form also
    /// classifies as managed service (the QR secret rides in the fragment).
    #[wasm_bindgen_test]
    async fn classify_accepts_https_fragment_managed_offer() {
        let uri = tests_support::sample_managed_uri();
        let wrapped = format!("https://tycode.dev/tyde/#{uri}");
        assert!(matches!(
            classify_pairing_offer(&wrapped).await,
            Ok(PairingOffer::ManagedService { .. })
        ));
    }

    /// A managed offer whose embedded protocol version mismatches this build is
    /// rejected (so this bundle never proceeds) and dispatches the loader
    /// self-heal reboot event.
    #[wasm_bindgen_test]
    async fn classify_managed_protocol_mismatch_rejects_and_requests_repair() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let window = web_sys::window().expect("window");
        let fired = Rc::new(RefCell::new(false));
        let fired_cb = fired.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
            *fired_cb.borrow_mut() = true;
        });
        window
            .add_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("add listener");

        let uri = tests_support::mismatched_protocol_managed_uri();
        assert!(classify_pairing_offer(&uri).await.is_err());

        window
            .remove_event_listener_with_callback("tyde:repair-needed", cb.as_ref().unchecked_ref())
            .expect("remove listener");
        assert!(
            *fired.borrow(),
            "a managed protocol mismatch must request a loader reboot",
        );
    }
}

pub(crate) fn reserve_recovered_submission_ids(next: u64) {
    connection::manager().reserve_recovered_submission_ids(next);
    #[cfg(all(feature = "ui-fixtures", debug_assertions))]
    if crate::fixtures::is_requested() {
        crate::fixtures::reserve_recovered_submission_ids(next);
    }
}

pub(crate) fn reserve_unsent_submission_id(minimum: u64) -> super::LocalSubmissionId {
    connection::manager().reserve_unsent_submission_id(minimum)
}
