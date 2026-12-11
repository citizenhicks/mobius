use mobius::backend::session_files::media_type;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use mobius::protocol::SessionFileReference;
use mobius_gateway::wire::{ClientMessage, ServerMessage};
use tokio::io::AsyncReadExt;
use tokio::sync::{Semaphore, TryAcquireError, oneshot};

const INVALID_UPLOAD_RESPONSE: &str = "gateway returned an invalid attachment upload response";
const CLIPBOARD_PREPARATION_BUSY: &str = "clipboard preparation is already in progress";

static CLIPBOARD_PREPARATION_GATE: Semaphore = Semaphore::const_new(1);

pub(super) type CopyResult = oneshot::Receiver<Result<(), String>>;

/// Native clipboard ownership lives on one worker, never on the terminal's input/render thread.
/// In particular Linux clipboard ownership must survive an individual copy call.
pub(super) fn copy_text(text: String) -> Result<CopyResult, String> {
    type Request = (String, oneshot::Sender<Result<(), String>>);
    static WORKER: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<Request>>> =
        std::sync::Mutex::new(None);
    let mut guard = WORKER
        .lock()
        .map_err(|error| format!("clipboard copy worker lock poisoned: {error}"))?;
    if guard.is_none() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Request>(1);
        std::thread::Builder::new()
            .name("mobius-clipboard-copy".into())
            .spawn(move || {
                let mut clipboard = None;
                for (text, reply) in rx {
                    let result = copy_with_handle(&mut clipboard, text);
                    let _discarded = reply.send(result);
                }
            })
            .map_err(|error| format!("could not start clipboard copy worker: {error}"))?;
        *guard = Some(tx);
    }
    let (tx, rx) = oneshot::channel();
    let send_result = guard
        .as_ref()
        .ok_or_else(|| "clipboard copy worker unavailable".to_owned())?
        .try_send((text, tx));
    if let Err(error) = send_result {
        return match error {
            std::sync::mpsc::TrySendError::Full(_) => Err("clipboard copy is busy".to_owned()),
            std::sync::mpsc::TrySendError::Disconnected(_) => {
                *guard = None;
                Err("clipboard copy worker stopped".to_owned())
            }
        };
    }
    drop(guard);
    Ok(rx)
}

fn copy_with_handle(
    clipboard: &mut Option<arboard::Clipboard>,
    text: String,
) -> Result<(), String> {
    let handle = match clipboard {
        Some(handle) => handle,
        None => clipboard.insert(
            arboard::Clipboard::new().map_err(|error| format!("clipboard unavailable: {error}"))?,
        ),
    };
    if let Err(error) = handle.set_text(text) {
        *clipboard = None;
        return Err(error.to_string());
    }
    Ok(())
}

/// OSC 52 is an unacknowledged request, not proof that the host clipboard changed.
pub(super) fn terminal_copy(text: &str) -> Result<String, String> {
    use base64::Engine as _;
    if text.is_empty() || text.len() > 100_000 {
        return Err("terminal copy needs 1–100000 bytes; select a smaller passage".into());
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let sequence = format!("\x1b]52;c;{encoded}\x07");
    if std::env::var_os("TMUX").is_some() {
        Ok(format!(
            "\x1bPtmux;{}\x1b\\",
            sequence.replace('\x1b', "\x1b\x1b")
        ))
    } else {
        Ok(sequence)
    }
}

pub(super) type ClipboardPreparation = oneshot::Receiver<Result<Vec<UploadCandidate>, String>>;

pub(super) fn prepare_clipboard() -> Result<ClipboardPreparation, String> {
    spawn_preparation(read_clipboard)
}

fn spawn_preparation(
    prepare: impl FnOnce() -> Result<Vec<UploadCandidate>, String> + Send + 'static,
) -> Result<ClipboardPreparation, String> {
    let permit = CLIPBOARD_PREPARATION_GATE
        .try_acquire()
        .map_err(|error| match error {
            TryAcquireError::NoPermits => CLIPBOARD_PREPARATION_BUSY.to_owned(),
            TryAcquireError::Closed => format!("clipboard preparation is unavailable: {error}"),
        })?;
    let (sender, receiver) = oneshot::channel();
    // ponytail: native clipboard calls are not cancellable; one detached worker is enough.
    std::thread::Builder::new()
        .name("mobius-clipboard-preparation".into())
        .spawn(move || {
            if let Err(discarded) = sender.send(prepare()) {
                // The session dropped the receiver and no longer wants this clipboard.
                drop(discarded);
            }
            drop(permit);
        })
        .map_err(|error| format!("could not start clipboard preparation: {error}"))?;
    Ok(receiver)
}

fn read_clipboard() -> Result<Vec<UploadCandidate>, String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|error| format!("clipboard unavailable: {error}"))?;
    let files = clipboard.get().file_list().unwrap_or_default();
    if !files.is_empty() {
        return files
            .iter()
            .map(|path| UploadCandidate::from_file(path))
            .collect();
    }

    let image = clipboard
        .get_image()
        .map_err(|error| format!("clipboard has no files or image: {error}"))?;
    Ok(vec![bitmap_candidate(
        image.width,
        image.height,
        image.bytes.as_ref(),
    )?])
}

