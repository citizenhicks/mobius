use crate::SessionId;
use std::collections::BTreeMap;
use std::mem::DropGuard;
use std::time::Duration;

use crate::middleware::FrontendEventSink;
use crate::protocol::{
    FrontendActionListItem, FrontendEvent, FrontendListItemState, FrontendSlot, FrontendSymbol,
    FrontendWidget, FrontendWidgetContent,
};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{
    CommandMode, CommandOutput, CommandOutputSink, CommandStream, NetworkAccess, SandboxBackend,
    SandboxMode,
};
use crate::{Error, Result};

/// Session footer widget reporting the sandbox's active commands.
pub const RUNNING_COMMANDS_WIDGET: &str = "running-commands";

/// Identifies this sandbox's command list, not another capability's widget with the same ID.
pub fn is_running_commands_widget(capability: &str, widget: &FrontendWidget) -> bool {
    capability == super::MANIFEST.id && widget.id.as_ref() == RUNNING_COMMANDS_WIDGET
}

const MAX_POLL_OUTPUT_BYTES: usize = 6_000;
const MAX_ERROR_BYTES: usize = 512;
const MAX_NOTICE_COMMAND_BYTES: usize = 200;
const HELD: u8 = 1;
const FINISHED: u8 = 2;
const MAX_RECENT_RESULTS: usize = 8;
const USER_STOP: u8 = 8;
pub(super) const STOP_COMMAND: &str = "stop_command";
const SHOW_AFTER: Duration = Duration::from_millis(250);

/// Receives the command ID and notice of a finished command whose ID the model holds.
pub(super) type BackgroundListener = Arc<dyn Fn(&str, String) + Send + Sync>;

struct SessionListener {
    notice: BackgroundListener,
    frontend: FrontendEventSink,
    rows: Mutex<Vec<FrontendActionListItem>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundCommandStatus {
    Running,
    Exited,
    Failed,
    Stopped,
}

impl BackgroundCommandStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug)]
pub(crate) struct BackgroundCommandPoll {
    pub(crate) command_id: Option<String>,
    pub(crate) status: BackgroundCommandStatus,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
}

pub(crate) struct BackgroundCommandSummary {
    pub(crate) command_id: Arc<str>,
    pub(crate) status: &'static str,
    pub(crate) command: Arc<str>,
    pub(crate) elapsed_ms: u64,
}

pub(super) struct BackgroundCommands {
    limit: usize,
    listeners: Mutex<BTreeMap<SessionId, Arc<SessionListener>>>,
    entries: Mutex<BTreeMap<Arc<str>, Entry>>,
}

impl Default for BackgroundCommands {
    fn default() -> Self {
        Self::new(super::default_background_command_limit())
    }
}

struct Entry {
    owner: SessionId,
    started: std::time::Instant,
    preview: Arc<str>,
    // Shared with the command task, which notifies only once the model holds the ID.
    state: Arc<AtomicU8>,
    output: Arc<Mutex<BufferedOutput>>,
    updates: Arc<watch::Sender<u64>>,
    task: JoinHandle<Result<CommandOutput>>,
}

// Until its ID reaches the caller, cancellation must not leave a command running.
pub(super) struct StartingCommand<'a> {
    commands: &'a BackgroundCommands,
    id: Arc<str>,
    completion: oneshot::Receiver<()>,
    preview: String,
    state: Arc<AtomicU8>,
    listener: Option<Arc<SessionListener>>,
    delivered: bool,
}

impl StartingCommand<'_> {
    pub(super) async fn wait(
        mut self,
        owner: &SessionId,
        initial_wait: std::time::Duration,
    ) -> Result<BackgroundCommandPoll> {
        // Fast foreground commands never flash a pill or broadcast the chat catalog.
        let delay = initial_wait.min(SHOW_AFTER);
        let deadline = tokio::time::Instant::now() + initial_wait;
        if tokio::time::timeout(delay, &mut self.completion)
            .await
            .is_err()
        {
            if let Some(listener) = &self.listener
                && let Err(error) =
                    listener.started(&self.id, std::mem::take(&mut self.preview), &self.state)
            {
                tracing::warn!(%error, "running command could not be displayed");
            }
            if initial_wait > delay {
                let _elapsed = tokio::time::timeout_at(deadline, &mut self.completion).await;
            }
        }
        let output = self.commands.poll(owner, &self.id).await?;
        self.delivered = true;
        Ok(output)
    }
}

