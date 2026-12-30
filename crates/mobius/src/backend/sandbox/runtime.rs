//! The approval-owning sandbox middleware.

use crate::SessionId;
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::ApprovalPolicy;
use super::BackgroundCommandPoll;
use super::BackgroundCommandSummary;
use super::DesktopBrowserPage;
use super::FileChange;
use super::FileChangeFailure;
use super::MANIFEST;
use super::MAX_BACKGROUND_COMMANDS;
use super::MAX_BINARY_FILE_BYTES;
use super::MAX_FILE_BYTES;
use super::MutationPermit;
use super::OutputLimit;
use super::ReadFileContent;
use super::SandboxAuthorization;
use super::SandboxBackend;
use super::SandboxPermissions;
use super::TextLineRange;
use super::ToolPermissions;
use super::WorkerCommand;
use super::approval::Approval;
use super::background::BackgroundCommands;
use super::default_approval_expiry_seconds;
use super::default_tool_output_limit;
use crate::BoxFuture;
use crate::Error;
use crate::Result;
use crate::middleware::PromptSection;
use crate::middleware::RuntimeContext;
use crate::middleware::SessionStartContext;
use crate::middleware::SessionStartSource;
use crate::middleware::{
    ActiveCommandContext, Middleware, MiddlewareCommandContext, MiddlewareCommandOutput,
    SubmissionResult,
};
use crate::protocol::EventMsg;
use crate::protocol::FrontendBlock;
use crate::protocol::FrontendContribution;
use crate::protocol::ReviewDecision;
use crate::protocol::ToolCall;

/// Approval-owning boundary around one execution backend.
pub struct Sandbox {
    backend: Arc<dyn SandboxBackend>,
    approval: Approval,
    background: BackgroundCommands,
    workers: super::worker::Workers,
    workspace_prompt: Option<Arc<str>>,
    attached_folders: Arc<[PathBuf]>,
    tool_output_limit: usize,
    approval_expiry: std::time::Duration,
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sandbox")
            .field("workspace_prompt", &self.workspace_prompt)
            .field("tool_output_limit", &self.tool_output_limit)
            .field("approval_expiry", &self.approval_expiry)
            .finish_non_exhaustive()
    }
}

fn check_write_size(bytes: usize) -> Result<()> {
    if bytes > MAX_FILE_BYTES {
        return Err(Error::Sandbox("file exceeds write limit".into()));
    }
    Ok(())
}

#[expect(
    clippy::expect_used,
    reason = "fmt::Write for String never returns an error"
)]
fn workspace_prompt_text(primary: &Path, attached: &[PathBuf]) -> Arc<str> {
    let mut prompt = super::text::DEFINITION
        .prompt_workspace
        .replace("{path}", &format!("\"{}\"", primary.display()));
    if !attached.is_empty() {
        prompt.push('\n');
        prompt.push_str(&super::text::DEFINITION.prompt_attached_folders);
        for path in attached {
            write!(prompt, "\n- \"{}\"", path.display()).expect("writing to String cannot fail");
        }
    }
    prompt.into()
}

impl Sandbox {
    /// Creates a sandbox with its initial approval policy.
    #[must_use]
    pub fn new(backend: Arc<dyn SandboxBackend>, policy: ApprovalPolicy) -> Self {
        Self {
            backend,
            approval: Approval::new(policy),
            background: BackgroundCommands::default(),
            workers: super::worker::Workers::default(),
            workspace_prompt: None,
            attached_folders: Arc::from([]),
            tool_output_limit: default_tool_output_limit(),
            approval_expiry: std::time::Duration::from_secs(default_approval_expiry_seconds()),
        }
    }