fn bitmap_candidate(width: usize, height: usize, rgba: &[u8]) -> Result<UploadCandidate, String> {
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "clipboard image dimensions are too large".to_owned())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("clipboard image has invalid RGBA data".into());
    }
    let width =
        u32::try_from(width).map_err(|error| format!("clipboard image is too wide: {error}"))?;
    let height =
        u32::try_from(height).map_err(|error| format!("clipboard image is too tall: {error}"))?;
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(rgba, width, height, ColorType::Rgba8.into())
        .map_err(|error| format!("could not encode clipboard image: {error}"))?;
    UploadCandidate::from_bytes("clipboard.png", "image/png", png)
}

pub(super) struct UploadCandidate {
    name: String,
    size: u64,
    media_type: String,
    source: UploadSource,
}

impl UploadCandidate {
    fn from_file(path: &Path) -> Result<Self, String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect `{}`: {error}", path.display()))?;
        if !metadata.file_type().is_file() {
            return Err(format!("`{}` is not a regular file", path.display()));
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("`{}` has a non-UTF-8 filename", path.display()))?
            .to_owned();
        let file = std::fs::File::open(path)
            .map_err(|error| format!("cannot open `{}`: {error}", path.display()))?;
        let opened = file
            .metadata()
            .map_err(|error| format!("cannot inspect `{}`: {error}", path.display()))?;
        if !opened.is_file() || opened.len() != metadata.len() {
            return Err(format!("`{}` changed while being attached", path.display()));
        }
        let media_type = media_type(&name).to_owned();
        Ok(Self {
            name,
            size: metadata.len(),
            media_type,
            source: UploadSource::File {
                file: tokio::fs::File::from_std(file),
                offset: 0,
            },
        })
    }

    fn from_bytes(name: &str, media_type: &str, bytes: Vec<u8>) -> Result<Self, String> {
        let size = u64::try_from(bytes.len())
            .map_err(|error| format!("attachment is too large: {error}"))?;
        Ok(Self {
            name: name.into(),
            size,
            media_type: media_type.into(),
            source: UploadSource::Bytes { bytes, offset: 0 },
        })
    }
}

enum UploadSource {
    File { file: tokio::fs::File, offset: u64 },
    Bytes { bytes: Vec<u8>, offset: usize },
}

impl UploadSource {
    fn offset(&self) -> u64 {
        match self {
            Self::File { offset, .. } => *offset,
            Self::Bytes { offset, .. } => u64::try_from(*offset).unwrap_or(u64::MAX),
        }
    }

    async fn read(&mut self, length: usize) -> Result<Vec<u8>, String> {
        match self {
            Self::File { file, offset } => {
                let mut bytes = vec![0; length];
                file.read_exact(&mut bytes)
                    .await
                    .map_err(|error| format!("could not read attachment: {error}"))?;
                *offset = offset
                    .checked_add(u64::try_from(length).unwrap_or(u64::MAX))
                    .ok_or_else(|| "attachment offset overflowed".to_owned())?;
                Ok(bytes)
            }
            Self::Bytes { bytes, offset } => {
                let end = offset
                    .checked_add(length)
                    .filter(|end| *end <= bytes.len())
                    .ok_or_else(|| "clipboard image ended unexpectedly".to_owned())?;
                let chunk = bytes
                    .get(*offset..end)
                    .ok_or_else(|| "clipboard image ended unexpectedly".to_owned())?
                    .to_vec();
                *offset = end;
                Ok(chunk)
            }
        }
    }
}

enum UploadPhase {
    Begin,
    Chunk {
        upload_id: String,
        max_chunk_bytes: usize,
    },
    Finish,
}

struct ActiveUpload {
    name: String,
    size: u64,
    source: UploadSource,
    /// The request whose response advances this upload.
    request_id: Arc<str>,
    phase: UploadPhase,
}

#[derive(Default)]
pub(super) struct ClipboardUploads {
    queued: VecDeque<UploadCandidate>,
    current: Option<ActiveUpload>,
}

pub(super) struct UploadAdvance {
    pub(super) attachment: Option<SessionFileReference>,
    pub(super) message: Option<ClientMessage>,
}