impl Drop for StartingCommand<'_> {
    fn drop(&mut self) {
        if !self.delivered
            && let Ok(mut entries) = self.commands.entries.lock()
            && let Some(entry) = entries.remove(&self.id)
        {
            entry.task.abort();
        }
    }
}

#[derive(Default)]
struct BufferedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    saw_output: bool,
}

impl BackgroundCommands {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            listeners: Mutex::new(BTreeMap::new()),
            entries: Mutex::default(),
        }
    }

    pub(super) fn listen(
        &self,
        owner: &SessionId,
        notice: BackgroundListener,
        frontend: FrontendEventSink,
    ) -> Result<()> {
        self.listeners.lock().map_err(state_error)?.insert(
            owner.share(),
            Arc::new(SessionListener {
                notice,
                frontend,
                rows: Mutex::default(),
            }),
        );
        Ok(())
    }

    pub(super) fn limit(&self) -> usize {
        self.limit
    }

    pub(super) fn has_owner(&self, owner: &SessionId) -> Result<bool> {
        Ok(self
            .entries
            .lock()
            .map_err(state_error)?
            .values()
            .any(|entry| &entry.owner == owner && !entry.task.is_finished()))
    }

    pub(super) fn list(&self, owner: &SessionId) -> Result<Vec<BackgroundCommandSummary>> {
        let entries = self.entries.lock().map_err(state_error)?;
        Ok(entries
            .iter()
            .filter(|(_, entry)| {
                &entry.owner == owner && entry.state.load(Ordering::Relaxed) & HELD != 0
            })
            .map(|(id, entry)| {
                let state = entry.state.load(Ordering::Relaxed);
                let running = !entry.task.is_finished() && state & (FINISHED | USER_STOP) == 0;
                BackgroundCommandSummary {
                    command_id: Arc::clone(id),
                    status: if running { "running" } else { "finished" },
                    command: Arc::clone(&entry.preview),
                    elapsed_ms: u64::try_from(entry.started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                }
            })
            .collect())
    }

    pub(super) fn start(
        &self,
        owner: &SessionId,
        backend: Arc<dyn SandboxBackend>,
        command: String,
        sandbox_mode: SandboxMode,
        network_access: NetworkAccess,
        observer: CommandOutputSink,
    ) -> Result<StartingCommand<'_>> {
        let listener = self
            .listeners
            .lock()
            .map_err(state_error)?
            .get(owner)
            .map(Arc::clone);
        let mut entries = self.entries.lock().map_err(state_error)?;
        if entries.len() >= self.limit {
            // Never evict a result before its initial wait has returned it to the caller.
            let oldest = entries
                .values()
                .filter(|entry| {
                    entry.state.load(Ordering::Relaxed) & HELD != 0 && entry.task.is_finished()
                })
                .map(|entry| entry.started)
                .min();
            let Some(oldest) = oldest else {
                let own = entries
                    .iter()
                    .filter(|(_, entry)| &entry.owner == owner)
                    .map(|(id, _)| &**id)
                    .collect::<Vec<_>>();
                return Err(Error::Sandbox(format!(
                    "background command limit {} reached; stop a command you no longer need, or wait for one to finish, then retry. {}",
                    self.limit,
                    if own.is_empty() {
                        "None of the running commands belong to this chat.".into()
                    } else {
                        format!("Your commands: {}", own.join(", "))
                    }
                )));
            };
            entries
                .extract_if(.., |_, entry| {
                    entry.state.load(Ordering::Relaxed) & HELD != 0
                        && entry.started == oldest
                        && entry.task.is_finished()
                })
                .next();
        }
        let id = loop {
            let candidate = Uuid::new_v4().to_string();
            if !entries.contains_key(candidate.as_str()) {
                break Arc::<str>::from(candidate);
            }
        };
        let output = Arc::new(Mutex::new(BufferedOutput::default()));
        let (updates_tx, _) = watch::channel(0_u64);
        let updates = Arc::new(updates_tx);
        let streamed = Arc::clone(&output);
        let output_updates = Arc::clone(&updates);
        let sink = CommandOutputSink::new(move |stream, bytes| {
            if let Ok(mut output) = streamed.lock() {
                output.push(stream, bytes);
            }
            if !bytes.is_empty() {
                output_updates.send_modify(|version| *version = version.wrapping_add(1));
            }
            observer.write(stream, bytes);
        });
        let (finished, completion) = oneshot::channel();
        let state = Arc::new(AtomicU8::new(0));
        let task_state = Arc::clone(&state);
        let task_id = Arc::clone(&id);
        let task_updates = Arc::clone(&updates);
        // The transcript retains the complete script. Cap the text carried in live lists.
        let prefix = crate::truncate_utf8(&command, 1024);
        let preview = if prefix.len() == command.len() {
            prefix.into()
        } else {
            format!("{prefix}…")
        };
        let entry_preview: Arc<str> = Arc::from(preview.as_str());
        let activity = listener.as_ref().map(|listener| {
            let listener = Arc::clone(listener);
            let id = Arc::clone(&id);
            // Aborts and panics must dismiss the pill just like a normal exit.
            let state = Arc::clone(&state);
            let guard_updates = Arc::clone(&updates);
            DropGuard::new(
                None,
                move |result: Option<(FrontendListItemState, String)>| {
                    let previous = state.fetch_or(FINISHED, Ordering::Relaxed);
                    guard_updates.send_modify(|version| *version = version.wrapping_add(1));
                    if previous & (USER_STOP | HELD | FINISHED) == (USER_STOP | HELD) {
                        let text = super::text::DEFINITION
                            .background_command_stopped
                            .replace("{id}", &id);
                        (listener.notice)(&id, text);
                    }
                    let (status, detail) = match result {
                        Some((status, detail)) => (status, Some(detail)),
                        None if std::thread::panicking() => (FrontendListItemState::Failed, None),
                        None => (FrontendListItemState::Interrupted, None),
                    };
                    if let Err(error) = listener.finished(&id, status, detail) {
                        tracing::warn!(%error, "command result could not be displayed");
                    }
                },
            )
        });
        let notice = listener
            .as_ref()
            .map(|listener| Arc::clone(&listener.notice));
        let task = tokio::spawn(async move {
            let mut activity = activity;
            let result = backend
                .execute(
                    &command,
                    sandbox_mode,
                    network_access,
                    CommandMode::Background,
                    sink,
                )
                .await;
            // One atomic handoff chooses either a final poll result or a later completion notice.
            let held = task_state.fetch_or(FINISHED, Ordering::Relaxed) & HELD != 0;
            task_updates.send_modify(|version| *version = version.wrapping_add(1));
            if let Some(activity) = &mut activity {
                let (status, detail) = command_outcome(&result);
                if let Some(listener) = notice
                    && held
                {
                    listener(&task_id, completion_notice(&task_id, &command, &detail));
                }
                **activity = Some((status, detail));
            }
            if finished.send(()).is_err() {
                tracing::trace!("background command finished after its initial wait ended");
            }
            result
        });
        entries.insert(
            Arc::clone(&id),
            Entry {
                owner: owner.share(),
                started: std::time::Instant::now(),
                preview: entry_preview,
                state: Arc::clone(&state),
                output,
                updates,
                task,
            },
        );
        drop(entries);
        Ok(StartingCommand {
            commands: self,
            id,
            completion,
            preview,
            state,
            listener,
            delivered: false,
        })
    }

    pub(super) async fn poll(&self, owner: &SessionId, id: &str) -> Result<BackgroundCommandPoll> {
        self.poll_wait(owner, id, Duration::ZERO).await
    }

    pub(super) async fn poll_wait(
        &self,
        owner: &SessionId,
        id: &str,
        wait: Duration,
    ) -> Result<BackgroundCommandPoll> {
        enum PollStep {
            Ready(Arc<Mutex<BufferedOutput>>),
            Completed(Entry),
            Wait(tokio::time::Instant, watch::Receiver<u64>),
        }

        let deadline = (!wait.is_zero()).then(|| tokio::time::Instant::now() + wait);
        loop {
            let step = {
                let mut entries = self.entries.lock().map_err(state_error)?;
                let entry = owned_entry(&entries, owner, id)?;
                // Subscribe before checking state/output so concurrent output or exit cannot be missed.
                let receiver = deadline.map(|_| entry.updates.subscribe());
                let running = !entry.task.is_finished()
                    && entry.state.load(Ordering::Relaxed) & USER_STOP == 0
                    && entry.state.fetch_or(HELD, Ordering::Relaxed) & FINISHED == 0;
                if running {
                    let output = Arc::clone(&entry.output);
                    drop(entries);
                    let has_pending = output.lock().map_err(state_error)?.has_pending();
                    if let (Some(end), Some(receiver)) = (
                        deadline.filter(|end| !has_pending && tokio::time::Instant::now() < *end),
                        receiver,
                    ) {
                        PollStep::Wait(end, receiver)
                    } else {
                        PollStep::Ready(output)
                    }
                } else {
                    let entry = entries
                        .remove(id)
                        .ok_or_else(|| unknown(&entries, owner, id))?;
                    drop(entries);
                    PollStep::Completed(entry)
                }
            };
            match step {
                PollStep::Ready(output) => return poll_running(id, &output),
                PollStep::Completed(entry) => return completed(entry).await,
                PollStep::Wait(end, mut receiver) => {
                    let _waited = tokio::time::timeout_at(end, receiver.changed()).await;
                }
            }
        }
    }

    // The waiting tool still owns its result, including output produced before a user stop.
    pub(super) fn request_user_stop(&self, owner: &SessionId, id: &str) -> Result<()> {
        let entries = self.entries.lock().map_err(state_error)?;
        let entry = owned_entry(&entries, owner, id)?;
        entry.state.fetch_or(USER_STOP, Ordering::Relaxed);
        entry.task.abort();
        entry
            .updates
            .send_modify(|version| *version = version.wrapping_add(1));
        drop(entries);
        Ok(())
    }

    pub(super) async fn stop(&self, owner: &SessionId, id: &str) -> Result<BackgroundCommandPoll> {
        let entry = {
            let mut entries = self.entries.lock().map_err(state_error)?;
            owned_entry(&entries, owner, id)?;
            entries
                .remove(id)
                .ok_or_else(|| unknown(&entries, owner, id))?
        };
        entry.task.abort();
        completed(entry).await
    }

    pub(super) async fn shutdown(&self, owner: &SessionId) -> Result<()> {
        self.listeners.lock().map_err(state_error)?.remove(owner);
        let entries = {
            let mut entries = self.entries.lock().map_err(state_error)?;
            entries
                .extract_if(.., |_, entry| &entry.owner == owner)
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>()
        };
        for entry in &entries {
            entry.task.abort();
        }
        for entry in entries {
            match entry.task.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::debug!(%error, "background command failed before shutdown");
                }
                Err(error) if error.is_cancelled() => {}
                Err(error) => tracing::warn!(%error, "background command task failed on shutdown"),
            }
        }
        Ok(())
    }
}