    /// Creates a child execution boundary with independent temporary files and workers.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn isolated_execution(&self) -> Result<Self> {
        Ok(self.with_isolated_backend(
            self.backend.isolated_execution()?,
            self.workspace_prompt.as_ref().map(Arc::clone),
        ))
    }

    /// Creates a child execution boundary rooted at `root` with optional additional
    /// writable directories.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn isolated_execution_in(&self, root: &Path, extra_writable: &[PathBuf]) -> Result<Self> {
        let backend = self.backend.isolated_execution_in(root, extra_writable)?;
        let prompt = Some(workspace_prompt_text(
            backend.workspace_root().unwrap_or(root),
            &self.attached_folders,
        ));
        Ok(self.with_isolated_backend(backend, prompt))
    }

    fn with_isolated_backend(
        &self,
        backend: Arc<dyn SandboxBackend>,
        workspace_prompt: Option<Arc<str>>,
    ) -> Self {
        let mut scoped = Self::new(backend, self.approval_policy());
        scoped.workspace_prompt = workspace_prompt;
        scoped.attached_folders = Arc::clone(&self.attached_folders);
        scoped.tool_output_limit = self.tool_output_limit;
        scoped.approval_expiry = self.approval_expiry;
        scoped.background = BackgroundCommands::new(self.background.limit());
        scoped
    }

    /// Returns the primary workspace root directory, when backed by a local filesystem.
    #[must_use]
    pub fn workspace_root(&self) -> Option<&Path> {
        self.backend.workspace_root()
    }

    /// Sets how long a pending approval request remains executable after it is requested.
    /// # Errors
    /// Returns an error when `expiry` is zero.
    pub fn approval_expiry(mut self, expiry: std::time::Duration) -> Result<Self> {
        if expiry.is_zero() {
            return Err(Error::Invalid(
                "approval expiry must be greater than zero".into(),
            ));
        }
        self.approval_expiry = expiry;
        Ok(self)
    }

    pub(crate) const fn approval_expiry_duration(&self) -> std::time::Duration {
        self.approval_expiry
    }

    pub(crate) fn approval_expired_message(elapsed: std::time::Duration) -> String {
        super::approval::expired_message(elapsed)
    }

    pub(crate) fn approval_expired_event(
        turn_id: &str,
        request_id: &str,
        elapsed: std::time::Duration,
    ) -> EventMsg {
        super::approval::expired_event(turn_id, request_id, elapsed)
    }

    /// Sets the retained text budget for tool dispatch.
    #[must_use]
    pub const fn tool_output_limit(mut self, limit: OutputLimit) -> Self {
        self.tool_output_limit = limit.0;
        self
    }

    /// Returns the configured tool text budget in UTF-8 bytes.
    #[must_use]
    pub const fn output_limit(&self) -> usize {
        self.tool_output_limit
    }

    /// Sets the maximum tracked background commands per execution boundary, capped at the
    /// supported maximum.
    #[must_use]
    pub fn background_command_limit(mut self, commands: std::num::NonZeroUsize) -> Self {
        self.background = BackgroundCommands::new(commands.get().min(MAX_BACKGROUND_COMMANDS));
        self
    }

    /// Adds the primary workspace and attached folder paths to the model prompt.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "public builder signature shared with gateway assembly"
    )]
    pub fn attached_folders(mut self, primary: PathBuf, attached: Vec<PathBuf>) -> Self {
        self.workspace_prompt = Some(workspace_prompt_text(&primary, &attached));
        self.attached_folders = Arc::from(attached);
        self
    }

    pub(crate) const fn approval_policy(&self) -> ApprovalPolicy {
        self.approval.policy()
    }

    /// Reads a UTF-8 file.
    pub fn read<'a>(
        &'a self,
        path: &'a str,
        permissions: &'a ToolPermissions,
    ) -> BoxFuture<'a, Result<String>> {
        self.backend.read(path, permissions.sandbox_mode)
    }

    /// Reads one bounded binary file.
    pub fn read_bytes<'a>(
        &'a self,
        path: &'a str,
        max_bytes: usize,
        permissions: &'a ToolPermissions,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        if max_bytes == 0 || max_bytes > MAX_BINARY_FILE_BYTES {
            return Box::pin(async {
                Err(Error::Sandbox(format!(
                    "binary file read size must be 1–{MAX_BINARY_FILE_BYTES} bytes"
                )))
            });
        }
        self.backend
            .read_bytes(path, max_bytes, permissions.sandbox_mode)
    }

    /// Sniffs the opening bytes of a file and reads either UTF-8 text (bounded by
    /// `MAX_FILE_BYTES`) or image bytes (bounded by `MAX_BINARY_FILE_BYTES`).
    pub fn read_file_content<'a>(
        &'a self,
        path: &'a str,
        permissions: &'a ToolPermissions,
    ) -> BoxFuture<'a, Result<ReadFileContent>> {
        self.backend.read_file_content(
            path,
            MAX_FILE_BYTES,
            MAX_BINARY_FILE_BYTES,
            permissions.sandbox_mode,
        )
    }

    /// Streams a bounded 1-based line slice from a UTF-8 text file.
    pub fn read_text_lines<'a>(
        &'a self,
        path: &'a str,
        offset: NonZeroUsize,
        limit: Option<NonZeroUsize>,
        max_bytes: usize,
        permissions: &'a ToolPermissions,
    ) -> BoxFuture<'a, Result<TextLineRange>> {
        if max_bytes == 0 || max_bytes > MAX_FILE_BYTES {
            return Box::pin(async {
                Err(Error::Sandbox(format!(
                    "file read size must be 1–{MAX_FILE_BYTES} bytes"
                )))
            });
        }
        self.backend
            .read_text_lines(path, offset, limit, max_bytes, permissions.sandbox_mode)
    }

    /// Writes a UTF-8 file under this call's mutation permit.
    pub fn write<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
        permit: MutationPermit<'a>,
    ) -> BoxFuture<'a, Result<()>> {
        if let Err(error) = check_write_size(content.len()) {
            return Box::pin(std::future::ready(Err(error)));
        }
        self.backend.write(path, content, permit.0.sandbox_mode)
    }

    /// Resolves and authorizes one file change under this call's mutation permit, without
    /// writing.
    pub fn check_file_change<'a>(
        &'a self,
        change: &'a FileChange,
        permit: MutationPermit<'a>,
    ) -> BoxFuture<'a, Result<()>> {
        if let Err(error) = check_write_size(change.written_bytes()) {
            return Box::pin(std::future::ready(Err(error)));
        }
        self.backend
            .check_file_change(change, permit.0.sandbox_mode)
    }

    /// Applies one checked file change under this call's mutation permit.
    pub fn apply_file_change<'a>(
        &'a self,
        change: FileChange,
        permit: MutationPermit<'a>,
    ) -> BoxFuture<'a, std::result::Result<(), FileChangeFailure>> {
        if let Err(error) = check_write_size(change.written_bytes()) {
            return Box::pin(std::future::ready(Err(error.into())));
        }
        self.backend
            .apply_file_change(change, permit.0.sandbox_mode)
    }

    /// Evaluates one authorized request, preserving runtime state until explicit reset or loss.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn evaluate_worker(
        &self,
        command: &WorkerCommand,
        permit: MutationPermit<'_>,
        request: &[u8],
        timeout: std::time::Duration,
        reset: bool,
    ) -> Result<Vec<u8>> {
        self.backend.check_execution()?;
        self.workers
            .evaluate(
                self.backend.as_ref(),
                command,
                permit.0,
                request,
                timeout,
                reset,
            )
            .await
    }

    /// The gateway-owned browser page assigned to this call's execution, if available.
    /// # Errors
    ///
    /// Returns an error if the backend cannot assign a page or has suspended execution.
    pub async fn desktop_browser_page(
        &self,
        permissions: &ToolPermissions,
    ) -> Result<Option<DesktopBrowserPage>> {
        self.backend
            .desktop_browser_page(&permissions.session_id)
            .await
    }

    pub(crate) async fn run_command(
        &self,
        command: String,
        permit: MutationPermit<'_>,
        initial_wait: std::time::Duration,
        observer: super::CommandOutputSink,
    ) -> Result<BackgroundCommandPoll> {
        let permissions = permit.0;
        self.background
            .start(
                &permissions.session_id,
                Arc::clone(&self.backend),
                command,
                permissions.sandbox_mode,
                permissions.network_access,
                observer,
            )?
            .wait(&permissions.session_id, initial_wait)
            .await
    }

    /// Reports whether one session has an unfinished background command.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn has_background_commands(&self, session_id: &SessionId) -> Result<bool> {
        self.background.has_owner(session_id)
    }

    pub(crate) async fn poll_background(
        &self,
        id: &str,
        wait: std::time::Duration,
        permissions: &ToolPermissions,
    ) -> Result<BackgroundCommandPoll> {
        self.background
            .poll_wait(&permissions.session_id, id, wait)
            .await
    }

    pub(crate) fn list_background(
        &self,
        permissions: &ToolPermissions,
    ) -> Result<Vec<BackgroundCommandSummary>> {
        self.background.list(&permissions.session_id)
    }

    pub(crate) async fn stop_background(
        &self,
        id: &str,
        permissions: &ToolPermissions,
    ) -> Result<BackgroundCommandPoll> {
        self.background.stop(&permissions.session_id, id).await
    }

    pub(crate) fn authorize<'a>(
        &self,
        session_id: &SessionId,
        calls: &[ToolCall],
        mutation_call_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<SandboxAuthorization> {
        self.approval
            .authorize(session_id, calls, mutation_call_ids)
    }

    pub(crate) fn resolve_approval(
        &self,
        session_id: &SessionId,
        calls: &[ToolCall],
        approval_call_ids: &[Arc<str>],
        decision: &ReviewDecision,
        permissions: SandboxPermissions,
    ) -> Result<SandboxPermissions> {
        self.approval
            .resolve(session_id, calls, approval_call_ids, decision, permissions)
    }

    pub(crate) async fn session_end(&self, session_id: &SessionId) -> Result<()> {
        let approval = self.approval.session_end(session_id);
        let background = self.background.shutdown(session_id).await;
        self.workers.shutdown(session_id).await;
        approval.and(background)
    }
}

