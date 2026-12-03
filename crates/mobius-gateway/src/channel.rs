//! Pinned, post-quantum TLS 1.3 inside the relayed WebSocket.
pub(crate) use mobius::protocol::tls as policy;
pub(crate) mod tls;
use crate::wire::{WRITE_TIMEOUT, websocket_error};
use crate::{Error, Result};
use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
use futures_util::{SinkExt as _, StreamExt as _};
use rustls::ServerConfig;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};
pub(crate) const SUBPROTOCOL: &str = "mobius-wire-3-pq";
// One full-size TLS 1.3 ciphertext, including its five-byte record header.
pub(crate) const MAX_RECORD: usize = (1 << 14) + 256 + 5;
pub(crate) fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(MAX_RECORD)
        .max_message_size(Some(MAX_RECORD))
        .max_frame_size(Some(MAX_RECORD))
}

pub(crate) struct Identity {
    config: Arc<ServerConfig>,
    public: [u8; 32],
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
        Error::Invalid("this WebSocket gateway requires a new pairing code with its encryption identity; pair again".into())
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
        .connect(name, byte_stream(socket))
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

pub(crate) fn byte_stream<S>(socket: WebSocketStream<S>) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tls, transport) = tokio::io::duplex(MAX_RECORD);
    tokio::spawn(async move {
        if let Err(error) = forward(socket, transport).await {
            tracing::debug!(%error, "gateway WebSocket closed");
        }
    });
    tls
}

async fn forward<S: AsyncRead + AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    transport: DuplexStream,
) -> Result<()> {
    let (mut outgoing, mut incoming) = socket.split();
    let (mut reader, mut writer) = tokio::io::split(transport);
    // Only control frames touch this counter; bulk data does not synchronize with the timer.
    let outstanding = AtomicU64::new(0);
    let sending = async {
        const HEARTBEAT: Duration = Duration::from_secs(30);
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut sequence = 0u64;
        let mut buf = vec![0; MAX_RECORD];
        loop {
            let message = tokio::select! {
                biased;
                _ = heartbeat.tick() => {
                    sequence = sequence.wrapping_add(1);
                    if outstanding.swap(sequence, Ordering::Relaxed) != 0 {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut, "gateway WebSocket pong timed out",
                        )));
                    }
                    Message::Ping(sequence.to_be_bytes().to_vec().into())
                }
                read = reader.read(&mut buf) => match read? {
                    0 => Message::Close(None),
                    n => Message::binary(buf.get(..n).ok_or(Error::Unauthorized)?.to_vec()),
                }
            };
            let closed = message.is_close();
            tokio::time::timeout(WRITE_TIMEOUT, outgoing.send(message))
                .await
                .map_err(crypto_error)?
                .map_err(websocket_error)?;
            if closed {
                return Ok(());
            }
        }
    };
    let receiving = async {
        while let Some(msg) = incoming.next().await {
            match msg.map_err(websocket_error)? {
                Message::Binary(bytes) => writer.write_all(&bytes).await?,
                Message::Close(_) => break,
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
                Message::Ping(_) => {}
                _ => return Err(Error::Unauthorized),
            }
        }
        Ok(())
    };
    tokio::select! {
        result = sending => result,
        result = receiving => result,
    }
}
#[cfg(test)]
mod tests;
