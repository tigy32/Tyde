use std::io;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

use protocol::{
    Envelope, FrameError, FrameKind, HelloPayload, RejectCode, RejectPayload, SeqValidator,
    StreamPath, WelcomePayload, read_envelope, write_envelope,
};
use std::collections::HashMap;
#[cfg(unix)]
use tokio::io::AsyncBufReadExt;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

#[cfg(unix)]
use crate::connection::run_connection;
use crate::{Connection, HostHandle, ServerConfig};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum HandshakeError {
    Frame(FrameError),
    UnexpectedKind { expected: FrameKind, got: FrameKind },
    InvalidHandshake(String),
    IncompatibleProtocol { client: u32, server: u32 },
    InvalidPayload(serde_json::Error),
    Timeout,
}

impl From<FrameError> for HandshakeError {
    fn from(value: FrameError) -> Self {
        Self::Frame(value)
    }
}

pub async fn accept<S>(config: &ServerConfig, stream: S) -> Result<Connection, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    accept_mobile(config, stream, None).await
}

pub(crate) async fn accept_mobile<S>(
    config: &ServerConfig,
    stream: S,
    mobile_client_bootstrap: Option<protocol::MobileClientBootstrapDescriptor>,
) -> Result<Connection, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    let first = timeout(HANDSHAKE_TIMEOUT, read_envelope(&mut reader))
        .await
        .map_err(|_| HandshakeError::Timeout)??;

    let first = match first {
        Some(envelope) => envelope,
        None => {
            let io_err = io::Error::new(
                ErrorKind::UnexpectedEof,
                "connection closed before handshake hello",
            );
            return Err(HandshakeError::Frame(FrameError::Io(io_err)));
        }
    };

    let mut incoming_seq = SeqValidator::new();
    if let Err(error) = incoming_seq.validate(&first.stream, first.seq, first.kind) {
        let message = format!("handshake frame failed protocol validation: {error}");
        let reject = RejectPayload {
            code: RejectCode::InvalidHandshake,
            message: message.clone(),
            server_protocol_version: config.protocol_version,
            server_tyde_version: config.tyde_version,
            release_version: crate::host_release_version(),
        };
        send_reject(&mut write_half, first.stream.clone(), reject).await?;
        return Err(HandshakeError::InvalidHandshake(message));
    }

    if first.kind != FrameKind::Hello {
        let reject = RejectPayload {
            code: RejectCode::InvalidHandshake,
            message: format!("first frame must be hello, received {}", first.kind),
            server_protocol_version: config.protocol_version,
            server_tyde_version: config.tyde_version,
            release_version: crate::host_release_version(),
        };
        send_reject(&mut write_half, first.stream.clone(), reject).await?;
        return Err(HandshakeError::UnexpectedKind {
            expected: FrameKind::Hello,
            got: first.kind,
        });
    }

    if !first.stream.0.starts_with("/host/") {
        let message = format!(
            "first frame must use /host/<uuid> stream, received {}",
            first.stream
        );
        let reject = RejectPayload {
            code: RejectCode::InvalidHandshake,
            message: message.clone(),
            server_protocol_version: config.protocol_version,
            server_tyde_version: config.tyde_version,
            release_version: crate::host_release_version(),
        };
        send_reject(&mut write_half, first.stream.clone(), reject).await?;
        return Err(HandshakeError::InvalidHandshake(message));
    }

    let hello: HelloPayload = match first.parse_payload() {
        Ok(payload) => payload,
        Err(err) => {
            let reject = RejectPayload {
                code: RejectCode::InvalidHandshake,
                message: format!("invalid hello payload: {err}"),
                server_protocol_version: config.protocol_version,
                server_tyde_version: config.tyde_version,
                release_version: crate::host_release_version(),
            };
            send_reject(&mut write_half, first.stream.clone(), reject).await?;
            return Err(HandshakeError::InvalidPayload(err));
        }
    };

    if hello.protocol_version != config.protocol_version {
        let reject = RejectPayload {
            code: RejectCode::IncompatibleProtocol,
            message: format!(
                "server requires protocol version {}, client sent {}",
                config.protocol_version, hello.protocol_version
            ),
            server_protocol_version: config.protocol_version,
            server_tyde_version: config.tyde_version,
            release_version: crate::host_release_version(),
        };
        send_reject(&mut write_half, first.stream.clone(), reject).await?;
        return Err(HandshakeError::IncompatibleProtocol {
            client: hello.protocol_version,
            server: config.protocol_version,
        });
    }

    let welcome = WelcomePayload {
        mobile_client_bootstrap,
        protocol_version: config.protocol_version,
        tyde_version: config.tyde_version,
        release_version: crate::host_release_version(),
    };
    let envelope = Envelope::from_payload(first.stream.clone(), FrameKind::Welcome, 0, &welcome)
        .map_err(HandshakeError::InvalidPayload)?;
    write_envelope(&mut write_half, &envelope).await?;

    let mut outgoing_seq = HashMap::new();
    outgoing_seq.insert(first.stream, 1);

    Ok(Connection {
        reader: Box::new(reader),
        writer: Box::new(write_half),
        incoming_seq,
        outgoing_seq,
        device: hello.device,
    })
}

