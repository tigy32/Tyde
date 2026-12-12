use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing_subscriber::EnvFilter;

const HOST_SOCKET_PATH_ENV: &str = "TYDE_SOCKET_PATH";

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliMode {
    HostStdio,
    HostUds { managed: bool },
    HostStatusUds,
    HostLaunchLock,
    HostLaunchUds { managed: bool },
    HostBridgeUds,
    McpBridge,
    DotsSchema,
    Version,
    Help,
    Error(String),
}

fn main() {
    #[cfg(unix)]
    server::subprocess::exec_helper_entry();
    // Record this binary's real release version so the mobile Welcome/Reject/QR
    // payloads advertise the correct web/PWA bundle key.
    server::set_host_release_version(env!("CARGO_PKG_VERSION"));
    // The server's reqwest client uses no-provider rustls and panics ("No
    // provider set") at build time unless a default crypto provider is already
    // installed. Do this before any dispatch so every mode is covered.
    server::install_default_crypto_provider();
    raise_fd_limit();
    match parse_cli_mode(std::env::args().skip(1)) {
        CliMode::HostStdio => exit_on_error(with_logging(run_host_stdio)),
        CliMode::HostUds { managed } => exit_on_error(run_host_uds(managed)),
        CliMode::HostStatusUds => exit_on_error(run_host_status_uds()),
        CliMode::HostLaunchLock => exit_on_error(run_host_launch_lock()),
        CliMode::HostLaunchUds { managed } => exit_on_error(run_host_launch_uds(managed)),
        CliMode::HostBridgeUds => exit_on_error(with_logging(run_host_bridge_uds)),
        CliMode::McpBridge => exit_on_error(run_mcp_bridge()),
        CliMode::DotsSchema => {
            exit_on_error(server::dots_connection_schema().map(|schema| println!("{schema}")))
        }
        CliMode::Version => println!("{}", env!("CARGO_PKG_VERSION")),
        CliMode::Help => print_usage(),
        CliMode::Error(message) => {
            eprintln!("ERROR: {message}");
            eprintln!();
            print_usage();
            std::process::exit(2);
        }
    }
}

/// Best-effort raise of the soft `RLIMIT_NOFILE` toward the hard limit.
///
/// Launchd hands the host a stingy soft limit of 256 file descriptors, which
/// the many concurrent child-process stdio pipes quickly exhaust ("Too many
/// open files (os error 24)"). This runs at the very top of `main`, before any
/// dispatch, so it covers every CLI mode. Logging isn't initialized yet, so it
/// reports via `eprintln!` and never panics/aborts startup on failure.
#[cfg(unix)]
fn raise_fd_limit() {
    const TARGET: u64 = 65536;
    match rlimit::increase_nofile_limit(TARGET) {
        // `increase_nofile_limit` clamps the soft limit to the hard limit, so a
        // result below TARGET is a successful clamp, not a failure. Report the
        // effective soft limit once, unconditionally, so the host log records
        // what we actually got (e.g. 256 -> 61440).
        Ok(limit) => {
            eprintln!("tyde-server: RLIMIT_NOFILE soft limit set to {limit}");
        }
        Err(err) => {
            eprintln!("tyde-server: warning: failed to raise RLIMIT_NOFILE limit: {err}");
        }
    }
}

#[cfg(not(unix))]
fn raise_fd_limit() {}

fn exit_on_error(result: Result<(), String>) {
    if let Err(err) = result {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "ERROR: {err}");
        std::process::exit(1);
    }
}

