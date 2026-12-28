use settings_model::HostBootstrapPayload;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use protocol::{
    AgentBootstrapEvent, AgentBootstrapPayload, AgentId, AgentStartPayload, BackendKind, ChatEvent,
    CustomAgentNotifyPayload, Envelope, ExitPlanModeDecision, FrameKind, NewAgentPayload,
    QueuedMessagesPayload, SendMessagePayload, SendMessageToolResponse, SettingsWriteId,
    SettingsWriteResultPayload, SpawnAgentParams, SpawnAgentPayload, StreamPath,
    ToolExecutionCompletedData, ToolRequest,
};
use tyde_dev_driver::agent_control::AgentControlHandle;

#[allow(dead_code)]
const BUILTIN_TEAM_CUSTOM_AGENT_IDS: &[&str] = &[
    "tyde-team-lead",
    "tyde-code-reviewer",
    "tyde-frontend-engineer",
    "tyde-backend-engineer",
    "tyde-test-qa-engineer",
    "tyde-debugger",
];

#[allow(dead_code)]
pub fn is_builtin_team_custom_agent_notify(env: &Envelope) -> bool {
    if env.kind != FrameKind::CustomAgentNotify {
        return false;
    }
    let payload = env
        .parse_payload::<CustomAgentNotifyPayload>()
        .expect("parse CustomAgentNotifyPayload while checking built-in team custom agent");
    match payload {
        CustomAgentNotifyPayload::Upsert { custom_agent } => {
            BUILTIN_TEAM_CUSTOM_AGENT_IDS.contains(&custom_agent.id.0.as_str())
        }
        CustomAgentNotifyPayload::Delete { .. } => false,
    }
}

/// Frame kinds every connection may see at any time regardless of what it is
/// waiting for. Kept as a slice so strict waits can name it in their
/// `allowed_noise` list; [`is_routine_control_plane_frame`] is the predicate
/// form of the same set (plus built-in-team `CustomAgentNotify` upserts).
#[allow(dead_code)]
pub const ROUTINE_CONTROL_PLANE_KINDS: &[FrameKind] = &[
    FrameKind::AgentLanes,
    FrameKind::ProjectOperation,
    FrameKind::SessionSettings,
    FrameKind::QueuedMessages,
    FrameKind::SessionSchemas,
    FrameKind::LaunchProfileCatalogNotify,
    FrameKind::BackendSetup,
    FrameKind::SelfImprovementNotify,
    FrameKind::AgentBackgroundWorkNotify,
];

#[allow(dead_code)]
pub fn is_routine_control_plane_frame(env: &Envelope) -> bool {
    is_builtin_team_custom_agent_notify(env) || ROUTINE_CONTROL_PLANE_KINDS.contains(&env.kind)
}

#[allow(dead_code)]
pub async fn expect_settings_write_applied(
    client: &mut client::Connection,
    write_id: &SettingsWriteId,
    context: &str,
) -> SettingsWriteResultPayload {
    let result = expect_settings_write_result(client, write_id, context).await;
    assert!(result.applied, "{context}: {:?}", result.field_errors);
    result
}

#[allow(dead_code)]
pub async fn expect_settings_write_result(
    client: &mut client::Connection,
    write_id: &SettingsWriteId,
    context: &str,
) -> SettingsWriteResultPayload {
    next_frame_matching_on(client, context, |env| {
        env.kind == FrameKind::SettingsWriteResult
            && env
                .parse_payload::<SettingsWriteResultPayload>()
                .is_ok_and(|result| result.write_id == *write_id)
    })
    .await
    .parse_payload()
    .expect("parse SettingsWriteResult")
}

/// `allowed_noise` list for a strict wait that tolerates the routine control
/// plane plus the caller's own ambient kinds — the slice form of
/// `if is_routine_control_plane_frame(&env) || matches!(env.kind, ...)`.
#[allow(dead_code)]
pub fn routine_control_plane_noise_plus(extra: &[FrameKind]) -> Vec<FrameKind> {
    ROUTINE_CONTROL_PLANE_KINDS
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .collect()
}

pub fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
        .from_env_lossy();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_test_writer()
        .try_init();
}

// Pause only transport writes; host registration and actor attachment keep running.
struct PausedWriter {
    writer: Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    pause: Arc<AtomicBool>,
    release: tokio::sync::oneshot::Receiver<()>,
    flush: Option<tokio::sync::oneshot::Receiver<()>>,
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    released: bool,
}

impl tokio::io::AsyncWrite for PausedWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if !self.released && self.pause.load(Ordering::Acquire) {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            match std::future::Future::poll(std::pin::Pin::new(&mut self.release), cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(Ok(())) => self.released = true,
                std::task::Poll::Ready(Err(_)) => {
                    return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
                }
            }
        }
        std::pin::Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.released
            && let Some(flush) = &mut self.flush
        {
            std::task::ready!(std::future::Future::poll(std::pin::Pin::new(flush), cx))
                .expect("mobile flush gate dropped");
            self.flush = None;
        }
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

pub struct Fixture {
    tychat_bridge_disabled: bool,
    tychat_api_base: Option<url::Url>,
    pub client: client::Connection,
    #[allow(dead_code)]
    pub bootstrap: HostBootstrapPayload,
    #[allow(dead_code)]
    host: server::HostHandle,
    #[allow(dead_code)]
    session_store_dir: FixtureStore,
    antigravity_conversations_dir: tempfile::TempDir,
}

enum FixtureStore {
    Owned(tempfile::TempDir),
    External(PathBuf),
}

impl FixtureStore {
    fn path(&self) -> &Path {
        match self {
            Self::Owned(directory) => directory.path(),
            Self::External(path) => path,
        }
    }
}

// Every integration binary includes this shared fixture; UDS launch flows use it.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub struct FixtureUds {
    directory: tempfile::TempDir,
    shutdown: tokio_util::sync::CancellationToken,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

#[cfg(target_os = "linux")]
#[allow(dead_code)]
impl FixtureUds {
    pub async fn connect(&self) -> client::Connection {
        self.connect_with_bootstrap().await.0
    }

    pub async fn connect_with_bootstrap(&self) -> (client::Connection, HostBootstrapPayload) {
        let mut client = client::connect_uds(
            self.directory.path().join("host.sock"),
            &client::ClientConfig::current(),
        )
        .await
        .expect("connect real fixture UDS");
        let bootstrap = read_initial_host_bootstrap(&mut client).await;
        (client, bootstrap)
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        self.server
            .await
            .expect("UDS fixture task failed")
            .expect("UDS fixture failed");
    }
}

impl Fixture {
    // Each integration binary includes this shared fixture; only native
    // compatibility qualification supplies an immutable historical executable.
    #[allow(dead_code)]
    pub async fn qualify_literal_server29(evidence: &Path) {
        use sha2::{Digest, Sha256};
        let Some(binary) = std::env::var_os("TYDE_NATIVE_LITERAL_SERVER29") else {
            return;
        };
        let binary = PathBuf::from(binary);
        let expected = "3ec284310502bf47a9804334ebee1d5b24a26532fb7ae0aac9aa631f8df72cf5";
        let actual = format!(
            "{:x}",
            Sha256::digest(
                tokio::fs::read(&binary)
                    .await
                    .expect("literal29 immutable binary")
            )
        );
        assert!(actual == expected, "literal29 executable custody mismatch");
        let stores = tempfile::tempdir().expect("literal29 disposable stores");
        let settings = stores.path().join("settings.json");
        tokio::fs::write(&settings, br#"{"settings":{"enabled_backends":[],"enable_mobile_connections":false,"mobile_direct_hosting_enabled":false}}"#)
            .await.expect("literal29 private disabled settings");
        let log = std::fs::File::create(evidence.join("literal29-host.private.log"))
            .expect("literal29 diagnostic log");
        let mut command = tokio::process::Command::new(&binary);
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("TYDE_")
                && (key.ends_with("_STORE_PATH") || key.ends_with("_STORE_DIR"))
            {
                command.env_remove(name);
            }
        }
        let mut child = command
            .current_dir(stores.path())
            .args(["host", "--stdio"])
            .env("HOME", stores.path())
            .env("XDG_CONFIG_HOME", stores.path().join("config"))
            .env("XDG_CACHE_HOME", stores.path().join("cache"))
            .env(
                "TYDE_SESSION_STORE_PATH",
                stores.path().join("sessions.json"),
            )
            .env(
                "TYDE_PROJECT_STORE_PATH",
                stores.path().join("projects.json"),
            )
            .env("TYDE_SETTINGS_STORE_PATH", &settings)
            .env("TYDE_SKILLS_DIR_PATH", stores.path().join("skills"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .expect("literal29 owned process");
        let stream = tokio::io::join(
            child.stdout.take().expect("literal29 stdout"),
            child.stdin.take().expect("literal29 stdin"),
        );
        let result: Result<(), &'static str> = async {
            let mut client =
                client::connect_owned_process(&client::ClientConfig::current(), stream)
                    .await
                    .map_err(|error| match error {
                        client::HandshakeError::Timeout => {
                            "literal29 unexpected owned-process handshake timeout"
                        }
                        client::HandshakeError::InvalidPayload(_) => {
                            "literal29 Welcome payload invalid"
                        }
                        client::HandshakeError::Frame(_) => {
                            "literal29 handshake frame or EOF error"
                        }
                        _ => "literal29 rejected current production client handshake",
                    })?;
            let host_stream = client
                .outgoing_seq
                .keys()
                .next()
                .cloned()
                .ok_or("literal29 host stream missing")?;
            let frame = client
                .next_event()
                .await
                .map_err(|_| "literal29 protocol validation failed")?
                .ok_or("literal29 closed before HostBootstrap")?;
            if frame.kind != FrameKind::HostBootstrap
                || frame.stream != host_stream
                || frame.seq != 1
            {
                return Err("literal29 bootstrap stream or sequence differs");
            }
            let state: HostBootstrapPayload = frame
                .parse_payload()
                .map_err(|_| "literal29 current typed bootstrap rejected")?;
            if !state.projects.is_empty()
                || !state.agents.is_empty()
                || !state.mobile_access.paired_devices.is_empty()
            {
                return Err("literal29 did not use empty owned stores");
            }
            // Dropping the actual client closes stdin; the owned stdio server
            // performs its ordinary graceful EOF shutdown before we join it.
            Ok(())
        }
        .await;
        let status = child.wait().await.expect("literal29 process joined");
        tokio::fs::write(evidence.join("literal29-wire-compatibility.json"), serde_json::to_vec_pretty(&serde_json::json!({
            "source":"c67383a0b45fddd6e9742466e4d7237fad91c33a", "binary_sha256":actual,
            "custodied_release":"0.9.6-beta.29", "protocol":protocol::PROTOCOL_VERSION,
            "production_client_handshake_bootstrap":result.is_ok(), "bootstrap_stream_and_seq_validated":result.is_ok(),
            "handshake_error":result.as_ref().err(),
            "process_joined":true, "exit_success":status.success(), "private_empty_stores":true,
            "agents_spawned":0, "live_producer_mutated":false,
            "limit":"Literal packaged server and current production protocol client only; not native paired discovery, literal old full-client rendering, physical TestFlight or raster proof."
        })).expect("literal29 safe receipt encoding")).await.expect("literal29 safe receipt");
        assert!(
            result.is_ok(),
            "{}",
            result.err().unwrap_or("literal29 boundary failed")
        );
        assert!(
            status.success(),
            "literal29 owned process failed to shut down cleanly"
        );
    }
}

impl Fixture {
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    pub async fn serve_uds(&self) -> FixtureUds {
        let directory = tempfile::Builder::new()
            .prefix("tyde-uds-")
            .tempdir_in("/tmp")
            .expect("create short fixture socket directory");
        let listener = server::bind_uds(directory.path().join("host.sock"))
            .await
            .expect("bind fixture UDS");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = tokio::spawn(server::serve_uds(
            listener,
            server::ServerConfig::current(),
            self.host.clone(),
            shutdown.clone(),
        ));
        FixtureUds {
            directory,
            shutdown,
            server,
        }
    }