pub async fn listen_uds(
    path: impl AsRef<Path>,
    config: ServerConfig,
    host: HostHandle,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        let listener = match bind_uds(path).await {
            Ok(listener) => listener,
            Err(err) => {
                host.shutdown_for_restart()
                    .await
                    .map_err(io::Error::other)?;
                return Err(err);
            }
        };
        serve_uds(
            listener,
            config,
            host,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        let _ = config;
        host.shutdown_for_restart()
            .await
            .map_err(io::Error::other)?;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "Unix domain sockets are not supported on this platform",
        ))
    }
}

#[cfg(unix)]
#[derive(Debug)]
pub struct BoundUdsListener {
    listener: UnixListener,
    _cleanup: UdsPathCleanup,
}

#[cfg(unix)]
pub async fn bind_uds(path: impl AsRef<Path>) -> io::Result<BoundUdsListener> {
    let path = path.as_ref();
    prepare_uds_path(path).await?;
    let listener = UnixListener::bind(path)?;
    Ok(BoundUdsListener {
        listener,
        _cleanup: UdsPathCleanup {
            path: path.to_path_buf(),
        },
    })
}

#[cfg(unix)]
pub async fn serve_uds(
    listener: BoundUdsListener,
    config: ServerConfig,
    host: HostHandle,
    shutdown: tokio_util::sync::CancellationToken,
) -> io::Result<()> {
    let recovery = crate::recovery::Registry::default();
    let result = async {
        loop {
            let (stream, _) = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                accepted = listener.listener.accept() => accepted?,
            };
            let host = host.clone();
            let recovery = recovery.clone();

            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let resumable = match timeout(HANDSHAKE_TIMEOUT, stream.fill_buf()).await {
                    Ok(Ok(bytes)) => bytes.first() == Some(&crate::recovery::MAGIC[0]),
                    _ => return,
                };
                let connection = if resumable {
                    let (reader, writer) = tokio::io::split(stream);
                    match recovery.accept(reader, writer).await {
                        Ok(Some(logical)) => accept(&config, logical).await,
                        Ok(None) => return,
                        Err(error) => {
                            tracing::warn!(%error, "recovery handshake failed");
                            return;
                        }
                    }
                } else {
                    accept(&config, stream).await
                };
                let connection = match connection {
                    Ok(connection) => connection,
                    Err(err) => {
                        tracing::error!("handshake failed: {err:?}");
                        return;
                    }
                };

                if let Err(err) = run_connection(connection, host).await {
                    tracing::error!("connection loop failed: {err:?}");
                }
            });
        }
    }
    .await;
    host.shutdown_for_restart()
        .await
        .map_err(io::Error::other)?;
    result
}

async fn send_reject<W: AsyncWrite + Unpin>(
    writer: &mut W,
    stream: StreamPath,
    payload: RejectPayload,
) -> Result<(), HandshakeError> {
    let envelope = Envelope::from_payload(stream, FrameKind::Reject, 0, &payload)
        .map_err(HandshakeError::InvalidPayload)?;
    write_envelope(writer, &envelope).await?;
    Ok(())
}

#[cfg(unix)]
async fn prepare_uds_path(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("UDS path has no parent: {}", path.display()),
        )
    })?;
    std::fs::create_dir_all(parent)?;

    if !path.exists() {
        return Ok(());
    }

    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!("refusing to replace non-socket path at {}", path.display()),
        ));
    }

    match UnixStream::connect(path).await {
        Ok(_) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!("UDS path is already in use: {}", path.display()),
        )),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!(
                "failed to probe existing UDS path {}: {err}",
                path.display()
            ),
        )),
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct UdsPathCleanup {
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for UdsPathCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Install once per standalone host runner, not per client connection.
pub fn host_shutdown_signal() -> io::Result<tokio_util::sync::CancellationToken> {
    let token = tokio_util::sync::CancellationToken::new();
    let cancelled = token.clone();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = interrupt.recv() => {} }
            cancelled.cancel();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "host shutdown signal listener failed");
        }
        cancelled.cancel();
    });
    Ok(token)
}
