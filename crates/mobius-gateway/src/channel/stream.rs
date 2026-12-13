//! WebSocket byte-stream framing and pinned channel identity.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::Duration;

use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
use futures_util::{SinkExt as _, StreamExt as _};
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio::sync::Notify;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error as WebSocketError, Message, Utf8Bytes};

use super::tls;
use crate::wire::{WRITE_TIMEOUT, websocket_error};
use crate::{Error, Result};

const MAX_TLS_PLAINTEXT_BYTES: usize = 16_384;
// One full-size TLS 1.3 ciphertext, including its five-byte record header.
pub(super) const MAX_RECORD: usize = MAX_TLS_PLAINTEXT_BYTES + 256 + 5;

const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 65_535;
/// Application-defined WebSocket close code (RFC 6455 §7.4.2) emitted when a
/// connection misses the pre-authentication handshake deadline.
pub(crate) const AUTH_TIMEOUT_CLOSE_CODE: u16 = 4008;

/// Shared close-code slot that lets the server classify a local EOF on the
/// inner duplex stream before the WebSocket forwarder emits its Close frame.
#[derive(Debug)]
pub(crate) struct CloseSignal(Arc<AtomicU16>);

impl CloseSignal {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU16::new(0)))
    }

    pub(crate) fn share(&self) -> Self {
        Self(Arc::clone(&self.0))
    }

    pub(crate) fn set_auth_timeout(&self) {
        self.0.store(AUTH_TIMEOUT_CLOSE_CODE, Ordering::Release);
    }

    fn take_frame(&self) -> Option<(u16, CloseFrame)> {
        let code = self.0.swap(0, Ordering::Acquire);
        if code == 0 {
            return None;
        }
        Some((
            code,
            CloseFrame {
                code: CloseCode::from(code),
                reason: Utf8Bytes::default(),
            },
        ))
    }
}

pub(crate) fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(MAX_RECORD)
        .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
}

pub(crate) struct Identity {
    pub(super) config: Arc<ServerConfig>,
    pub(super) public: [u8; 32],
}

impl Identity {
    pub(crate) fn open(auth_path: &Path) -> Result<Self> {
        let path = auth_path.with_extension("channel-ml-dsa-key");
        if !path.try_exists()? {
            let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
                .and_then(|key| key.to_pkcs8v1())
                .map_err(crypto_error)?;
            match crate::publication::publish(&path, key.as_ref(), true) {
                Ok(()) => {}
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let key = crate::publication::read_secret(&path, 8192, "gateway ML-DSA-65 signing key")?;
        let (config, public) = tls::server(key).map_err(crypto_error)?;
        Ok(Self { config, public })
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(Arc::clone(&self.config))
    }

    pub(crate) const fn pin(&self) -> [u8; 32] {
        self.public
    }

    #[expect(
        clippy::expect_used,
        reason = "fmt::Write for String never returns an error"
    )]
    pub(crate) fn credential(&self, secret: &str) -> String {
        let mut credential = String::from("m2.");
        for byte in self.public {
            write!(credential, "{byte:02x}").expect("writing to String cannot fail");
        }
        credential.push('.');
        credential.push_str(secret);
        credential
    }
}

fn crypto_error(error: impl std::fmt::Display) -> Error {
    Error::Protocol(format!(
        "encrypted gateway channel authentication failed: {error}"
    ))
}

pub(crate) fn credential_key(credential: &str) -> Result<[u8; 32]> {
    tls::credential_key(credential).ok_or_else(|| {
        Error::Invalid(
            "this WebSocket gateway requires a new pairing code with its encryption identity; pair again"
                .into(),
        )
    })
}

pub(crate) async fn connect<S>(
    socket: WebSocketStream<S>,
    pin: [u8; 32],
) -> Result<tokio_rustls::client::TlsStream<DuplexStream>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let config = tls::client(pin).map_err(crypto_error)?;
    let name = rustls::pki_types::ServerName::try_from("gateway.invalid").map_err(crypto_error)?;
    Ok(TlsConnector::from(config)
        .connect(name, byte_stream(socket, None))
        .await?)
}

/// Authenticate the gateway before exposing the stream to callers that pipeline
/// commands or disclose pairing metadata.
pub(crate) async fn verify_gateway<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut tokio_rustls::client::TlsStream<S>,
    credential: &str,
) -> Result<()> {
    let exporter = tls::exporter(stream.get_ref().1).map_err(crypto_error)?;
    let digest = crate::auth::credential_digest(credential)?;
    let mut request = [tls::PROOF_MARKER; 33];
    request[1..].copy_from_slice(&tls::proof(&digest, b"client", &exporter));
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(&request).await?;
        stream.flush().await?;
        let mut response = [0; 32];
        stream.read_exact(&mut response).await?;
        if tls::verify_proof(&digest, b"server", &exporter, &response) {
            Ok(())
        } else {
            Err(Error::Unauthorized)
        }
    })
    .await
    .map_err(crypto_error)?
}

/// A readiness probe verifies the upgrade only. Never accept any application or TLS data.
pub(crate) async fn finish_probe<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
) -> Result<()> {
    match socket.next().await.transpose().map_err(tunnel_error)? {
        Some(Message::Close(Some(frame))) if u16::from(frame.code) == 1000 => {
            socket.flush().await.map_err(tunnel_error)
        }
        _ => Err(Error::Protocol(
            "expected normal readiness close before TLS".into(),
        )),
    }
}