impl Middleware for Sandbox {
    fn name(&self) -> &'static str {
        MANIFEST.id
    }

    fn frontend(&self, _session_id: &str) -> FrontendContribution {
        let mut contribution = self.approval.frontend();
        contribution
            .commands
            .push(crate::protocol::FrontendCommand::new(
                super::background::STOP_COMMAND,
                "<command-id>",
                &super::text::DEFINITION.stop_command_description,
                false,
            ));
        contribution
    }

    fn command<'a>(
        &'a self,
        context: MiddlewareCommandContext<'a>,
    ) -> BoxFuture<'a, Result<MiddlewareCommandOutput>> {
        Box::pin(async move {
            self.background
                .request_user_stop(context.session_id, context.arguments)?;
            Ok(MiddlewareCommandOutput::events(Vec::new()))
        })
    }

    fn active_command<'a>(
        &'a self,
        context: &'a mut ActiveCommandContext<'_>,
    ) -> BoxFuture<'a, Result<Option<SubmissionResult>>> {
        Box::pin(async move {
            Ok(Some(
                match self
                    .background
                    .request_user_stop(context.session_id, context.arguments)
                {
                    Ok(()) => SubmissionResult::Handled,
                    Err(error) => SubmissionResult::Rejected(error.to_string()),
                },
            ))
        })
    }

    fn prompt_section(&self, _runtime: &RuntimeContext) -> Result<Option<PromptSection>> {
        let platform = if cfg!(target_os = "linux") {
            super::text::DEFINITION.prompt_linux.as_str()
        } else if cfg!(target_os = "macos") {
            super::text::DEFINITION.prompt_macos.as_str()
        } else {
            super::text::DEFINITION.prompt_other.as_str()
        };
        let mut prompt = platform.to_owned();
        if let Some(workspace) = &self.workspace_prompt {
            prompt.push_str("\n\n");
            prompt.push_str(workspace);
        }
        if let Some(temp) = self.backend.temporary_directory() {
            prompt.push('\n');
            prompt.push_str(
                &super::text::DEFINITION
                    .prompt_temporary_directory
                    .replace("{path}", &temp.display().to_string()),
            );
        }
        Ok(Some(PromptSection::new(prompt)))
    }

    fn render(&self, event: &EventMsg, _session_id: &str) -> Option<FrontendBlock> {
        Approval::render(event)
    }

    fn prepare_compacted_input(
        &self,
        _original: crate::backend::model::ModelInput<'_>,
        compacted: &mut Vec<Arc<serde_json::Value>>,
    ) {
        compacted.retain(|item| {
            crate::protocol::internal_message_kind(item) != Some(BACKGROUND_COMMANDS_KIND)
        });
    }

    fn session_start<'a>(
        &'a self,
        context: &'a mut SessionStartContext<'_>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if context.source() == SessionStartSource::Compact {
                let active = self.background.list(&context.runtime.session_id)?;
                if !active.is_empty() {
                    context.push_input(background_commands_projection(&active));
                }
                return Ok(());
            }
            for event in self.approval.session_start(&context.runtime.session_id)? {
                (context.runtime.frontend)(event)?;
            }
            let sender = context.runtime.sender.clone(); // rules-allow: the listener owns its weak sender handle
            self.background.listen(
                &context.runtime.session_id,
                background_notices(sender),
                Arc::clone(&context.runtime.frontend),
            )?;
            Ok(())
        })
    }

    fn session_end<'a>(&'a self, runtime: &'a RuntimeContext) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { Self::session_end(self, &runtime.session_id).await })
    }
}

