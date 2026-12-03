use super::{
    AsyncRead, AsyncWrite, DeserializeOwned, Duration, Error, MAX_FRAME_BYTES, Result, Serialize,
    ServerFrame, WIRE, WRITE_TIMEOUT, WebSocketError,
};
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;

/// An immutable session frame shared by replay and live subscribers.
#[derive(Debug, Clone)]
pub(crate) struct SharedFrame {
    frame: std::sync::Arc<ServerFrame>,
    payload: Option<std::sync::Arc<[u8]>>,
}

impl SharedFrame {
    pub(crate) fn new(frame: ServerFrame) -> Self {
        Self {
            frame: std::sync::Arc::new(frame),
            payload: None,
        }
    }

    pub(crate) fn encoded(frame: ServerFrame) -> Result<Self> {
        let payload = encode_frame(&frame)?;
        Ok(Self {
            frame: std::sync::Arc::new(frame),
            payload: Some(payload.into()),
        })
    }

    #[expect(
        clippy::expect_used,
        reason = "replay frames are always built by `encoded`, which stores the payload"
    )]
    pub(crate) fn encoded_len(&self) -> usize {
        self.payload
            .as_ref()
            .expect("replay frames are encoded")
            .len()
            - 4
    }

    pub(crate) async fn write(&self, writer: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        match &self.payload {
            Some(payload) => write_encoded(writer, payload).await,
            None => write_frame(writer, &*self.frame).await,
        }
    }
}

impl std::ops::Deref for SharedFrame {
    type Target = ServerFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

/// Cancellation-safe reader for length-prefixed gateway frames.
#[derive(Debug)]
pub struct FrameReader<R> {
    reader: R,
    buffer: Vec<u8>,
}

impl<R> FrameReader<R> {
    /// Wraps one transport reader and retains partial frames between reads.
    pub const fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
        }
    }
}

/// Reads one length-prefixed JSON value, returning `None` only for a clean EOF.
/// # Errors
///
/// Returns an error if the resource cannot be read, decoded, or validated.
pub async fn read_frame<T>(reader: &mut FrameReader<impl AsyncRead + Unpin>) -> Result<Option<T>>
where
    T: DeserializeOwned,
{
    read_frame_with_limit(reader, MAX_FRAME_BYTES).await
}

pub(crate) async fn read_frame_with_limit<T>(
    reader: &mut FrameReader<impl AsyncRead + Unpin>,
    max_bytes: usize,
) -> Result<Option<T>>
where
    T: DeserializeOwned,
{
    loop {
        let needed = if let Some(prefix) = reader.buffer.first_chunk::<4>() {
            let length = usize::try_from(u32::from_be_bytes(*prefix)).map_err(|error| {
                Error::Protocol(format!("frame length is unsupported: {error}"))
            })?;
            if length == 0 || length > max_bytes {
                return Err(Error::Protocol(format!(
                    "frame length must be 1–{max_bytes} bytes"
                )));
            }
            let frame_end = 4 + length;
            if let Some(payload) = reader.buffer.get(4..frame_end) {
                let frame = serde_json::from_slice(payload)?;
                reader.buffer.clear();
                // Reuse ordinary frames without pinning bulk-transfer memory for idle clients.
                if reader.buffer.capacity() > 64 * 1024 {
                    reader.buffer = Vec::new();
                }
                return Ok(Some(frame));
            }
            frame_end - reader.buffer.len()
        } else {
            4 - reader.buffer.len()
        };
        let mut chunk = [0_u8; 8 * 1024];
        let chunk_bytes = needed.min(chunk.len());
        let read = reader
            .reader
            .read(chunk.get_mut(..chunk_bytes).unwrap_or_default())
            .await?;
        if read == 0 {
            if reader.buffer.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        reader.buffer.extend_from_slice(
            chunk
                .get(..read)
                .ok_or_else(|| Error::Protocol("frame read overflowed its buffer".into()))?,
        );
    }
}

/// Reads one raw length-prefixed binary frame, returning `None` when the declared
/// length is zero or exceeds `max_bytes`.
pub(crate) async fn read_raw_frame(
    reader: &mut (impl AsyncRead + Unpin),
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let size = usize::try_from(reader.read_u32().await?).unwrap_or(usize::MAX);
    if size == 0 || size > max_bytes {
        return Ok(None);
    }
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).await?;
    Ok(Some(bytes))
}