pub(super) fn byte_stream<S>(
    socket: WebSocketStream<S>,
    connection_id: Option<uuid::Uuid>,
) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    byte_stream_with_close_signal(socket, connection_id, None)
}

pub(crate) fn byte_stream_with_close_signal<S>(
    socket: WebSocketStream<S>,
    connection_id: Option<uuid::Uuid>,
    close_signal: Option<CloseSignal>,
) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tls, transport) = tokio::io::duplex(MAX_RECORD);
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        let result = forward_with_close_signal(socket, transport, close_signal).await;
        if let Some(connection_id) = connection_id {
            // The inner TLS stream only sees EOF. Never log peer-controlled close reasons.
            let (cause, code, io_kind) = match result {
                Ok((cause, code)) => (cause, code, None),
                Err(Error::Io(error)) => ("io_error", None, Some(error.kind())),
                Err(_) => ("protocol_error", None, None),
            };
            let age_ms = started.elapsed().as_millis();
            if cause == "local_stream_ended"
                || (cause == "peer_close" && matches!(code, Some(1000 | 1001)))
            {
                tracing::info!(%connection_id, cause, code, age_ms, "gateway_websocket_closed");
            } else {
                tracing::warn!(%connection_id, cause, code, ?io_kind, age_ms, "gateway_websocket_closed");
            }
        } else {
            tracing::debug!(?result, "gateway WebSocket closed");
        }
    });
    tls
}

#[cfg(test)]
pub(super) async fn forward<S: AsyncRead + AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    transport: DuplexStream,
) -> Result<(&'static str, Option<u16>)> {
    forward_with_close_signal(socket, transport, None).await
}

async fn forward_with_close_signal<S: AsyncRead + AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    transport: DuplexStream,
    close_signal: Option<CloseSignal>,
) -> Result<(&'static str, Option<u16>)> {
    let (mut outgoing, mut incoming) = socket.split();
    let (mut reader, mut writer) = tokio::io::split(transport);
    // Only control frames touch this counter; bulk data does not synchronize with the timer.
    let outstanding = AtomicU64::new(0);
    let flush = Notify::new();
    let sending = async {
        const HEARTBEAT: Duration = Duration::from_secs(30);
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut sequence = 0u64;
        let mut buf = vec![0; MAX_RECORD];
        loop {
            let mut local_close_code = None;
            let message = tokio::select! {
                biased;
                () = flush.notified() => {
                    let Ok(result) = tokio::time::timeout(WRITE_TIMEOUT, outgoing.flush()).await else {
                        return Ok(("write_timeout", None));
                    };
                    result.map_err(tunnel_error)?;
                    continue;
                }
                _ = heartbeat.tick() => {
                    sequence = sequence.wrapping_add(1);
                    if outstanding.swap(sequence, Ordering::Relaxed) != 0 {
                        return Ok(("pong_timeout", None));
                    }
                    Message::Ping(Bytes::copy_from_slice(&sequence.to_be_bytes()))
                }
                read = reader.read(&mut buf) => match read? {
                    0 => {
                        if let Some((code, frame)) =
                            close_signal.as_ref().and_then(CloseSignal::take_frame)
                        {
                            local_close_code = Some(code);
                            Message::Close(Some(frame))
                        } else {
                            Message::Close(None)
                        }
                    }
                    n => Message::Binary(Bytes::copy_from_slice(
                        buf.get(..n).ok_or_else(|| {
                            Error::Protocol("WebSocket read exceeded buffer".into())
                        })?,
                    )),
                }
            };
            let closed = message.is_close();
            let Ok(result) = tokio::time::timeout(WRITE_TIMEOUT, outgoing.send(message)).await
            else {
                return Ok(("write_timeout", None));
            };
            result.map_err(tunnel_error)?;
            if closed {
                let cause = if local_close_code == Some(AUTH_TIMEOUT_CLOSE_CODE) {
                    "auth_timeout"
                } else {
                    "local_stream_ended"
                };
                return Ok((cause, local_close_code));
            }
        }
    };
    let receiving = async {
        while let Some(msg) = incoming.next().await {
            if matches!(
                msg,
                Err(WebSocketError::Protocol(
                    ProtocolError::ResetWithoutClosingHandshake
                ))
            ) {
                return Ok(("missing_close_frame", None));
            }
            match msg.map_err(tunnel_error)? {
                Message::Binary(bytes) => writer.write_all(&bytes).await?,
                Message::Close(frame) => {
                    return Ok(("peer_close", frame.map(|f| u16::from(f.code))));
                }
                Message::Pong(bytes) => {
                    if let Ok(nonce) = <[u8; 8]>::try_from(bytes.as_ref()) {
                        let _matched = outstanding.compare_exchange(
                            u64::from_be_bytes(nonce),
                            0,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        );
                    }
                }
                Message::Ping(_) => flush.notify_one(),
                _ => {
                    return Err(Error::Protocol(
                        "unexpected WebSocket frame in encrypted tunnel".into(),
                    ));
                }
            }
        }
        Ok(("peer_eof", None))
    };
    tokio::select! {
        result = sending => result,
        result = receiving => result,
    }
}

fn tunnel_error(error: WebSocketError) -> Error {
    match error {
        WebSocketError::Io(error) => Error::Io(error),
        other => websocket_error(other),
    }
}