impl Drop for BackgroundCommands {
    fn drop(&mut self) {
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.values() {
                entry.task.abort();
            }
        }
    }
}

impl BufferedOutput {
    const fn has_pending(&self) -> bool {
        !self.stdout.is_empty() || !self.stderr.is_empty() || self.truncated
    }

    fn push(&mut self, stream: CommandStream, bytes: &[u8]) {
        self.saw_output |= !bytes.is_empty();
        let remaining = MAX_POLL_OUTPUT_BYTES
            .saturating_sub(self.stdout.len().saturating_add(self.stderr.len()));
        let (kept, dropped) = bytes.split_at(bytes.len().min(remaining));
        match stream {
            CommandStream::Stdout => self.stdout.extend_from_slice(kept),
            CommandStream::Stderr => self.stderr.extend_from_slice(kept),
        }
        self.truncated |= !dropped.is_empty();
    }

    fn take(&mut self) -> TakenOutput {
        TakenOutput {
            stdout: String::from_utf8_lossy_owned(std::mem::take(&mut self.stdout)),
            stderr: String::from_utf8_lossy_owned(std::mem::take(&mut self.stderr)),
            truncated: std::mem::take(&mut self.truncated),
            saw_output: self.saw_output,
        }
    }
}

struct TakenOutput {
    stdout: String,
    stderr: String,
    truncated: bool,
    saw_output: bool,
}