fn parse_cli_mode<I>(args: I) -> CliMode
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    let args = args
        .into_iter()
        .map(Into::into)
        .filter(|arg| !arg.starts_with("-psn_"))
        .collect::<Vec<_>>();

    if args.is_empty() {
        return CliMode::Help;
    }

    if args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return CliMode::Help;
    }

    if args.len() == 1 && matches!(args[0].as_str(), "-V" | "--version" | "version") {
        return CliMode::Version;
    }

    if args.as_slice() == ["host", "--stdio"] || args.as_slice() == ["--stdio"] {
        return CliMode::HostStdio;
    }

    if args.as_slice() == ["host", "--uds"] || args.as_slice() == ["--uds"] {
        return CliMode::HostUds { managed: false };
    }

    if args.as_slice() == ["host", "--lock-launch"] {
        return CliMode::HostLaunchLock;
    }
    if args.as_slice() == ["host", "--launch-uds", "--managed"] {
        return CliMode::HostLaunchUds { managed: true };
    }
    if args.as_slice() == ["host", "--uds", "--managed"] {
        return CliMode::HostUds { managed: true };
    }

    if args.as_slice() == ["host", "--status-uds"] || args.as_slice() == ["--status-uds"] {
        return CliMode::HostStatusUds;
    }

    if args.as_slice() == ["host", "--launch-uds"] || args.as_slice() == ["--launch-uds"] {
        return CliMode::HostLaunchUds { managed: false };
    }

    if args.as_slice() == ["host", "--bridge-uds"] || args.as_slice() == ["--bridge-uds"] {
        return CliMode::HostBridgeUds;
    }

    // `hermes-mcp-bridge` is the name persisted in existing Hermes configs;
    // the bridge is shared by every backend that needs one, so both spellings
    // resolve to it.
    if args.as_slice() == ["mcp-bridge"] || args.as_slice() == ["hermes-mcp-bridge"] {
        return CliMode::McpBridge;
    }
    if args.as_slice() == ["dots-schema"] {
        return CliMode::DotsSchema;
    }

    match args.as_slice() {
        [host] if host == "host" => CliMode::Error(
            "missing transport for host mode; use `tyde-server host --stdio`, `tyde-server host --uds`, `tyde-server host --status-uds`, `tyde-server host --launch-uds`, or `tyde-server host --bridge-uds`"
                .to_owned(),
        ),
        _ => CliMode::Error(format!("unknown arguments: {}", args.join(" "))),
    }
}

fn print_usage() {
    println!("Usage:");
    println!("  tyde-server --version          Print the Tyde server binary version");
    println!("  tyde-server host --stdio       Run a Tyde host over stdin/stdout");
    println!("  tyde-server host --uds         Run a Tyde host over ~/.tyde/tyde.sock");
    println!("  tyde-server host --uds --managed");
    println!(
        "                                 Same, recording ~/.tyde/run/tyde-host.pid once bound"
    );
    println!(
        "                                 TYDE_DEBUG_MCP_ATTACHMENT_PATH=<new file> publishes its debug MCP attachment"
    );
    println!("  tyde-server host --status-uds  Check whether the Tyde UDS host is reachable");
    println!("  tyde-server host --launch-uds  Launch the Tyde UDS host in the background");
    println!("  tyde-server host --bridge-uds  Bridge stdin/stdout to a running Tyde UDS host");
    println!("  tyde-server mcp-bridge      Run the process-local Tyde MCP bridge");
    println!("  tyde-server dots-schema     Export canonical connection-service schemas");
}

fn run_mcp_bridge() -> Result<(), String> {
    server::init_process_env()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Failed to create Tyde MCP bridge runtime: {error}"))?
        .block_on(server::mcp_bridge::run())
}

fn with_logging(host: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let filter = EnvFilter::builder()
        .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
        .from_env()
        .map_err(|error| format!("invalid host log filter: {error}"))?;
    server::host_diagnostics::run(std::io::stderr(), 4096, filter, host)
}

fn run_host_stdio() -> Result<(), String> {
    server::init_process_env()?;
    tracing::info!("starting tyde-server stdio mode");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to create tokio runtime for host stdio mode: {err}"))?;

    runtime.block_on(async {
        let host = spawn_host()?;
        let connection = async {
            let transport = StdioTransport::new()?;
            let connection = server::accept(&server::ServerConfig::current(), transport)
                .await
                .map_err(|err| format!("host stdio handshake failed: {err:?}"))?;

            server::run_connection(connection, host.clone())
                .await
                .map_err(|err| format!("host stdio connection failed: {err:?}"))
        };
        let shutdown = server::host_shutdown_signal().map_err(|error| error.to_string())?;
        let result = tokio::select! {
            _ = shutdown.cancelled() => Ok(()),
            result = connection => result,
        };
        host.shutdown_for_restart().await?;
        tracing::info!("stdio host graceful shutdown completed; leaving runtime");
        result
    })
}

#[cfg(unix)]
async fn bind_host_socket_before_start<T>(
    socket_path: &std::path::Path,
    start: impl FnOnce() -> Result<T, String>,
) -> Result<(server::BoundUdsListener, T), String> {
    let listener = server::bind_uds(socket_path).await.map_err(|err| {
        format!(
            "host UDS listener failed at {}: {err}",
            socket_path.display()
        )
    })?;
    let host = start()?;
    Ok((listener, host))
}