const BACKGROUND_COMMANDS_KIND: &str = "background_commands";
const MAX_PROJECTION_COMMAND_BYTES: usize = 120;

#[expect(
    clippy::expect_used,
    reason = "fmt::Write for String never returns an error"
)]
fn background_commands_projection(active: &[BackgroundCommandSummary]) -> serde_json::Value {
    let mut text = String::from(
        "Active background commands for this chat (use `manage_command` to poll, list, or stop):",
    );
    for command in active {
        let preview = crate::truncate_utf8(&command.command, MAX_PROJECTION_COMMAND_BYTES)
            .replace(['\r', '\n'], " ");
        write!(
            text,
            "\n- {} [{}, {}ms]: `{preview}`",
            command.command_id, command.status, command.elapsed_ms
        )
        .expect("writing to String cannot fail");
    }
    crate::backend::model::internal_user_message(BACKGROUND_COMMANDS_KIND, &text)
}

fn background_notices(
    sender: crate::agent::WeakAgentSender,
) -> super::background::BackgroundListener {
    Arc::new(move |command_id, text| {
        let Some(sender) = sender.upgrade() else {
            return;
        };
        let notice = crate::protocol::MessageSubmission {
            author: crate::protocol::MessageAuthor::Source {
                message_id: uuid::Uuid::new_v4().to_string().into(),
                source: crate::protocol::MessageSource::External {
                    source_id: crate::protocol::BACKGROUND_COMMAND_SOURCE.into(),
                    event_id: command_id.into(),
                },
                cause_id: None,
                ancestry: Vec::new(),
                handle: crate::protocol::BACKGROUND_COMMAND_SOURCE.into(),
                symbol: None,
            },
            text,
            attachments: Vec::new(),
            reply: None,
            requested_delivery: Some(crate::protocol::ActiveMessageDelivery::Steer),
            target_turn_id: None,
        };
        if let Err(error) = sender.send(crate::protocol::Submission::message(notice)) {
            tracing::warn!(%error, command_id, "background command notice was not delivered");
        }
    })
}