impl TakenOutput {
    fn into_poll(self, status: BackgroundCommandStatus) -> BackgroundCommandPoll {
        BackgroundCommandPoll {
            command_id: None,
            status,
            exit_code: None,
            stdout: self.stdout,
            stderr: self.stderr,
            truncated: self.truncated,
            error: None,
        }
    }
}

fn poll_running(id: &str, output: &Arc<Mutex<BufferedOutput>>) -> Result<BackgroundCommandPoll> {
    Ok(BackgroundCommandPoll {
        command_id: Some(id.into()),
        ..take_output(output)?.into_poll(BackgroundCommandStatus::Running)
    })
}

async fn completed(entry: Entry) -> Result<BackgroundCommandPoll> {
    let result = entry.task.await;
    finish(&entry.output, result)
}

fn finish(
    output: &Arc<Mutex<BufferedOutput>>,
    result: std::result::Result<Result<CommandOutput>, tokio::task::JoinError>,
) -> Result<BackgroundCommandPoll> {
    let mut output = take_output(output)?;
    match result {
        Ok(Ok(command)) => {
            if !output.saw_output {
                output.stdout = command.stdout;
                output.stderr = command.stderr;
            }
            Ok(BackgroundCommandPoll {
                exit_code: Some(command.exit_code),
                ..output.into_poll(BackgroundCommandStatus::Exited)
            })
        }
        Ok(Err(error)) => {
            let error = error.to_string();
            output.truncated |= error.len() > MAX_ERROR_BYTES;
            Ok(BackgroundCommandPoll {
                error: Some(crate::truncate_utf8(&error, MAX_ERROR_BYTES).into()),
                ..output.into_poll(BackgroundCommandStatus::Failed)
            })
        }
        Err(error) if error.is_cancelled() => {
            Ok(output.into_poll(BackgroundCommandStatus::Stopped))
        }
        Err(_) => Ok(BackgroundCommandPoll {
            error: Some("background command task failed".into()),
            ..output.into_poll(BackgroundCommandStatus::Failed)
        }),
    }
}