fn run_host_uds(managed: bool) -> Result<(), String> {
    #[cfg(not(unix))]
    {
        let _ = managed;
        return Err("host UDS mode requires Unix domain sockets".to_string());
    }

    #[cfg(unix)]
    {
        let notification = server::host_launch::take_notification();
        let debug_mcp_attachment = server::host_launch::take_debug_mcp_attachment()?;
        with_logging(move || {
            server::init_process_env()?;
            let socket_path = resolve_socket_path()?;
            tracing::info!("starting tyde-server UDS mode at {}", socket_path.display());

            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    format!("failed to create tokio runtime for host UDS mode: {err}")
                })?;

            runtime.block_on(async move {
                let (listener, host) =
                    bind_host_socket_before_start(&socket_path, spawn_host).await?;
                // Installed before anything is announced, so a signal sent after an
                // announcement always takes the graceful path that retracts it.
                let shutdown = server::host_shutdown_signal().map_err(|error| error.to_string())?;
                let attachment = match debug_mcp_attachment {
                    Some(path) => {
                        Some(server::host_launch::publish_debug_mcp_attachment(&host, path).await?)
                    }
                    None => None,
                };
                if managed {
                    record_managed_host_process()?;
                }
                server::host_launch::notify_ready(notification)?;
                let served =
                    server::serve_uds(listener, server::ServerConfig::current(), host, shutdown)
                        .await
                        .map_err(|err| {
                            format!(
                                "host UDS listener failed at {}: {err}",
                                socket_path.display()
                            )
                        });
                drop(attachment);
                served
            })
        })
    }
}

/// Publishes this process as the managed host. Only the server that bound the
/// socket gets here, so the pid file can never name a process that lost the
/// bind; the lifecycle scripts in `host_config::managed_host` rely on that.
/// The pid file is written last because it is what a launch waits for.
#[cfg(unix)]
fn record_managed_host_process() -> Result<(), String> {
    let run_dir = home_dir()?.join(".tyde").join("run");
    std::fs::create_dir_all(&run_dir).map_err(|err| {
        format!(
            "failed to create Tyde run directory {}: {err}",
            run_dir.display()
        )
    })?;
    replace_run_file(
        &run_dir.join("tyde-host-version"),
        env!("CARGO_PKG_VERSION"),
    )?;
    replace_run_file(
        &run_dir.join("tyde-host.pid"),
        &std::process::id().to_string(),
    )
}

#[cfg(unix)]
fn replace_run_file(path: &std::path::Path, value: &str) -> Result<(), String> {
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&staged, format!("{value}\n"))
        .and_then(|()| std::fs::rename(&staged, path))
        .map_err(|err| format!("failed to write {}: {err}", path.display()))
}

fn run_host_launch_lock() -> Result<(), String> {
    #[cfg(unix)]
    {
        server::host_launch::lock_launch_descriptor()
    }
    #[cfg(not(unix))]
    {
        Err("managed host launch locking requires Unix file descriptors".to_owned())
    }
}

fn run_host_status_uds() -> Result<(), String> {
    #[cfg(not(unix))]
    {
        return Err("host UDS status mode requires Unix domain sockets".to_string());
    }

    #[cfg(unix)]
    {
        let socket_path = resolve_socket_path()?;
        std::os::unix::net::UnixStream::connect(&socket_path).map_err(|err| {
            format!(
                "Tyde UDS host is not reachable at {}: {err}",
                socket_path.display()
            )
        })?;
        Ok(())
    }
}

fn run_host_launch_uds(managed: bool) -> Result<(), String> {
    #[cfg(not(unix))]
    {
        let _ = managed;
        return Err("host UDS launch mode requires Unix domain sockets".to_string());
    }

    #[cfg(unix)]
    {
        if run_host_status_uds().is_ok() {
            return Ok(());
        }

        let home = home_dir()?;
        let log_dir = home.join(".tyde").join("logs");
        std::fs::create_dir_all(&log_dir).map_err(|err| {
            format!(
                "failed to create Tyde log directory {}: {err}",
                log_dir.display()
            )
        })?;
        let log_path = std::env::var_os("TYDE_HOST_LOG_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| log_dir.join("tyde-server-host.log"));
        let program = if managed {
            home.join(".tyde/bin")
                .join(env!("CARGO_PKG_VERSION"))
                .join("tyde-server")
        } else {
            std::env::current_exe().map_err(|error| format!("locate host executable: {error}"))?
        };
        server::host_launch::launch_current(&program, &log_path, managed)
    }
}

fn run_host_bridge_uds() -> Result<(), String> {
    #[cfg(not(unix))]
    {
        return Err("host UDS bridge mode requires Unix domain sockets".to_string());
    }

    #[cfg(unix)]
    {
        let socket_path = resolve_socket_path()?;
        tracing::info!(
            "starting tyde-server UDS bridge mode for {}",
            socket_path.display()
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                format!("failed to create tokio runtime for host UDS bridge mode: {err}")
            })?;

        runtime.block_on(async move {
            let mut socket = tokio::net::UnixStream::connect(&socket_path)
                .await
                .map_err(|err| {
                    format!(
                        "failed to connect to Tyde UDS host at {}: {err}",
                        socket_path.display()
                    )
                })?;
            let mut stdio = StdioTransport::new()?;
            tokio::io::copy_bidirectional(&mut stdio, &mut socket)
                .await
                .map_err(|err| format!("UDS bridge transport failed: {err}"))?;
            Ok(())
        })
    }
}