/// Writes one raw 4-byte length-prefixed binary frame and flushes the writer.
pub(crate) async fn write_raw_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
) -> Result<()> {
    let size = u32::try_from(bytes.len()).map_err(|error| {
        Error::Protocol(format!("encoded frame length is unsupported: {error}"))
    })?;
    writer.write_u32(size).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Writes one bounded length-prefixed JSON value.
/// Discard the connection after a write error: the frame may be partially written.
/// # Errors
///
/// Returns an error if the value cannot be encoded or persisted.
#[expect(
    clippy::future_not_send,
    reason = "generic over the caller's writer and value; the future is Send whenever they are"
)]
pub async fn write_frame<T>(writer: &mut (impl AsyncWrite + Unpin), value: &T) -> Result<()>
where
    T: Serialize,
{
    let encoded = encode_frame(value)?;
    write_encoded(writer, &encoded).await
}

fn encode_frame(value: &impl Serialize) -> Result<Vec<u8>> {
    encode_bounded_frame(value)?
        .ok_or_else(|| Error::Protocol(format!("encoded frame must be 1–{MAX_FRAME_BYTES} bytes")))
}

pub(crate) fn encode_bounded_frame(value: &impl Serialize) -> Result<Option<Vec<u8>>> {
    let Some(written) = mobius::bounded_json::write_within(vec![0; 4], value, MAX_FRAME_BYTES)?
    else {
        return Ok(None);
    };
    let mut encoded = written.writer;
    if written.len == 0 {
        return Ok(None);
    }
    let length = u32::try_from(written.len).map_err(|error| {
        Error::Protocol(format!("encoded frame length is unsupported: {error}"))
    })?;
    if let Some(prefix) = encoded.first_chunk_mut::<4>() {
        *prefix = length.to_be_bytes();
    }
    Ok(Some(encoded))
}

pub(crate) async fn write_encoded(
    writer: &mut (impl AsyncWrite + Unpin),
    encoded: &[u8],
) -> Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, async {
        writer.write_all(encoded).await?;
        writer.flush().await
    })
    .await
    .map_err(|elapsed| std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed))??;
    Ok(())
}

pub(crate) fn websocket_error(error: WebSocketError) -> Error {
    let kind = match error {
        WebSocketError::Io(error) => {
            return Error::Protocol(format!("WebSocket I/O failure: {:?}", error.kind()));
        }
        WebSocketError::Http(response) => {
            return Error::WebSocketUpgrade {
                status: response.status().as_u16(),
                retry_after: retry_after(response.headers()),
            };
        }
        error => mobius::backend::websocket_error_kind(&error),
    };
    Error::Protocol(format!("WebSocket {kind} failure"))
}

fn retry_after(headers: &tokio_tungstenite::tungstenite::http::HeaderMap) -> Option<Duration> {
    let values = headers.get_all("retry-after");
    if values.iter().count() != 1 {
        return None;
    }
    let value = values
        .iter()
        .next()?
        .to_str()
        .ok()?
        .trim_matches([' ', '\t']);
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = value.parse::<u32>().ok()?;
    (seconds > 0).then(|| Duration::from_secs(u64::from(seconds)))
}

/// Rejects frames from incompatible clients before interpreting their message.
/// # Errors
///
/// Returns an error if the supplied value is invalid.
pub fn validate_wire(version: u16) -> Result<()> {
    validate_versions(version, WIRE)
}

pub(crate) fn validate_versions(client: u16, gateway: u16) -> Result<()> {
    if client == gateway {
        return Ok(());
    }
    let update = if client < gateway {
        "client"
    } else {
        "gateway"
    };
    Err(Error::Protocol(format!(
        "incompatible versions (client wire-{client}, gateway wire-{gateway}); update the {update} to connect"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct WriteCalls(Vec<Vec<u8>>);

    impl AsyncWrite for WriteCalls {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.0.push(bytes.to_vec());
            std::task::Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn frame_prefix_and_payload_reach_the_writer_together() {
        let mut writer = WriteCalls::default();
        write_frame(&mut writer, &"text").await.unwrap();
        assert_eq!(writer.0, [b"\0\0\0\x06\"text\"".to_vec()]);
    }

    #[tokio::test]
    async fn completed_bulk_frames_do_not_pin_peak_memory_on_idle_connections() {
        let payload = "x".repeat(MAX_FRAME_BYTES - 2);
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &payload).await.unwrap();
        write_frame(&mut bytes, &"next").await.unwrap();
        let mut reader = FrameReader::new(bytes.as_slice());
        assert_eq!(
            read_frame::<String>(&mut reader).await.unwrap(),
            Some(payload)
        );
        eprintln!(
            "frame-reader retained bytes after 50 MiB frame: {}",
            reader.buffer.capacity()
        );
        assert!(reader.buffer.capacity() <= 64 * 1024);
        assert_eq!(
            read_frame::<String>(&mut reader).await.unwrap().as_deref(),
            Some("next")
        );
    }
}