impl SessionListener {
    fn started(&self, id: &Arc<str>, text: String, state: &AtomicU8) -> Result<()> {
        let mut rows = self.rows.lock().map_err(state_error)?;
        if state.load(Ordering::Relaxed) & FINISHED != 0 {
            return Ok(());
        }
        rows.insert(
            0,
            FrontendActionListItem {
                id: Arc::clone(id),
                text,
                outcome: None,
                state: FrontendListItemState::InProgress,
                actions: vec![crate::protocol::FrontendAction {
                    id: format!("stop-{id}"),
                    label: super::text::DEFINITION.stop_command_label.clone(), // rules-allow: each published action owns the manifest label
                    symbol: FrontendSymbol::Custom("stop".into()),
                    tone: crate::protocol::FrontendTone::Warning,
                    op: crate::protocol::Op::command(
                        super::MANIFEST.id,
                        STOP_COMMAND,
                        id.to_string(),
                    ),
                    input_from_label: false,
                    editor: None,
                }],
            },
        );
        self.publish(rows)
    }

    fn finished(
        &self,
        id: &str,
        status: FrontendListItemState,
        detail: Option<String>,
    ) -> Result<()> {
        let mut rows = self.rows.lock().map_err(state_error)?;
        let Some(index) = rows.iter().position(|row| row.id.as_ref() == id) else {
            return Ok(()); // A fast foreground command was never displayed.
        };
        let mut row = rows.remove(index);
        row.state = status;
        row.outcome = detail;
        row.actions.clear();
        let active = rows.partition_point(|row| row.state == FrontendListItemState::InProgress);
        rows.insert(active, row);
        rows.truncate(active + MAX_RECENT_RESULTS);
        self.publish(rows)
    }