    // Every integration binary compiles this fixture; only Tychat flows use these hooks.
    #[allow(dead_code)]
    pub fn tychat_host(&self) -> server::HostHandle {
        self.host.clone()
    }

    // Shared fixture hook, unused in integration binaries outside the Tychat flows.
    #[allow(dead_code)]
    pub fn tychat_secret_path(&self) -> PathBuf {
        self.session_store_dir.path().join("tychat-secrets.json")
    }

    // The shared fixture is compiled by every integration binary; only Dots uses this credential path.
    #[allow(dead_code)]
    pub fn dots_secret_path(&self) -> PathBuf {
        self.session_store_dir.path().join("dots-host-secrets.json")
    }

    // Each integration binary compiles this shared fixture, but only project flows use scan hooks.
    #[allow(dead_code)]
    pub fn on_project_scan(
        &self,
        path: PathBuf,
        point: server::ScanPoint,
        action: impl FnOnce() + Send + 'static,
    ) -> server::InstalledScanHook {
        server::InstalledScanHook::install(path, point, Box::new(action))
    }

    #[allow(dead_code)]
    pub async fn new() -> Self {
        Self::new_with_runtime_config(server::HostRuntimeConfig::default()).await
    }

    /// Like [`Fixture::new`] but actually probes the real backend CLIs
    /// (`<cli> --version`, codex model discovery, etc.). Spawning real
    /// subprocesses costs several seconds per fixture, so only the handful of
    /// tests asserting on backend-setup *contents* should use this with the
    /// exact enabled backends they exercise — everyone else gets the fast stub
    /// via `new`/`new_with_runtime_config`.
    #[allow(dead_code)]
    pub async fn new_with_real_backend_probe_for_enabled_backends(
        enabled_backends: Vec<BackendKind>,
    ) -> Self {
        Self::new_with_runtime_config_inner(
            server::HostRuntimeConfig::default(),
            false,
            Some(enabled_backends),
            true,
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn new_with_runtime_config_and_real_backend_probe_for_enabled_backends(
        runtime_config: server::HostRuntimeConfig,
        enabled_backends: Vec<BackendKind>,
    ) -> Self {
        Self::new_with_runtime_config_inner(runtime_config, false, Some(enabled_backends), true)
            .await
    }

    #[allow(dead_code)]
    pub async fn new_with_real_tycode_backend() -> Self {
        Self::new_with_runtime_config_inner(
            server::HostRuntimeConfig::default(),
            false,
            Some(vec![BackendKind::Claude]),
            false,
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn new_with_real_backend_and_settings_file(
        backend_kind: BackendKind,
        settings: &str,
    ) -> Self {
        Self::new_with_store_files_inner(
            server::HostRuntimeConfig::default(),
            false,
            Some(vec![backend_kind]),
            false,
            None,
            Some(settings),
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn new_with_test_backend(backend_kind: BackendKind) -> Self {
        Self::new_with_runtime_config_inner(
            server::HostRuntimeConfig::default(),
            true,
            Some(vec![backend_kind]),
            false,
        )
        .await
    }

    // Shared fixture is compiled separately for each integration test binary.
    #[allow(dead_code)]
    pub async fn new_with_mock_backend_for_enabled_backends(
        enabled_backends: Vec<BackendKind>,
    ) -> Self {
        Self::new_with_runtime_config_inner(
            server::HostRuntimeConfig::default(),
            true,
            Some(enabled_backends),
            true,
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn new_with_runtime_config(runtime_config: server::HostRuntimeConfig) -> Self {
        Self::new_with_runtime_config_inner(runtime_config, true, None, true).await
    }

    async fn new_with_runtime_config_inner(
        runtime_config: server::HostRuntimeConfig,
        skip_real_backend_probe: bool,
        enabled_backends: Option<Vec<BackendKind>>,
        use_mock_backend: bool,
    ) -> Self {
        Self::new_with_store_files_inner(
            runtime_config,
            skip_real_backend_probe,
            enabled_backends,
            use_mock_backend,
            None,
            None,
        )
        .await
    }

    // Each integration test binary compiles this shared fixture independently.
    #[allow(dead_code)]
    pub async fn new_with_store_files(sessions: &str, projects: &str) -> Self {
        Self::new_with_store_files_inner(
            server::HostRuntimeConfig::default(),
            true,
            None,
            true,
            Some((sessions, projects, None)),
            None,
        )
        .await
    }

    // Shared fixture is compiled separately for each integration test binary.
    #[allow(dead_code)]
    pub async fn new_with_session_import(sessions: &str, tasks: &str) -> Self {
        Self::new_with_store_files_inner(
            server::HostRuntimeConfig::default(),
            true,
            None,
            true,
            Some((sessions, r#"{"version":2,"records":{}}"#, Some(tasks))),
            None,
        )
        .await
    }

    // Shared fixture is compiled separately for each integration test binary.
    #[allow(dead_code)]
    pub fn on_next_session_commit(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) -> server::store::session::commit_hooks::InstalledHook {
        server::store::session::commit_hooks::InstalledHook::install(
            server::store::session::SessionStore::database_path(&self.session_store_path()),
            Box::new(move || {
                hook();
                Ok(())
            }),
        )
    }

    // Shared fixture is compiled per integration binary. Replacement recovery
    // can commit independently while the old close is held.
    #[allow(dead_code)]
    pub fn fail_restoration_withdrawal(
        &self,
        session: &protocol::SessionId,
    ) -> server::store::session::commit_hooks::InstalledHook {
        server::store::session::commit_hooks::InstalledHook::install_restoration_withdrawal(
            server::store::session::SessionStore::database_path(&self.session_store_path()),
            session.clone(),
            Box::new(|| Err("injected session commit failure".to_owned())),
        )
    }

    /// Fails the next session-store commit that writes a record, as a full
    /// disk or I/O error would.
    // Shared fixture is compiled separately for each integration test binary.
    #[allow(dead_code)]
    pub fn fail_next_session_commit(&self) -> server::store::session::commit_hooks::InstalledHook {
        server::store::session::commit_hooks::InstalledHook::install(
            server::store::session::SessionStore::database_path(&self.session_store_path()),
            Box::new(|| Err("injected session commit failure".to_owned())),
        )
    }

    // Each integration binary compiles this shared fixture independently.
    #[allow(dead_code)]
    pub async fn new_with_settings_file(settings: &str) -> Self {
        Self::new_with_store_files_inner(
            server::HostRuntimeConfig::default(),
            true,
            None,
            true,
            None,
            Some(settings),
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn new_with_runtime_config_and_settings_file(
        runtime_config: server::HostRuntimeConfig,
        settings: &str,
    ) -> Self {
        Self::new_with_store_files_inner(runtime_config, true, None, true, None, Some(settings))
            .await
    }

    async fn new_with_store_files_inner(
        runtime_config: server::HostRuntimeConfig,
        skip_real_backend_probe: bool,
        enabled_backends: Option<Vec<BackendKind>>,
        use_mock_backend: bool,
        store_files: Option<(&str, &str, Option<&str>)>,
        settings_file: Option<&str>,
    ) -> Self {
        Self::new_at_store(
            runtime_config,
            skip_real_backend_probe,
            enabled_backends,
            use_mock_backend,
            store_files,
            settings_file,
            FixtureStore::Owned(tempfile::tempdir().expect("create session tempdir")),
        )
        .await
    }

    // The upgrade driver owns this directory across two real server processes.
    #[allow(dead_code)]
    pub async fn new_at_existing_store(path: PathBuf) -> Self {
        Self::new_at_existing_store_with_runtime_config(path, server::HostRuntimeConfig::default())
            .await
    }

    // Shared fixture compiles per integration binary; only the upgrade flow uses this.
    #[allow(dead_code)]
    pub async fn new_at_existing_store_with_runtime_config(
        path: PathBuf,
        config: server::HostRuntimeConfig,
    ) -> Self {
        Self::new_at_store(
            config,
            true,
            None,
            true,
            None,
            None,
            FixtureStore::External(path),
        )
        .await
    }

    async fn new_at_store(
        mut runtime_config: server::HostRuntimeConfig,
        skip_real_backend_probe: bool,
        enabled_backends: Option<Vec<BackendKind>>,
        use_mock_backend: bool,
        store_files: Option<(&str, &str, Option<&str>)>,
        settings_file: Option<&str>,
        session_store_dir: FixtureStore,
    ) -> Self {
        init_tracing();

        // Real backend probing spawns `<cli> --version` for every backend and
        // runs codex model discovery (a network RPC) on every host spawn —
        // several seconds each, paid once per fixture. The default test
        // fixture skips it so the suite stays fast; tests that assert on probe
        // output opt back in via `new_with_real_backend_probe`.
        runtime_config.skip_real_backend_probe = skip_real_backend_probe;

        let antigravity_conversations_dir =
            tempfile::tempdir().expect("create Antigravity conversations tempdir");
        runtime_config.backend_storage_roots.insert(
            BackendKind::Antigravity,
            antigravity_conversations_dir.path().to_path_buf(),
        );
        let session_path = session_store_dir.path().join("sessions.json");
        let project_path = session_store_dir.path().join("projects.json");
        let settings_path = session_store_dir.path().join("settings.json");
        if let Some((sessions, projects, tasks)) = store_files {
            if let Some(tasks) = tasks {
                std::fs::write(session_path.with_extension("task-lists.json"), tasks)
                    .expect("seed session task lists");
            }
            std::fs::write(&session_path, sessions).expect("seed sessions.json");
            std::fs::write(&project_path, projects).expect("seed projects.json");
        }
        if let Some(settings) = settings_file {
            std::fs::write(&settings_path, settings).expect("seed settings.json");
        }
        if let Some(enabled_backends) = enabled_backends {
            let store = server::store::settings::HostSettingsStore::load(settings_path.clone())
                .expect("load fixture settings store");
            let mut settings = store.get().expect("read fixture settings store");
            settings.enabled_backends = enabled_backends;
            store
                .replace(settings)
                .expect("seed fixture enabled backends");
        }
        let tychat_bridge_disabled = runtime_config.tychat_bridge_disabled;
        let tychat_api_base = runtime_config.tychat_api_base.clone();
        let host = if use_mock_backend {
            server::spawn_host_with_mock_backend_and_runtime_config(
                session_path,
                project_path,
                settings_path,
                runtime_config,
            )
        } else {
            server::spawn_host_with_store_paths_and_runtime_config(
                session_path,
                project_path,
                settings_path,
                runtime_config,
            )
        }
        .expect("initialize fixture host");
        let (client, bootstrap) = connect_client_with_bootstrap(host.clone()).await;

        Self {
            tychat_bridge_disabled,
            tychat_api_base,
            client,
            bootstrap,
            host,
            session_store_dir,
            antigravity_conversations_dir,
        }
    }

    #[allow(dead_code)]
    pub fn recovery_wire(
        &self,
        registry: server::recovery::Registry,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
        let (wire, relay, _) = self.recovery_wire_controlled(registry);
        (wire, relay)
    }

    #[allow(dead_code)]
    pub fn recovery_wire_controlled(
        &self,
        registry: server::recovery::Registry,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<()>,
        tokio::sync::watch::Sender<bool>,
    ) {
        self.recovery_wire_with_writer(registry, |writer| writer)
    }

    #[allow(dead_code)]
    pub fn recovery_wire_with_writer<W: tokio::io::AsyncWrite + Unpin + Send + 'static>(
        &self,
        registry: server::recovery::Registry,
        wrap: impl FnOnce(tokio::io::WriteHalf<tokio::io::DuplexStream>) -> W + Send + 'static,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<()>,
        tokio::sync::watch::Sender<bool>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, uplink) = tokio::io::duplex(8192);
        let (downlink, server) = tokio::io::duplex(8192);
        let (control, mut gate) = tokio::sync::watch::channel(true);
        let relay = tokio::spawn(async move {
            let (mut from_client, mut to_client) = tokio::io::split(uplink);
            let (mut from_server, mut to_server) = tokio::io::split(downlink);
            let downstream = async {
                let mut bytes = [0; 4096];
                loop {
                    let n = from_server.read(&mut bytes).await?;
                    if n == 0 {
                        return Ok::<_, std::io::Error>(());
                    }
                    while !*gate.borrow_and_update() {
                        gate.changed().await.map_err(std::io::Error::other)?;
                    }
                    to_client.write_all(&bytes[..n]).await?;
                }
            };
            tokio::select! {
                _ = tokio::io::copy(&mut from_client, &mut to_server) => {},
                _ = downstream => {},
            }
        });
        let host = self.host.clone();
        tokio::spawn(async move {
            let (reader, writer) = tokio::io::split(server);
            let writer = wrap(writer);
            if let Some(logical) = registry
                .accept(reader, writer)
                .await
                .expect("recovery handshake")
            {
                let connection = server::accept(&server::ServerConfig::current(), logical)
                    .await
                    .expect("logical handshake");
                let _ = server::run_connection(connection, host).await;
            }
        });
        (client, relay, control)
    }

    #[allow(dead_code)]
    pub async fn connect(&self) -> client::Connection {
        connect_client(self.host.clone()).await
    }

    #[allow(dead_code)]
    pub async fn reconnect(&mut self) {
        self.client = connect_client(self.host.clone()).await;
    }

    // Shared fixture compiled into every sim binary; only lifecycle flows pause output.
    #[allow(dead_code)]
    pub async fn connect_with_paused_output(
        &self,
    ) -> (client::Connection, tokio::sync::oneshot::Sender<()>) {
        let (client, release, _) = self.connect_with_paused_output_observing_replay().await;
        (client, release)
    }

    #[allow(dead_code)]
    pub async fn connect_with_paused_output_observing_replay(
        &self,
    ) -> (
        client::Connection,
        tokio::sync::oneshot::Sender<()>,
        server::ReplayAdmissionProbe,
    ) {
        let (observation, observed) = tokio::sync::oneshot::channel();
        let (client_stream, server_stream) = tokio::io::duplex(8192);
        let (release, released) = tokio::sync::oneshot::channel();
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let host = self.host.clone();
        tokio::spawn(async move {
            let mut connection = server::accept(&server::ServerConfig::current(), server_stream)
                .await
                .expect("paused connection handshake");
            connection.writer = Box::new(PausedWriter {
                writer: connection.writer,
                pause: Arc::new(AtomicBool::new(true)),
                release: released,
                flush: None,
                entered: Some(entered),
                released: false,
            });
            if server::run_connection_observing_replay(connection, host, observation)
                .await
                .is_err()
            {
                eprintln!("Paused connection ended with a protocol error");
            }
        });
        let client = client::connect(&client::ClientConfig::current(), client_stream)
            .await
            .expect("paused client handshake");
        blocked.await.expect("paused writer must remain alive");
        (
            client,
            release,
            observed.await.expect("observe production replay"),
        )
    }

    #[allow(dead_code)]
    pub async fn connect_with_bootstrap(&self) -> (client::Connection, HostBootstrapPayload) {
        connect_client_with_bootstrap(self.host.clone()).await
    }

    /// Connect the way a desktop does, identifying its installation.
    #[allow(dead_code)]
    pub async fn connect_as_device(
        &self,
        id: &str,
        name: &str,
    ) -> (client::Connection, HostBootstrapPayload) {
        let config = client::ClientConfig {
            device: Some(protocol::ClientDevice {
                id: protocol::ClientDeviceId(id.to_owned()),
                name: name.to_owned(),
            }),
            ..client::ClientConfig::current()
        };
        let mut client = connect_owned_raw_client(self.host.clone(), &config).await.0;
        let bootstrap = read_initial_host_bootstrap(&mut client).await;
        (client, bootstrap)
    }

    // Accounting assertions consume the background worker's real protocol
    // updates; ordinary connection/inventory helpers must never wait for them.
    #[allow(dead_code)]
    pub async fn task_usage_snapshot(&self) -> Vec<protocol::TaskTokenUsagePayload> {
        let (mut client, bootstrap) = self.connect_with_bootstrap().await;
        let mut usages = bootstrap
            .task_token_usages
            .into_iter()
            .map(|usage| (usage.root_agent_id.clone(), usage))
            .collect::<HashMap<_, _>>();
        self.host.synchronize_task_usage_refresh_for_test().await;
        // HeartbeatAck is Control and can overtake TaskTokenUsage. A distinct
        // SessionList view is ordered on the same Chat lane as accounting.
        client
            .list_sessions(protocol::ListSessionsPayload {
                scope: Some(protocol::SessionListScope::RootSessions),
                limit: Some(1),
                ..Default::default()
            })
            .await
            .expect("send accounting publication fence");
        loop {
            let next = client.next_event();
            tokio::pin!(next);
            let frame = loop {
                tokio::select! {
                    biased;
                    result = &mut next => break result.expect("read accounting publication")
                        .expect("accounting connection stays open"),
                    _ = tokio::task::yield_now() => {},
                }
            };
            if frame.kind == FrameKind::TaskTokenUsage {
                let usage: protocol::TaskTokenUsagePayload =
                    frame.parse_payload().expect("typed task accounting update");
                usages.insert(usage.root_agent_id.clone(), usage);
            } else if frame.kind == FrameKind::SessionList {
                let fence: protocol::SessionListPayload =
                    frame.parse_payload().expect("accounting fence");
                if fence.page.scope == protocol::SessionListScope::RootSessions
                    && fence.page.limit == Some(1)
                {
                    break;
                }
            }
        }
        usages.into_values().collect()
    }

    #[allow(dead_code)]
    pub async fn connect_cancellable(&self) -> (client::Connection, tokio::task::JoinHandle<()>) {
        let (mut client, task) =
            connect_owned_raw_client(self.host.clone(), &client::ClientConfig::current()).await;
        read_initial_host_bootstrap(&mut client).await;
        (client, task)
    }

    #[allow(dead_code)]
    pub async fn connect_agent_control(&self) -> AgentControlHandle {
        let client = connect_raw_client(self.host.clone()).await;
        AgentControlHandle::from_connection(client)
            .await
            .expect("agent-control connection should bootstrap")
    }

    // Every integration binary compiles the fixture; review startup uses this boundary.
    #[allow(dead_code)]
    pub async fn connect_fresh_host_from_sync_thread(
        &self,
    ) -> (client::Connection, server::HostHandle) {
        let session_path = self.session_store_path();
        let project_path = self.project_store_path();
        let settings_path = self.settings_store_path();
        let config = self.fresh_host_runtime_config();
        let (reply, response) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("tyde-sync-host-init".to_owned())
            .spawn(move || {
                let _ = reply.send(server::spawn_host_with_mock_backend_and_runtime_config(
                    session_path,
                    project_path,
                    settings_path,
                    config,
                ));
            })
            .expect("spawn synchronous host initialization thread");
        let host = response
            .await
            .expect("synchronous host initialization reply")
            .expect("initialize host outside Tokio with persisted projects");
        let (client, _) = connect_client_with_bootstrap(host.clone()).await;
        (client, host)
    }

    #[allow(dead_code)]
    pub async fn connect_fresh_host(&self) -> client::Connection {
        let host = server::spawn_host_with_mock_backend_and_runtime_config(
            self.session_store_path(),
            self.project_store_path(),
            self.settings_store_path(),
            self.fresh_host_runtime_config(),
        )
        .expect("initialize fresh host with existing stores");
        connect_client(host).await
    }

    #[allow(dead_code)]
    pub async fn connect_fresh_host_with_bootstrap(
        &self,
    ) -> (client::Connection, HostBootstrapPayload) {
        let host = server::spawn_host_with_mock_backend_and_runtime_config(
            self.session_store_path(),
            self.project_store_path(),
            self.settings_store_path(),
            self.fresh_host_runtime_config(),
        )
        .expect("initialize fresh host with existing stores");
        connect_client_with_bootstrap(host).await
    }

    /// Replaces the host the way a killed app is relaunched: the old host's
    /// agents are never closed, so nothing they left open is terminalized.
    #[allow(dead_code)]
    pub async fn relaunch_host_after_kill(&mut self) -> HostBootstrapPayload {
        self.relaunch_host_after_kill_with_runtime_config(|_| {})
            .await
    }

    #[allow(dead_code)]
    pub async fn relaunch_host_after_kill_with_runtime_config(
        &mut self,
        configure: impl FnOnce(&mut server::HostRuntimeConfig),
    ) -> HostBootstrapPayload {
        self.host.hard_stop_for_conformance().await;
        let mut runtime_config = self.fresh_host_runtime_config();
        configure(&mut runtime_config);
        let host = server::spawn_host_with_mock_backend_and_runtime_config(
            self.session_store_path(),
            self.project_store_path(),
            self.settings_store_path(),
            runtime_config,
        )
        .expect("initialize relaunched host with existing stores");
        let (client, bootstrap) = connect_client_with_bootstrap(host.clone()).await;
        self.host = host;
        self.client = client;
        self.bootstrap = bootstrap.clone();
        bootstrap
    }

    #[allow(dead_code)]
    pub async fn restart_host(&mut self) -> HostBootstrapPayload {
        self.restart_host_with_runtime_config(|_| {}).await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn restored_agents(
        &mut self,
        bootstrap: &HostBootstrapPayload,
        sessions: &[protocol::SessionId],
    ) -> std::collections::HashMap<protocol::SessionId, NewAgentPayload> {
        let mut agents = bootstrap
            .agents
            .iter()
            .filter_map(|agent| {
                agent
                    .session_id
                    .as_ref()
                    .filter(|session| sessions.contains(session))
                    .map(|session| (session.clone(), agent.clone()))
            })
            .collect::<std::collections::HashMap<_, _>>();
        let mut bootstraps = std::collections::HashSet::new();
        while agents.len() != sessions.len()
            || !agents
                .values()
                .all(|agent| bootstraps.contains(&agent.instance_stream))
        {
            let env = next_frame_matching_on(&mut self.client, "restored agent bootstrap", |env| {
                matches!(
                    env.kind,
                    FrameKind::NewAgent | FrameKind::AgentBootstrap | FrameKind::AgentError
                )
            })
            .await;
            match env.kind {
                FrameKind::NewAgent => {
                    let agent: NewAgentPayload = env.parse_payload().expect("restored descriptor");
                    if let Some(session) = agent.session_id.as_ref()
                        && sessions.contains(session)
                    {
                        agents.insert(session.clone(), agent);
                    }
                }
                FrameKind::AgentBootstrap => {
                    let payload: protocol::AgentBootstrapPayload =
                        env.parse_payload().expect("restored bootstrap");
                    assert!(
                        payload.events.iter().any(|event| matches!(
                            event,
                            protocol::AgentBootstrapEvent::AgentStart(_)
                        )),
                        "restored bootstrap must include its initialized agent"
                    );
                    bootstraps.insert(env.stream);
                }
                FrameKind::AgentError => {
                    let error: protocol::AgentErrorPayload =
                        env.parse_payload().expect("restoration error");
                    assert!(
                        !error.fatal,
                        "restoration failed with code {:?}",
                        error.code
                    );
                }
                _ => unreachable!("filtered restoration event"),
            }
        }
        agents
    }

    /// Restarts like [`Fixture::restart_host`], adjusting the replacement
    /// host's runtime configuration first.
    #[allow(dead_code)]
    pub async fn restart_host_with_runtime_config(
        &mut self,
        configure: impl FnOnce(&mut server::HostRuntimeConfig),
    ) -> HostBootstrapPayload {
        self.restart_host_with_runtime_config_before_connect(configure, async {})
            .await
    }

    // Shared fixture is compiled by binaries that do not hold restoration.
    #[allow(dead_code)]
    pub async fn restart_host_with_runtime_config_before_connect(
        &mut self,
        configure: impl FnOnce(&mut server::HostRuntimeConfig),
        before_connect: impl std::future::Future<Output = ()>,
    ) -> HostBootstrapPayload {
        self.restart_host_without_client(configure).await;
        before_connect.await;
        let (client, bootstrap) = connect_client_with_bootstrap(self.host.clone()).await;
        eprintln!(
            "Fixture restart replacement bootstrapped; agent_count={} swarm_count={}",
            bootstrap.agents.len(),
            bootstrap.swarms.len()
        );
        self.client = client;
        self.bootstrap = bootstrap.clone();
        bootstrap
    }

    #[allow(dead_code)]
    pub async fn restart_host_without_client(
        &mut self,
        configure: impl FnOnce(&mut server::HostRuntimeConfig),
    ) {
        let prior_agent_count = self.host.agent_ids().await.len();
        eprintln!("Fixture restart shutdown begin; prior_agent_count={prior_agent_count}");
        self.host
            .shutdown_for_restart()
            .await
            .expect("restart must preserve required accounting");
        eprintln!(
            "Fixture restart retired old-host agents before replacement; prior_agent_count={prior_agent_count}"
        );
        let mut runtime_config = self.fresh_host_runtime_config();
        configure(&mut runtime_config);
        let host = server::spawn_host_with_mock_backend_and_runtime_config(
            self.session_store_path(),
            self.project_store_path(),
            self.settings_store_path(),
            runtime_config,
        )
        .expect("initialize restarted host with existing stores");
        eprintln!("Fixture restart replacement constructed; awaiting real protocol bootstrap");
        self.host = host;
    }

    #[allow(dead_code)]
    pub async fn agent_ids(&self) -> Vec<AgentId> {
        self.host.agent_ids().await
    }

    #[allow(dead_code)]
    pub async fn agent_session_ids(&self) -> Vec<protocol::SessionId> {
        self.host.live_agent_session_ids().await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub fn read_persisted_sessions(&self) -> Vec<server::store::session::SessionRecord> {
        server::store::session::SessionStore::load(self.session_store_path())
            .unwrap_or_else(|_| panic!("cannot open actual persisted session database"))
            .list()
            .unwrap_or_else(|_| panic!("cannot read actual persisted session records"))
    }

    #[allow(dead_code)]
    pub async fn install_agent_name_test_gate(&self) -> server::InstalledAgentNameGate {
        self.host.install_agent_name_test_gate().await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn install_swarm_admission_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host.install_swarm_admission_test_gate().await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn install_swarm_conversion_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host.install_swarm_conversion_test_gate().await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn install_swarm_startup_reservation_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host
            .install_swarm_startup_reservation_test_gate()
            .await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn install_swarm_session_persistence_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host
            .install_swarm_session_persistence_test_gate()
            .await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn fail_next_swarm_directory_sync(&self) {
        assert!(
            self.host
                .fail_next_swarm_directory_sync_for_test()
                .await
                .is_ok(),
            "install post-rename directory-sync failure on the real swarm store"
        );
    }

    #[allow(dead_code)]
    pub async fn fail_next_swarm_completion(&self) {
        assert!(
            self.host
                .fail_next_swarm_completion_for_test()
                .await
                .is_ok(),
            "install a write failure for the next swarm round completion"
        );
    }

    #[allow(dead_code)]
    pub fn install_restart_stop_test_gate(&self) -> server::InstalledSpawnOperationTestGate {
        self.host.install_restart_stop_test_gate()
    }

    #[allow(dead_code)]
    pub fn install_spawn_operation_completion_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host.install_spawn_operation_completion_test_gate()
    }

    #[allow(dead_code)]
    pub fn install_spawn_operation_drain_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host.install_spawn_operation_drain_test_gate()
    }

    #[allow(dead_code)]
    pub fn install_spawn_operation_publication_test_gate(
        &self,
    ) -> server::InstalledSpawnOperationTestGate {
        self.host.install_spawn_operation_publication_test_gate()
    }

    // Shared by every sim binary; only the adapter flow needs a TCP endpoint.
    #[allow(dead_code)]
    pub async fn listen_tcp(
        &self,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        let host = self.host.clone();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.expect("accept fixture client");
                        let host = host.clone();
                        connections.spawn(async move {
                            let connection = server::accept(&server::ServerConfig::current(), socket)
                                .await.expect("fixture handshake");
                            // An exact-version probe intentionally closes after Welcome.
                            let _ = server::run_connection(connection, host).await;
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        (address, stop, task)
    }

    // Each integration binary compiles this shared fixture independently.
    #[allow(dead_code)]
    #[cfg(unix)]
    pub async fn listen_uds(
        &self,
        path: &Path,
    ) -> (
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let listener = server::bind_uds(path)
            .await
            .expect("bind production UDS fixture");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("private fixture socket");
        let stop = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(server::serve_uds(
            listener,
            server::ServerConfig::current(),
            self.host.clone(),
            stop.clone(),
        ));
        (stop, task)
    }

    #[allow(dead_code)]
    pub fn host_for_test(&self) -> server::HostHandle {
        self.host.clone()
    }

    #[allow(dead_code)]
    pub fn spawn_operation_limits_for_test(&self) -> (usize, usize) {
        self.host.spawn_operation_limits_for_test()
    }

    #[allow(dead_code)]
    pub async fn shutdown_spawn_operations(&self) {
        self.host.shutdown_spawn_operations().await;
    }

    #[allow(dead_code)]
    pub async fn agent_control_http_url(&self) -> String {
        self.host.agent_control_mcp_url().await
    }

    #[allow(dead_code)]
    pub async fn agent_control_caller(&self, agent_id: &AgentId) -> server::AgentControlMcpCaller {
        self.host
            .agent_control_mcp_caller(agent_id)
            .await
            .expect("active agent should receive agent-control credentials")
    }

    #[allow(dead_code)]
    pub fn install_workbench_remove_test_hook(&self) -> server::InstalledWorkbenchRemoveHook {
        self.host.install_workbench_remove_test_hook()
    }

    #[allow(dead_code)]
    pub async fn config_mcp_http_url(&self) -> String {
        self.host.config_mcp_url_for_test().await
    }

    #[allow(dead_code)]
    pub async fn review_mcp_http_url(&self) -> String {
        self.host.review_mcp_url().await
    }

    #[allow(dead_code)]
    pub async fn workflow_mcp_http_url(&self) -> String {
        self.host.workflow_mcp_url().await
    }

    pub fn session_store_path(&self) -> PathBuf {
        self.session_store_dir.path().join("sessions.json")
    }

    // Shared fixture is compiled separately for each integration test binary.
    #[allow(dead_code)]
    pub fn swarm_store_path(&self) -> PathBuf {
        self.session_store_dir.path().join("agent_swarms.json")
    }

    fn project_store_path(&self) -> PathBuf {
        self.session_store_dir.path().join("projects.json")
    }

    pub(crate) fn settings_store_path(&self) -> PathBuf {
        self.session_store_dir.path().join("settings.json")
    }

    fn fresh_host_runtime_config(&self) -> server::HostRuntimeConfig {
        server::HostRuntimeConfig {
            tychat_bridge_disabled: self.tychat_bridge_disabled,
            tychat_api_base: self.tychat_api_base.clone(),
            backend_storage_roots: [(
                BackendKind::Antigravity,
                self.antigravity_conversations_dir.path().to_path_buf(),
            )]
            .into_iter()
            .collect(),
            skip_real_backend_probe: true,
            ..server::HostRuntimeConfig::default()
        }
    }

    #[allow(dead_code)]
    pub fn store_dir(&self) -> &Path {
        self.session_store_dir.path()
    }

    #[allow(dead_code)]
    pub fn antigravity_conversations_dir(&self) -> &Path {
        self.antigravity_conversations_dir.path()
    }
}

// Each sim binary compiles its own copy of the shared fixture.
#[allow(dead_code)]
pub async fn record_claude_quota(fixture: &Fixture, used: u8) {
    use protocol::{
        BackendCapacityState, CapacityBucket, CapacityBucketId, CapacityCoverage, CapacityMeasure,
        CapacityReport, CapacityReset, CapacityScope, CapacitySource, CapacityWindow,
        ClaudeLimitType, ValueProvenance,
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("wall clock")
        .as_millis() as u64;
    fixture
        .host_for_test()
        .record_backend_capacity_for_test(
            BackendKind::Claude,
            BackendCapacityState::Known {
                report: CapacityReport {
                    retired_buckets: Vec::new(),
                    source: CapacitySource::ClaudeControlUsage,
                    observed_at_ms: None,
                    plan: None,
                    buckets: vec![CapacityBucket {
                        id: CapacityBucketId::Claude {
                            limit: ClaudeLimitType::FiveHour,
                        },
                        label: "Five hour".to_owned(),
                        measure: CapacityMeasure::UsedPercent {
                            used_percent: used,
                            remaining_percent: 100 - used,
                            provenance: ValueProvenance {
                                vendor_reported: true,
                            },
                        },
                        scope: CapacityScope::Account,
                        window: CapacityWindow::Rolling {
                            duration_minutes: 5 * 60,
                        },
                        reset: CapacityReset::At {
                            at_ms: now_ms + 5 * 60 * 60 * 1000,
                        },
                        status: None,
                    }],
                    coverage: CapacityCoverage::AllVendorBuckets,
                },
            },
        )
        .await;
}

pub struct TestAgent {
    pub stream: StreamPath,
    #[allow(dead_code)]
    pub new_agent: NewAgentPayload,
}

pub struct Turn {
    pub frames: Vec<Envelope>,
}

impl Turn {
    #[allow(dead_code)]
    pub fn chat_events(&self) -> Vec<ChatEvent> {
        self.frames
            .iter()
            .filter(|env| env.kind == FrameKind::ChatEvent)
            .map(|env| env.parse_payload().expect("parse ChatEvent"))
            .collect()
    }

    #[allow(dead_code)]
    pub fn queued_message_snapshots(&self) -> Vec<QueuedMessagesPayload> {
        self.frames
            .iter()
            .filter(|env| env.kind == FrameKind::QueuedMessages)
            .map(|env| env.parse_payload().expect("parse QueuedMessagesPayload"))
            .collect()
    }

    #[allow(dead_code)]
    pub fn saw_queue_drained(&self) -> bool {
        self.queued_message_snapshots()
            .iter()
            .any(|snapshot| snapshot.messages.is_empty())
    }

    #[allow(dead_code)]
    pub fn assert_stream_end_contains(&self, needle: &str) {
        assert!(
            self.chat_events().iter().any(|event| matches!(
                event,
                ChatEvent::StreamEnd(end) if end.message.content.contains(needle)
            )),
            "no StreamEnd containing {needle:?} in turn; events: {:?}",
            self.chat_events()
        );
    }

    #[allow(dead_code)]
    pub fn assert_tool_completed(&self, tool_call_id: &str) {
        let events = self.chat_events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                ChatEvent::ToolExecutionCompleted(completion)
                    if completion.tool_call_id == tool_call_id
                        && tool_completion_succeeded(completion)
            )),
            "no successful ToolExecutionCompleted for {tool_call_id:?} in turn; events: {:?}",
            events
        );
    }
}

#[allow(dead_code)]
pub async fn next_frame_matching_on(
    client: &mut client::Connection,
    context: &str,
    mut matches: impl FnMut(&Envelope) -> bool,
) -> Envelope {
    loop {
        let env = match client.next_event().await {
            Ok(Some(env)) => env,
            Ok(None) => panic!("connection closed waiting for {context}"),
            Err(err) => panic!("next_event failed waiting for {context}: {err:?}"),
        };
        if matches(&env) {
            return env;
        }
        if env.kind == FrameKind::CustomAgentNotify {
            let _ = is_builtin_team_custom_agent_notify(&env);
        }
        if matches!(context, "NewAgent" | "AgentStart") && env.kind == FrameKind::ChatEvent {
            eprintln!(
                "SPAWN WAIT DISCARDED context={context} kind={:?} seq={}",
                env.kind, env.seq
            );
        }
        if env.kind == FrameKind::AgentStart {
            eprintln!(
                "TYDE FIXTURE SKIPPED AGENT START context={context} seq={}",
                env.seq
            );
        }
    }
}

/// Wait for a matching frame and reject frames outside `allowed_noise`.
#[allow(dead_code)]
pub async fn next_frame_matching_strict_on(
    client: &mut client::Connection,
    context: &str,
    allowed_noise: &[FrameKind],
    matches: impl FnMut(&Envelope) -> bool,
) -> Envelope {
    next_frame_matching_strict_inner(client, context, allowed_noise, matches, false).await
}

/// Raw-stream variant for tests that assert on normally filtered voice frames.
#[allow(dead_code)]
pub async fn next_raw_frame_matching_strict_on(
    client: &mut client::Connection,
    context: &str,
    allowed_noise: &[FrameKind],
    matches: impl FnMut(&Envelope) -> bool,
) -> Envelope {
    next_frame_matching_strict_inner(client, context, allowed_noise, matches, true).await
}

async fn next_frame_matching_strict_inner(
    client: &mut client::Connection,
    context: &str,
    allowed_noise: &[FrameKind],
    mut matches: impl FnMut(&Envelope) -> bool,
    raw: bool,
) -> Envelope {
    let mut skipped: Vec<String> = Vec::new();
    loop {
        let env = if raw {
            let env = match client.reader.read_envelope().await {
                Ok(Some(env)) => env,
                Ok(None) => panic!("connection closed waiting for {context}"),
                Err(err) => panic!("read_envelope failed waiting for {context}: {err:?}"),
            };
            client
                .incoming_seq
                .validate(&env.stream, env.seq, env.kind)
                .expect("incoming sequence must be valid");
            env
        } else {
            match client.next_event().await {
                Ok(Some(env)) => env,
                Ok(None) => panic!("connection closed waiting for {context}"),
                Err(err) => panic!("next_event failed waiting for {context}: {err:?}"),
            }
        };
        if matches(&env) {
            return env;
        }
        assert!(
            allowed_noise.contains(&env.kind) || is_builtin_team_custom_agent_notify(&env),
            "unexpected {:?} frame on {:?} while waiting for {context}; skipped frames: {skipped:#?}",
            env.kind,
            env.stream
        );
        if env.kind == FrameKind::AgentStart {
            eprintln!(
                "TYDE FIXTURE SKIPPED AGENT START context={context} seq={}",
                env.seq
            );
        }
        skipped.push(format!("{:?} on {:?}", env.kind, env.stream));
    }
}

#[allow(dead_code)]
pub async fn next_interesting_frame_on(
    client: &mut client::Connection,
    context: &str,
    mut is_additional_noise: impl FnMut(&Envelope) -> bool,
) -> Envelope {
    next_frame_matching_on(client, context, |env| {
        !is_routine_control_plane_frame(env) && !is_additional_noise(env)
    })
    .await
}

#[allow(dead_code)]
pub async fn assert_no_interesting_frame_on(
    client: &mut client::Connection,
    duration: Duration,
    context: &str,
    mut is_additional_noise: impl FnMut(&Envelope) -> bool,
) {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        match tokio::time::timeout_at(deadline, client.next_event()).await {
            Err(_) => return,
            Ok(Ok(None)) => return,
            Ok(Ok(Some(env)))
                if is_routine_control_plane_frame(&env) || is_additional_noise(&env) => {}
            Ok(Ok(Some(env))) => panic!(
                "unexpected event before {context}: kind={} stream={}",
                env.kind, env.stream
            ),
            Ok(Err(err)) => panic!("next_event failed before {context}: {err:?}"),
        }
    }
}

type ConnectionKey = (StreamPath, usize);
type PendingFrames = HashMap<ConnectionKey, VecDeque<Envelope>>;

fn pending_frames() -> &'static Mutex<PendingFrames> {
    static PENDING: OnceLock<Mutex<PendingFrames>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn connection_key(client: &client::Connection) -> ConnectionKey {
    let mut streams = client
        .outgoing_seq
        .keys()
        .filter(|stream| stream.0.starts_with("/host/"));
    let stream = streams
        .next()
        .cloned()
        .expect("missing host stream for test connection");
    assert!(
        streams.next().is_none(),
        "test connection has multiple host streams"
    );
    let writer = &*client.writer as *const (dyn tokio::io::AsyncWrite + Unpin + Send);
    (stream, writer as *const () as usize)
}

#[allow(dead_code)]
pub fn push_pending_frame_on(client: &client::Connection, env: Envelope) {
    push_pending_frames_on(client, [env]);
}

#[allow(dead_code)]
pub fn push_front_pending_frame_on(client: &client::Connection, env: Envelope) {
    pending_frames()
        .lock()
        .expect("pending frame lock poisoned")
        .entry(connection_key(client))
        .or_default()
        .push_front(env);
}

#[allow(dead_code)]
pub fn push_pending_frames_on(
    client: &client::Connection,
    frames: impl IntoIterator<Item = Envelope>,
) {
    let mut frames = frames.into_iter().collect::<VecDeque<_>>();
    if frames.is_empty() {
        return;
    }
    pending_frames()
        .lock()
        .expect("pending frame lock poisoned")
        .entry(connection_key(client))
        .or_default()
        .append(&mut frames);
}

#[allow(dead_code)]
pub fn pop_pending_frame_on(client: &client::Connection) -> Option<Envelope> {
    pop_pending_frame_matching_on(client, |_| true)
}

#[allow(dead_code)]
pub fn pop_pending_frame_matching_on(
    client: &client::Connection,
    mut matches: impl FnMut(&Envelope) -> bool,
) -> Option<Envelope> {
    let key = connection_key(client);
    let mut pending = pending_frames()
        .lock()
        .expect("pending frame lock poisoned");
    let queue = pending.get_mut(&key)?;
    let index = queue.iter().position(&mut matches)?;
    let env = queue.remove(index);
    if queue.is_empty() {
        pending.remove(&key);
    }
    env
}

#[allow(dead_code)]
pub fn agent_bootstrap_frames(env: &Envelope) -> VecDeque<Envelope> {
    assert_eq!(env.kind, FrameKind::AgentBootstrap);
    let payload: AgentBootstrapPayload = env.parse_payload().expect("parse AgentBootstrapPayload");
    if payload.events.iter().any(|event| matches!(event, AgentBootstrapEvent::AgentStart(start) if start.name == "Authenticated config root")) {
        let idle_transitions = payload
            .events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentBootstrapEvent::ChatEvent(ChatEvent::TypingStatusChanged(false))
                )
            })
            .count();
        eprintln!(
            "HELP CONFIG BOOTSTRAP status={:?} events={} idle_transitions={idle_transitions}",
            payload.status,
            payload.events.len()
        );
    }
    if payload.events.iter().any(|event| matches!(event, AgentBootstrapEvent::AgentStart(start) if start.name.starts_with("BTW:"))) {
        eprintln!("SIDE QUESTION BOOTSTRAP activity={:?} events={:?}", payload.activity, payload.events);
    }
    if payload.events.iter().any(|event| matches!(event, AgentBootstrapEvent::AgentStart(start) if start.name == "fork-scripted")) {
        eprintln!("TYDE FORK FIXTURE BOOTSTRAP activity={:?} events={:?}", payload.activity, payload.events);
    }
    if payload.events.iter().any(|event| matches!(event, AgentBootstrapEvent::AgentStart(start) if start.name == "await-exit-plan-mode-resume")) {
        eprintln!("EXIT PLAN BOOTSTRAP activity={:?} events={:?}", payload.activity, payload.events);
    }
    payload
        .events
        .into_iter()
        .filter_map(|event| {
            let result = match event {
                AgentBootstrapEvent::AgentStart(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::AgentStart,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::AgentError(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::AgentError,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::SessionSettings(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::SessionSettings,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::QueuedMessages(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::QueuedMessages,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::AgentActivityStats(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::AgentActivityStats,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::ContextCompaction(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::ContextCompactionNotify,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::ContextCompactionCapability(payload) => {
                    Envelope::from_payload(
                        env.stream.clone(),
                        FrameKind::ContextCompactionCapability,
                        env.seq,
                        &payload,
                    )
                }
                AgentBootstrapEvent::ChatEvent(payload) => Envelope::from_payload(
                    env.stream.clone(),
                    FrameKind::ChatEvent,
                    env.seq,
                    &payload,
                ),
                AgentBootstrapEvent::HasPriorHistory { .. } => return None,
            };
            Some(result.expect("serialize AgentBootstrap event"))
        })
        .collect()
}

#[allow(dead_code)]
pub fn buffer_agent_bootstrap_on(client: &client::Connection, env: &Envelope) -> Option<Envelope> {
    let mut frames = agent_bootstrap_frames(env);
    let first = frames.pop_front();
    push_pending_frames_on(client, frames);
    first
}

#[allow(dead_code)]
pub async fn next_frame_unpacking_agent_bootstrap_on(
    client: &mut client::Connection,
    context: &str,
) -> Envelope {
    loop {
        let env = match client.next_event().await {
            Ok(Some(env)) => env,
            Ok(None) => panic!("connection closed waiting for {context}"),
            Err(err) => panic!("next_event failed waiting for {context}: {err:?}"),
        };
        if env.kind != FrameKind::AgentBootstrap {
            return env;
        }
        if let Some(first) = buffer_agent_bootstrap_on(client, &env) {
            return first;
        }
    }
}

#[allow(dead_code)]
pub async fn next_logical_frame_on(client: &mut client::Connection, context: &str) -> Envelope {
    if let Some(env) = pop_pending_frame_on(client) {
        return env;
    }
    next_frame_unpacking_agent_bootstrap_on(client, context).await
}

#[allow(dead_code)]
pub async fn next_logical_frame_matching_on(
    client: &mut client::Connection,
    context: &str,
    mut matches: impl FnMut(&Envelope) -> bool,
) -> Envelope {
    if let Some(env) = pop_pending_frame_matching_on(client, &mut matches) {
        return env;
    }
    loop {
        let env = match client.next_event().await {
            Ok(Some(env)) => env,
            Ok(None) => panic!("connection closed waiting for {context}"),
            Err(err) => panic!("next_event failed waiting for {context}: {err:?}"),
        };
        if env.kind == FrameKind::AgentBootstrap {
            push_pending_frames_on(client, agent_bootstrap_frames(&env));
            if let Some(env) = pop_pending_frame_matching_on(client, &mut matches) {
                return env;
            }
            continue;
        }
        if matches(&env) {
            return env;
        }
        if env.kind == FrameKind::CustomAgentNotify {
            let _ = is_builtin_team_custom_agent_notify(&env);
        }
        if env.kind == FrameKind::AgentStart {
            eprintln!(
                "TYDE FIXTURE SKIPPED AGENT START context={context} seq={}",
                env.seq
            );
        }
    }
}

#[allow(dead_code)]
pub async fn next_chat_event_matching_on(
    client: &mut client::Connection,
    stream: &StreamPath,
    context: &str,
    mut matches: impl FnMut(&ChatEvent) -> bool,
) -> ChatEvent {
    let mut found = None;
    next_logical_frame_matching_on(client, context, |env| {
        if env.kind != FrameKind::ChatEvent || env.stream != *stream {
            return false;
        }
        let event: ChatEvent = env.parse_payload().expect("parse ChatEvent");
        if matches(&event) {
            found = Some(event);
            true
        } else {
            false
        }
    })
    .await;
    found.expect("matched chat event")
}

#[allow(dead_code)]
pub async fn expect_paused_tool_request_on(
    client: &mut client::Connection,
    stream: &StreamPath,
    tool_name: &str,
) -> ToolRequest {
    let mut request = None;
    let mut paused = false;
    while !(paused && request.is_some()) {
        let context = format!("paused {tool_name} tool request");
        let event = next_chat_event_matching_on(client, stream, &context, |_| true).await;
        match event {
            ChatEvent::ToolRequest(r) => {
                assert_eq!(
                    tool_request_name(&r),
                    tool_name,
                    "unexpected tool request while waiting for {tool_name}"
                );
                request = Some(r);
            }
            ChatEvent::TypingStatusChanged(false) => paused = true,
            ChatEvent::ToolExecutionCompleted(completion) => {
                assert!(
                    request
                        .as_ref()
                        .is_none_or(|request| { request.tool_call_id != completion.tool_call_id }),
                    "user-response card completed before an answer was submitted"
                );
            }
            _ => {}
        }
    }
    request.expect("tool request present when loop exits")
}

#[allow(dead_code)]
pub fn tool_request_name(request: &ToolRequest) -> &str {
    match &request.tool_type {
        protocol::ToolRequestType::ModifyFile { .. } => "modify_file",
        protocol::ToolRequestType::RunCommand { .. } => "Bash",
        protocol::ToolRequestType::ReadFiles { .. } => "read_files",
        protocol::ToolRequestType::SearchTypes { .. } => "search_types",
        protocol::ToolRequestType::GetTypeDocs { .. } => "get_type_docs",
        protocol::ToolRequestType::AskUserQuestion { .. } => "AskUserQuestion",
        protocol::ToolRequestType::ExitPlanMode { .. } => "ExitPlanMode",
        protocol::ToolRequestType::AgentSpawn { .. } => "Task",
        protocol::ToolRequestType::GenerateImage { .. } => "generate_image",
        protocol::ToolRequestType::WebSearch { .. } => "web_search",
        protocol::ToolRequestType::ViewImage { .. } => "view_image",
        protocol::ToolRequestType::Sleep { .. } => "sleep",
        protocol::ToolRequestType::TydeSendAgentMessage { .. } => "tyde_send_agent_message",
        protocol::ToolRequestType::TydeAwaitAgents { .. } => "tyde_await_agents",
        protocol::ToolRequestType::Other { args } => args
            .get("name")
            .or_else(|| args.get("tool_name"))
            .or_else(|| args.get("tool"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("other"),
    }
}

#[allow(dead_code)]
pub fn tool_completion_succeeded(completion: &ToolExecutionCompletedData) -> bool {
    matches!(
        completion.outcome,
        protocol::ToolExecutionOutcome::Succeeded { .. }
    )
}

#[allow(dead_code)]
pub fn tool_completion_failed(completion: &ToolExecutionCompletedData) -> bool {
    matches!(
        completion.outcome,
        protocol::ToolExecutionOutcome::Failed { .. }
            | protocol::ToolExecutionOutcome::Cancelled { .. }
    )
}

/// Wait for a `QueuedMessages` snapshot with exactly `count` entries on
/// `stream`, unwrapping `AgentBootstrap` replays.
///
/// `stream` must be an **instance** stream that *this* connection actually
/// receives. A fresh or reconnected client gets the agent's replay on a new
/// instance stream (`/agent/<agent_id>/<new_instance_id>`), so passing the
/// spawning connection's `agent.stream` to a second connection silently skips
/// the whole replay until the wait times out. Use
/// [`expect_agent_queued_messages_on`] for those waits.
#[allow(dead_code)]
pub async fn expect_queued_messages_on(
    client: &mut client::Connection,
    stream: &StreamPath,
    count: usize,
) -> QueuedMessagesPayload {
    let context = format!("QueuedMessages with {count} entries");
    let mut found = None;
    next_logical_frame_matching_on(client, &context, |env| {
        if env.stream != *stream {
            return false;
        }
        match env.kind {
            FrameKind::QueuedMessages => {
                let payload: QueuedMessagesPayload =
                    env.parse_payload().expect("parse QueuedMessagesPayload");
                if payload.messages.len() == count {
                    found = Some(payload);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    })
    .await;
    found.expect("matched queued messages snapshot")
}

/// Agent-scoped [`expect_queued_messages_on`]: matches a `QueuedMessages`
/// snapshot with `count` entries on **any** instance stream of `agent_id`
/// (`/agent/<agent_id>/…`), so it works for a fresh subscriber whose replay
/// arrives on an instance stream the spawning connection never saw.
#[allow(dead_code)]
pub async fn expect_agent_queued_messages_on(
    client: &mut client::Connection,
    agent_id: &AgentId,
    count: usize,
) -> QueuedMessagesPayload {
    let prefix = format!("/agent/{}/", agent_id.0);
    let context = format!("QueuedMessages with {count} entries on {prefix}*");
    let mut found = None;
    next_logical_frame_matching_on(client, &context, |env| {
        if !env.stream.0.starts_with(&prefix) {
            return false;
        }
        match env.kind {
            FrameKind::QueuedMessages => {
                let payload: QueuedMessagesPayload =
                    env.parse_payload().expect("parse QueuedMessagesPayload");
                if payload.messages.len() == count {
                    found = Some(payload);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    })
    .await;
    found.expect("matched queued messages snapshot")
}

#[allow(dead_code)]
pub async fn finish_turn_on(client: &mut client::Connection, stream: &StreamPath) -> Turn {
    let mut frames = Vec::new();
    let mut saw_busy = false;
    loop {
        let env =
            next_logical_frame_matching_on(client, "next turn frame", |env| env.stream == *stream)
                .await;
        let typing = (env.kind == FrameKind::ChatEvent)
            .then(|| env.parse_payload::<ChatEvent>().expect("parse ChatEvent"))
            .and_then(|event| match event {
                ChatEvent::TypingStatusChanged(active) => Some(active),
                _ => None,
            });
        frames.push(env);
        match typing {
            Some(true) => saw_busy = true,
            Some(false) if saw_busy => return Turn { frames },
            _ => {}
        }
    }
}

impl Fixture {
    /// Spawn a mock-backend agent with the fixture's default parameters
    /// (`/tmp/test` workspace, Claude, default access mode) and wait for it to
    /// start. Use [`Fixture::spawn_with`] when the test cares about the spawn
    /// parameters or about the `AgentStart` payload.
    #[allow(dead_code)]
    pub async fn spawn(&mut self, name: &str, prompt: &str) -> TestAgent {
        self.spawn_with(SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some(name.to_owned()),
            custom_agent_id: None,
            parent_agent_id: None,
            project_id: None,
            params: SpawnAgentParams::New {
                workspace_roots: vec!["/tmp/test".to_owned()],
                prompt: prompt.to_owned(),
                images: None,
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings: None,
            },
        })
        .await
        .0
    }

    /// Spawn an agent with a script installed before its launch turn starts.
    #[allow(dead_code)]
    pub async fn spawn_scripted(
        &mut self,
        name: &str,
        script: server::backend::mock::MockScript,
    ) -> TestAgent {
        let reservation = self.host.reserve_next_mock_launch(name, script).await;
        let agent = self.spawn(name, "scripted launch").await;
        drop(reservation);
        agent
    }

    /// Reserve the host's next mock launch directly. Prefer
    /// [`Fixture::spawn_scripted`]; this exists so tests of the reservation
    /// surface itself can exercise a name mismatch, and for agents the
    /// server spawns on the test's behalf.
    #[allow(dead_code)]
    pub async fn reserve_next_mock_launch(
        &self,
        name: &str,
        script: server::backend::mock::MockScript,
    ) -> server::MockLaunchReservation {
        self.host.reserve_next_mock_launch(name, script).await
    }

    #[allow(dead_code)]
    pub async fn reserve_mock_launches(
        &self,
        scripts: Vec<(String, server::backend::mock::MockScript)>,
    ) -> server::MockLaunchReservation {
        self.host.reserve_mock_launches(scripts).await
    }

    // Shared fixture is compiled separately for every integration binary.
    #[allow(dead_code)]
    pub async fn reserve_mock_launch_behaviors(
        &self,
        behaviors: Vec<(String, server::PendingMockLaunchBehavior)>,
    ) -> server::MockLaunchReservation {
        self.host.reserve_mock_launch_behaviors(behaviors).await
    }

    /// Reserve the next mock launch for `name` to fail with `message`.
    #[allow(dead_code)]
    pub async fn reserve_next_mock_spawn_failure(
        &self,
        name: &str,
        message: &str,
    ) -> server::MockLaunchReservation {
        self.host
            .reserve_next_mock_spawn_failure(name, message)
            .await
    }

    /// Reserve a resume whose event stream closes before replay completes.
    #[allow(dead_code)]
    pub async fn reserve_next_mock_resume_closing_before_barrier(
        &self,
        name: &str,
    ) -> server::MockLaunchReservation {
        self.host
            .reserve_next_mock_resume_closing_before_barrier(name)
            .await
    }

    /// The live mock-backend control handle for `agent`, retrieved through
    /// the agent actor. Panics if the agent is not running a mock backend.
    #[allow(dead_code)]
    pub async fn mock(&self, agent: &TestAgent) -> server::backend::mock::MockControl {
        self.mock_by_id(&agent.new_agent.agent_id).await
    }

    /// Resolve a live mock backend by agent id.
    #[allow(dead_code)]
    pub async fn mock_by_id(&self, agent_id: &AgentId) -> server::backend::mock::MockControl {
        self.host
            .mock_control(agent_id)
            .await
            .expect("agent has no live mock backend to control")
    }

    /// [`Fixture::spawn`] with explicit spawn parameters, returning the parsed
    /// `AgentStart` payload alongside the agent. Waiting is identical: an
    /// `AgentError`, `CommandError` or `AgentClosed` seen before `NewAgent` or
    /// before the agent's `AgentStart` fails the test.
    #[allow(dead_code)]
    pub async fn spawn_with(
        &mut self,
        payload: SpawnAgentPayload,
    ) -> (TestAgent, AgentStartPayload) {
        self.client
            .spawn_agent(payload)
            .await
            .expect("spawn_agent failed");
        let env = next_logical_frame_matching_on(&mut self.client, "NewAgent", |env| {
            assert!(
                !matches!(
                    env.kind,
                    FrameKind::AgentError | FrameKind::CommandError | FrameKind::AgentClosed
                ),
                "error frame while waiting for NewAgent: {:?} on {:?}",
                env.kind,
                env.stream
            );
            env.kind == FrameKind::NewAgent
        })
        .await;
        let new_agent: NewAgentPayload = env.parse_payload().expect("parse NewAgentPayload");
        let stream = new_agent.instance_stream.clone();
        let mut start = None;
        next_logical_frame_matching_on(&mut self.client, "AgentStart", |env| {
            assert!(
                !matches!(
                    env.kind,
                    FrameKind::AgentError | FrameKind::CommandError | FrameKind::AgentClosed
                ),
                "error frame while waiting for AgentStart: {:?} on {:?}",
                env.kind,
                env.stream
            );
            if env.stream != stream {
                return false;
            }
            if env.kind == FrameKind::AgentStart {
                start = Some(env.parse_payload().expect("parse AgentStartPayload"));
                true
            } else {
                false
            }
        })
        .await;
        (
            TestAgent { stream, new_agent },
            start.expect("matched AgentStart payload"),
        )
    }

    #[allow(dead_code)]
    pub async fn next_frame_matching(
        &mut self,
        context: &str,
        matches: impl FnMut(&Envelope) -> bool,
    ) -> Envelope {
        next_frame_matching_on(&mut self.client, context, matches).await
    }

    #[allow(dead_code)]
    pub async fn next_chat_event_matching(
        &mut self,
        agent: &TestAgent,
        context: &str,
        matches: impl FnMut(&ChatEvent) -> bool,
    ) -> ChatEvent {
        next_chat_event_matching_on(&mut self.client, &agent.stream, context, matches).await
    }

    #[allow(dead_code)]
    pub async fn expect_paused_tool_request(
        &mut self,
        agent: &TestAgent,
        tool_name: &str,
    ) -> ToolRequest {
        expect_paused_tool_request_on(&mut self.client, &agent.stream, tool_name).await
    }

    #[allow(dead_code)]
    pub async fn expect_queued_messages(
        &mut self,
        agent: &TestAgent,
        count: usize,
    ) -> QueuedMessagesPayload {
        expect_queued_messages_on(&mut self.client, &agent.stream, count).await
    }

    #[allow(dead_code)]
    pub async fn approve_exit_plan_mode(&mut self, agent: &TestAgent, request: &ToolRequest) {
        self.client
            .send_message_payload(
                &agent.stream,
                SendMessagePayload {
                    message: String::new(),
                    images: None,
                    origin: None,
                    tool_response: Some(SendMessageToolResponse::ExitPlanMode {
                        tool_call_id: request.tool_call_id.clone(),
                        decision: ExitPlanModeDecision::Approve,
                        feedback: None,
                    }),
                },
            )
            .await
            .expect("send ExitPlanMode approval");
    }

    #[allow(dead_code)]
    pub async fn finish_turn(&mut self, agent: &TestAgent) -> Turn {
        finish_turn_on(&mut self.client, &agent.stream).await
    }
}

/// Connect a client to a host the test spawned itself (rather than one owned
/// by a [`Fixture`]) and consume its `HostBootstrap` frame.
#[allow(dead_code)]
pub async fn connect_host(host: server::HostHandle) -> (client::Connection, HostBootstrapPayload) {
    connect_client_with_bootstrap(host).await
}

pub async fn connect_client(host: server::HostHandle) -> client::Connection {
    connect_client_with_bootstrap(host).await.0
}

async fn connect_client_with_bootstrap(
    host: server::HostHandle,
) -> (client::Connection, HostBootstrapPayload) {
    let mut client = connect_raw_client(host).await;

    let bootstrap = read_initial_host_bootstrap(&mut client).await;
    (client, bootstrap)
}

// Keep paused Tokio clocks from advancing while the real store threads do I/O.
pub async fn read_initial_host_bootstrap(client: &mut client::Connection) -> HostBootstrapPayload {
    let next_event = client.next_event();
    tokio::pin!(next_event);
    let env = loop {
        tokio::select! {
            biased;
            result = &mut next_event => match result {
                Ok(Some(env)) => break env,
                Ok(None) => panic!("connection closed before initial host bootstrap"),
                Err(err) => panic!("initial host bootstrap read failed: {err:?}"),
            },
            _ = tokio::task::yield_now() => {},
        }
    };
    assert_eq!(
        env.kind,
        FrameKind::HostBootstrap,
        "first host event on connect must be HostBootstrap"
    );
    let bootstrap: HostBootstrapPayload = env.parse_payload().expect("parse HostBootstrapPayload");

    bootstrap
}

/// Connect as a paired mobile device over the real mobile connection path,
/// which registers the host stream with `AgentReplayMode::Lazy`: no agent
/// stream is attached until the client sends `LoadAgent`. Returns the client
/// with its `HostBootstrap` already parsed.
#[allow(dead_code)]
pub async fn connect_mobile_client_with_bootstrap(
    host: server::HostHandle,
    device_id: &str,
) -> (client::Connection, HostBootstrapPayload) {
    let mut client = connect_raw_mobile_client(host, device_id).await;
    let bootstrap = read_initial_host_bootstrap(&mut client).await;
    (client, bootstrap)
}

#[allow(dead_code)]
pub async fn connect_raw_mobile_client(
    host: server::HostHandle,
    device_id: &str,
) -> client::Connection {
    connect_mobile_with_gates(host, device_id, None).await
}

pub struct MobileOutputGates {
    pub pause: Arc<AtomicBool>,
    pub writes: tokio::sync::oneshot::Receiver<()>,
    pub flush: tokio::sync::oneshot::Receiver<()>,
}

pub async fn connect_mobile_with_gates(
    host: server::HostHandle,
    device_id: &str,
    gates: Option<MobileOutputGates>,
) -> client::Connection {
    let (client_stream, server_stream) = tokio::io::duplex(8192);
    let server_config = server::ServerConfig::current();
    let client_config = client::ClientConfig::current();
    let device_id = protocol::MobileDeviceId(device_id.to_owned());

    tokio::spawn(async move {
        let mut conn = server::accept(&server_config, server_stream)
            .await
            .expect("mobile handshake failed");
        if let Some(gates) = gates {
            conn.writer = Box::new(PausedWriter {
                writer: conn.writer,
                pause: gates.pause,
                release: gates.writes,
                flush: Some(gates.flush),
                entered: None,
                released: false,
            });
        }
        if let Err(err) = server::run_mobile_connection(conn, host, device_id).await {
            eprintln!("mobile connection loop failed: {err:?}");
        }
    });

    client::connect(&client_config, client_stream)
        .await
        .expect("mobile client handshake failed")
}

/// Send `LoadAgent` on `agent_stream` — the lazy client's request to attach
/// an agent's instance stream — without waiting for the reply.
#[allow(dead_code)]
pub async fn send_load_agent_on(client: &mut client::Connection, agent_stream: &StreamPath) {
    let seq = client
        .outgoing_seq
        .get(agent_stream)
        .copied()
        .unwrap_or_else(|| panic!("no outgoing sequence for agent stream {agent_stream}"));
    let envelope = Envelope::from_payload(
        agent_stream.clone(),
        FrameKind::LoadAgent,
        seq,
        &protocol::LoadAgentPayload {},
    )
    .expect("serialize LoadAgent");
    client.outgoing_seq.insert(agent_stream.clone(), seq + 1);
    protocol::write_envelope(&mut client.writer, &envelope)
        .await
        .expect("write LoadAgent");
}

async fn connect_raw_client(host: server::HostHandle) -> client::Connection {
    connect_owned_raw_client(host, &client::ClientConfig::current())
        .await
        .0
}

async fn connect_owned_raw_client(
    host: server::HostHandle,
    config: &client::ClientConfig,
) -> (client::Connection, tokio::task::JoinHandle<()>) {
    let (client, conn) = handshake(config, &server::ServerConfig::current())
        .await
        .expect("client handshake failed");
    let task = tokio::spawn(async move {
        if let Err(err) = server::run_connection(conn, host).await {
            eprintln!("server connection loop failed: {err:?}");
        }
    });

    (client, task)
}

pub async fn handshake(
    client_config: &client::ClientConfig,
    server_config: &server::ServerConfig,
) -> Result<(client::Connection, server::Connection), client::HandshakeError> {
    let (client_stream, server_stream) = tokio::io::duplex(8192);
    let (client, server) = tokio::join!(
        client::connect(client_config, client_stream),
        server::accept(server_config, server_stream),
    );
    Ok((client?, server.expect("server handshake failed")))
}

// nextest isolates each test in its own process, including this OS resource limit.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub struct ExhaustedFileDescriptors {
    original: libc::rlimit,
}

#[cfg(target_os = "linux")]
impl ExhaustedFileDescriptors {
    // The shared fixture is also compiled by binaries without resource-pressure tests.
    #[allow(dead_code)]
    pub fn exhaust() -> Self {
        let mut original = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
            0
        );
        let released =
            std::fs::File::open("/dev/null").expect("descriptor to release under pressure");
        // Filling a nonzero limit races concurrent descriptor closes. Zero
        // keeps real opens failing even when a Git child exits during a scan.
        let limited = libc::rlimit {
            rlim_cur: 0,
            ..original
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limited) }, 0);
        let exhausted = Self { original };
        drop(released);
        let error = std::fs::File::open("/dev/null")
            .expect_err("closing another descriptor must not lift injected exhaustion");
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        exhausted
    }
}

#[cfg(target_os = "linux")]
impl Drop for ExhaustedFileDescriptors {
    fn drop(&mut self) {
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.original) },
            0
        );
    }
}

#[allow(dead_code)]
pub async fn send_project_payload<T: serde::Serialize>(
    client: &mut client::Connection,
    project_id: &protocol::ProjectId,
    kind: FrameKind,
    payload: &T,
) {
    let stream = StreamPath(format!("/project/{project_id}"));
    let seq = client.outgoing_seq.entry(stream.clone()).or_insert(0);
    let envelope =
        Envelope::from_payload(stream, kind, *seq, payload).expect("serialize project payload");
    *seq += 1;
    protocol::write_envelope(&mut client.writer, &envelope)
        .await
        .expect("write project payload");
}

// The protocol fixture is compiled independently for every integration binary.
#[allow(dead_code)]
pub async fn send_host_payload<T: serde::Serialize>(
    client: &mut client::Connection,
    kind: FrameKind,
    payload: &T,
) {
    let host_stream = single_host_stream(client);
    let seq = client
        .outgoing_seq
        .get(&host_stream)
        .copied()
        .expect("missing host stream sequence counter");
    let envelope = Envelope::from_payload(host_stream.clone(), kind, seq, payload)
        .expect("serialize host payload");
    client.outgoing_seq.insert(host_stream, seq + 1);
    protocol::write_envelope(&mut client.writer, &envelope)
        .await
        .expect("write host payload");
}

#[allow(dead_code)]
pub fn single_host_stream(client: &client::Connection) -> StreamPath {
    let mut host_streams = client
        .outgoing_seq
        .keys()
        .filter(|stream| stream.is_host_root());
    let host_stream = host_streams
        .next()
        .cloned()
        .expect("client should have a host stream");
    assert!(
        host_streams.next().is_none(),
        "client should have exactly one host stream"
    );
    host_stream
}