impl ClipboardUploads {
    pub(super) fn is_active(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn start(
        &mut self,
        candidates: Vec<UploadCandidate>,
        session_id: &mobius::SessionId,
    ) -> Result<ClientMessage, String> {
        if self.is_active() {
            return Err("an attachment upload is already in progress".into());
        }
        if candidates.is_empty() {
            return Err("clipboard has no files or image".into());
        }
        self.queued = candidates.into();
        self.begin_next(session_id)
            .ok_or_else(|| "clipboard has no files or image".into())
    }

    pub(super) fn abort(&mut self) {
        self.current = None;
        self.queued.clear();
    }

    /// Whether `message` answers the active upload's pending request.
    pub(super) fn claims(&self, message: &ServerMessage) -> bool {
        let Some(current) = self.current.as_ref() else {
            return false;
        };
        match message {
            ServerMessage::Rejected { request_id, .. }
            | ServerMessage::SessionFileUploadReady { request_id, .. }
            | ServerMessage::SessionFileUploadChunkAccepted { request_id, .. }
            | ServerMessage::SessionFileUploadCompleted { request_id, .. } => {
                **request_id == *current.request_id
            }
            _ => false,
        }
    }

    /// Advances the active upload with a message it [claims](Self::claims).
    pub(super) async fn handle(
        &mut self,
        message: ServerMessage,
        session_id: &mobius::SessionId,
    ) -> Result<UploadAdvance, String> {
        let current = self
            .current
            .as_mut()
            .ok_or_else(|| "attachment upload is not active".to_owned())?;
        let result = match (message, &mut current.phase) {
            (ServerMessage::Rejected { message, .. }, _) => {
                Err(format!("could not attach `{}`: {message}", current.name))
            }
            (
                ServerMessage::SessionFileUploadReady {
                    upload_id,
                    max_chunk_bytes,
                    ..
                },
                UploadPhase::Begin,
            ) => {
                let wire_upload_id = upload_id.clone(); // rules-allow: the first chunk message and the pending phase both need the gateway's new upload id
                self.next_transfer(session_id, wire_upload_id, upload_id, max_chunk_bytes)
                    .await
            }
            (
                ServerMessage::SessionFileUploadChunkAccepted {
                    upload_id: wire_upload_id,
                    ..
                },
                UploadPhase::Chunk {
                    upload_id,
                    max_chunk_bytes,
                },
            ) => {
                let max_chunk_bytes = *max_chunk_bytes;
                let upload_id = std::mem::take(upload_id);
                self.next_transfer(session_id, wire_upload_id, upload_id, max_chunk_bytes)
                    .await
            }
            (ServerMessage::SessionFileUploadCompleted { file, .. }, UploadPhase::Finish) => {
                self.current = None;
                Ok(UploadAdvance {
                    attachment: Some(file),
                    message: self.begin_next(session_id),
                })
            }
            _ => Err(INVALID_UPLOAD_RESPONSE.into()),
        };
        if result.is_err() {
            self.abort();
        }
        result
    }

    fn begin_next(&mut self, session_id: &mobius::SessionId) -> Option<ClientMessage> {
        let UploadCandidate {
            name,
            size,
            media_type,
            source,
        } = self.queued.pop_front()?;
        let request_id = crate::fresh_id();
        let message = ClientMessage::BeginSessionFileUpload {
            request_id: Arc::clone(&request_id),
            session_id: session_id.share(),
            name: name.clone(), // rules-allow: a rejection names the file after this message is sent
            size,
            media_type,
        };
        self.current = Some(ActiveUpload {
            name,
            size,
            source,
            request_id,
            phase: UploadPhase::Begin,
        });
        Some(message)
    }

    /// Sends the next chunk read from the source, or finishes once it is exhausted.
    async fn next_transfer(
        &mut self,
        session_id: &mobius::SessionId,
        wire_upload_id: String,
        upload_id: String,
        max_chunk_bytes: usize,
    ) -> Result<UploadAdvance, String> {
        let current = self
            .current
            .as_mut()
            .ok_or_else(|| "attachment upload is not active".to_owned())?;
        let request_id = crate::fresh_id();
        current.request_id = Arc::clone(&request_id);
        let offset = current.source.offset();
        let remaining = current.size.saturating_sub(offset);
        let message = if remaining == 0 {
            current.phase = UploadPhase::Finish;
            ClientMessage::FinishSessionFileUpload {
                request_id,
                session_id: session_id.share(),
                upload_id: wire_upload_id,
            }
        } else {
            let length = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(max_chunk_bytes);
            let data = current.source.read(length).await?;
            current.phase = UploadPhase::Chunk {
                upload_id,
                max_chunk_bytes,
            };
            ClientMessage::UploadSessionFileChunk {
                request_id,
                session_id: session_id.share(),
                upload_id: wire_upload_id,
                offset,
                data,
            }
        };
        Ok(UploadAdvance {
            attachment: None,
            message: Some(message),
        })
    }
}

#[cfg(test)]
mod tests;