    // The row lock orders snapshots, even when several commands exit together.
    fn publish(&self, rows: std::sync::MutexGuard<'_, Vec<FrontendActionListItem>>) -> Result<()> {
        let count = rows.partition_point(|row| row.state == FrontendListItemState::InProgress);
        let title = &super::text::DEFINITION.running_commands_title;
        let widget = FrontendWidget {
            count: Some(count),
            icon_only: true,
            symbol: Some(FrontendSymbol::Custom("terminal".into())),
            content: Some(FrontendWidgetContent::ActionList {
                title: title.to_owned(),
                items: rows.to_vec(),
                actions: Vec::new(),
            }),
            ..FrontendWidget::new(
                RUNNING_COMMANDS_WIDGET,
                FrontendSlot::ComposerFooter,
                format!("{title} · {count}"),
            )
        };
        let result = (self.frontend)(FrontendEvent::Widget {
            capability: super::MANIFEST.id.into(),
            item: Arc::new(widget),
        });
        drop(rows);
        result
    }
}

fn command_outcome(result: &Result<CommandOutput>) -> (FrontendListItemState, String) {
    let text = &super::text::DEFINITION;
    match result {
        Ok(output) => (
            if output.exit_code == 0 {
                FrontendListItemState::Completed
            } else {
                FrontendListItemState::Failed
            },
            text.background_command_exited
                .replace("{exit_code}", &output.exit_code.to_string()),
        ),
        Err(error) => (
            FrontendListItemState::Failed,
            text.background_command_failed.replace(
                "{error}",
                crate::truncate_utf8(&error.to_string(), MAX_ERROR_BYTES),
            ),
        ),
    }
}

fn completion_notice(id: &str, command: &str, outcome: &str) -> String {
    super::text::DEFINITION
        .background_command_notice
        .replace("{id}", id)
        .replace(
            "{command}",
            crate::truncate_utf8(command, MAX_NOTICE_COMMAND_BYTES),
        )
        .replace("{outcome}", outcome)
}

fn take_output(output: &Arc<Mutex<BufferedOutput>>) -> Result<TakenOutput> {
    Ok(output.lock().map_err(state_error)?.take())
}

fn owned_entry<'a>(
    entries: &'a BTreeMap<Arc<str>, Entry>,
    owner: &SessionId,
    id: &str,
) -> Result<&'a Entry> {
    entries
        .get(id)
        .filter(|entry| &entry.owner == owner)
        .ok_or_else(|| unknown(entries, owner, id))
}

fn unknown(entries: &BTreeMap<Arc<str>, Entry>, owner: &SessionId, id: &str) -> Error {
    let active = entries
        .iter()
        .filter(|(_, entry)| {
            &entry.owner == owner && entry.state.load(Ordering::Relaxed) & HELD != 0
        })
        .map(|(entry_id, _)| entry_id.as_ref())
        .collect::<Vec<_>>();
    if active.is_empty() {
        Error::Unknown(format!(
            "background command `{id}` (it may have already completed or been stopped; this chat has no active background commands)"
        ))
    } else {
        Error::Unknown(format!(
            "background command `{id}` (it may have already completed or been stopped; active commands for this chat: {})",
            active.join(", ")
        ))
    }
}

fn state_error(error: impl std::fmt::Display) -> Error {
    Error::Stopped(format!("background command state lock poisoned: {error}"))
}

#[cfg(test)]
mod tests;