fn spawn_host() -> Result<server::HostHandle, String> {
    server::spawn_host_with_store_paths_and_runtime_config(
        server::store::session::SessionStore::default_path()?,
        server::store::project::ProjectStore::default_path()?,
        server::store::settings::HostSettingsStore::default_path()?,
        server::HostRuntimeConfig {
            agents_view_preferences_primary: false,
            ..server::HostRuntimeConfig::default()
        },
    )
}

#[cfg(unix)]
fn resolve_socket_path() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var(HOST_SOCKET_PATH_ENV) {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    Ok(home_dir()?.join(".tyde").join("tyde.sock"))
}

#[cfg(unix)]
fn home_dir() -> Result<PathBuf, String> {
    server::paths::home_dir()
}

struct StdioTransport {
    #[cfg(unix)]
    stdin: HostInput,
    #[cfg(not(unix))]
    stdin: tokio::io::Stdin,
    stdout: tokio::io::Stdout,
}

impl StdioTransport {
    fn new() -> Result<Self, String> {
        Ok(Self {
            #[cfg(unix)]
            stdin: HostInput::new().map_err(|error| format!("cannot open host input: {error}"))?,
            #[cfg(not(unix))]
            stdin: tokio::io::stdin(),
            stdout: tokio::io::stdout(),
        })
    }
}

impl AsyncRead for StdioTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_read(cx, buf)
    }
}

impl AsyncWrite for StdioTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.stdout).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.stdout).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.stdout).poll_shutdown(cx)
    }
}

// Tokio's stdin read cannot be cancelled: runtime shutdown waits for the
// client to close even after SIGTERM. Poll the input and a transport-owned
// hangup together without changing flags on inherited SSH descriptors.
#[cfg(unix)]
struct HostInput {
    _interrupt: std::os::unix::net::UnixStream,
    chunks: tokio::sync::mpsc::Receiver<Box<[u8]>>,
    buffered: std::io::Cursor<Box<[u8]>>,
    reader: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

#[cfg(unix)]
impl HostInput {
    fn new() -> std::io::Result<Self> {
        use rustix::event::{PollFd, PollFlags, poll};
        use rustix::io::{read, retry_on_intr};

        let (interrupt, stop) = std::os::unix::net::UnixStream::pair()?;
        let (output, chunks) = tokio::sync::mpsc::channel(1);
        let reader = tokio::task::spawn_blocking(move || {
            let stdin = std::io::stdin();
            let mut fds = [
                PollFd::new(&stdin, PollFlags::IN),
                PollFd::new(&stop, PollFlags::IN),
            ];
            let mut buffer = [0; 16384];
            loop {
                retry_on_intr(|| poll(&mut fds, None))?;
                if !fds[1].revents().is_empty() {
                    return Ok(());
                }
                let n = retry_on_intr(|| read(&stdin, &mut buffer[..]))?;
                if n == 0 || output.blocking_send(Box::from(&buffer[..n])).is_err() {
                    return Ok(());
                }
            }
        });
        Ok(Self {
            _interrupt: interrupt,
            chunks,
            buffered: std::io::Cursor::default(),
            reader: Some(reader),
        })
    }
}

#[cfg(unix)]
impl AsyncRead for HostInput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.buffered.position() as usize == self.buffered.get_ref().len() {
            let Some(chunk) = std::task::ready!(self.chunks.poll_recv(cx)) else {
                if let Some(reader) = self.reader.as_mut() {
                    let result = std::task::ready!(Pin::new(reader).poll(cx));
                    self.reader = None;
                    result??;
                }
                return Poll::Ready(Ok(()));
            };
            self.buffered = std::io::Cursor::new(chunk);
        }
        Pin::new(&mut self.buffered).poll_read(cx, buf)
    }
}
