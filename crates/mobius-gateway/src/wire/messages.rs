use mobius::SessionId;
use std::sync::Arc;

use super::{
    AgentComposition, BTreeMap, BTreeSet, BackgroundApproval, BotModelSwitch, BotRecord, BotShape,
    CatalogHint, CliHarnessConfig, ClientCapabilities, ClientStatus, ConfiguredModel, Deserialize,
    DictationTarget, DiffTotals, DirectoryListing, FrontendContribution, GatewayNotification,
    GitDiffScope, HarnessConfig, HarnessKind, HistoryCursor, MemoryRecord, MessageTarget, Op,
    PathBuf, ProfileParts, ProfileSnapshot, ProviderConfig, ProviderTint, ReadyPayload,
    RecordedEvent, RouteTarget, Routine, RoutineChange, RoutineDefinition, RoutineRun,
    RoutineRunPreview, RunStats, Serialize, SessionFileRecord, SessionFileReference,
    SessionReadyPayload, SessionRecord, SessionSlot, SshIdentityRecord, Submission, TranscriptOp,
    TranscriptPage, Value, WIRE, WorkspaceFileRecord, WorkspaceFileScope, base64_bytes,
    desktop_bytes,
};
use serde::de::Error as _;

/// Identifies the credential being replaced using the evidence permitted on its transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementCredential {
    /// HMAC over this TLS session's exporter.
    ChannelProof([u8; 32]),
    /// Directly supplied credential digest on local plaintext TCP.
    LocalDigest([u8; 32]),
}

const MAX_REQUEST_ID_BYTES: usize = 256;

fn deserialize_envelope<'de, D>(deserializer: D) -> std::result::Result<(u16, Value), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Value::Object(mut object) = Value::deserialize(deserializer)? else {
        return Err(D::Error::custom("gateway frame must be a JSON object"));
    };
    let wire = object
        .remove("wire")
        .ok_or_else(|| D::Error::missing_field("wire"))?;
    let wire = serde_json::from_value(wire).map_err(D::Error::custom)?;
    Ok((wire, Value::Object(object)))
}

/// One client-to-gateway frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClientFrame {
    /// Gateway communication contract.
    pub wire: u16,
    #[serde(flatten)]
    /// The message.
    pub message: ClientMessage,
}

impl<'de> Deserialize<'de> for ClientFrame {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (wire, message) = deserialize_envelope(deserializer)?;
        if let Some(request_id) = message.get("request_id")
            && !request_id
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= MAX_REQUEST_ID_BYTES)
        {
            return Err(D::Error::custom("request ID must be 1–256 bytes"));
        }
        // Keep the correlation identity while typed decoding consumes the owned request.
        let request_id: Option<Arc<str>> = message
            .get("request_id")
            .and_then(Value::as_str)
            .map(Arc::from);
        let message = match serde_json::from_value(message) {
            Ok(message) => message,
            Err(error) => match request_id {
                Some(request_id) => ClientMessage::InvalidRequest {
                    request_id,
                    message: error.to_string().into(),
                },
                None => return Err(D::Error::custom(error)),
            },
        };
        Ok(Self { wire, message })
    }
}

impl ClientFrame {
    /// Wraps a message in the current protocol version.
    #[must_use]
    pub const fn new(message: ClientMessage) -> Self {
        Self {
            wire: WIRE,
            message,
        }
    }
}

/// Authenticated operations accepted by the gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ClientMessage {
    /// An invalid request decoded locally so its caller receives a correlated rejection.
    #[serde(skip)]
    InvalidRequest {
        /// The checked correlation identity from the request envelope.
        request_id: Arc<str>,
        /// The typed decoder's validation error.
        message: Arc<str>,
    },
    /// Opens the gateway-owned computer and foregrounds the chat's assigned tab.
    OpenComputer {
        /// The request identifier.
        request_id: Arc<str>,
        /// The chat whose assigned browser tab to show.
        session_id: SessionId,
    },
    /// Opens or closes this authenticated connection's remote desktop stream.
    SetDesktopStream {
        /// The request identifier.
        request_id: Arc<str>,
        /// Whether to stream the desktop.
        enabled: bool,
    },
    /// Ordered RFB bytes for this connection's desktop stream.
    DesktopData {
        /// The raw RFB data, limited to [`MAX_DESKTOP_CHUNK_BYTES`](crate::wire::MAX_DESKTOP_CHUNK_BYTES).
        #[serde(with = "desktop_bytes")]
        data: Vec<u8>,
    },
    /// Requests or releases the gateway's human desktop lease.
    SetDesktopControl {
        /// The request identifier.
        request_id: Arc<str>,
        /// Whether to take control.
        enabled: bool,
        /// The chat whose computer view requested control.
        session_id: Option<SessionId>,
    },
    /// Replaces this connection's optional notification exclusions.
    SetNotifications {
        /// The request identifier.
        request_id: Arc<str>,
        /// Broadcasts to suppress until replaced or the connection closes.
        disabled: BTreeSet<GatewayNotification>,
    },
    /// Selects a chat for file and workspace requests without replaying or streaming
    /// its events; answered by `session_opened` alone. Selecting loads a stopped chat
    /// and runs its start-up, so history reads should not select first.
    SelectSession {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
    },
    /// Registers the local Mac renderer for gateway-assigned browser pages.
    SetBrowserRuntime {
        /// The request identifier.
        request_id: Arc<str>,
        /// Whether the renderer is available.
        enabled: bool,
    },
    /// Supplies the scoped Unix endpoint of an assigned local browser page.
    BrowserPageReply {
        /// The gateway's page request identifier.
        request_id: Arc<str>,
        /// The endpoint, or none if the renderer cannot provide the page.
        endpoint: Option<String>,
    },
    /// Selects the set desktop runtime case.
    SetDesktopRuntime {
        /// The request identifier.
        request_id: Arc<str>,
        /// The enabled.
        enabled: bool,
    },
    /// Selects the desktop control reply case.
    DesktopControlReply {
        /// The request identifier.
        request_id: Arc<str>,
        /// The response.
        response: Value,
    },
    /// Selects the pair case.
    Pair {
        /// Empty after TLS credential proof, or the one-time code on local TCP.
        code: String,
        /// The client label.
        client_label: String,
        /// What this connection does for the gateway.
        client: ClientCapabilities,
    },
    /// Selects the repair pairing case.
    RepairPairing {
        /// Empty after TLS credential proof, or the one-time code on local TCP.
        code: String,
        /// Exporter-bound replacement proof on TLS, or token digest on local TCP.
        replacement: ReplacementCredential,
        /// The client label.
        client_label: String,
        /// What this connection does for the gateway.
        client: ClientCapabilities,
    },
    /// Selects the authenticate case.
    Authenticate {
        /// Empty after TLS credential proof, or the device credential on local TCP.
        token: String,
        /// What this connection does for the gateway.
        client: ClientCapabilities,
        /// The catalog this client already holds, or does not need. An empty hint is left
        /// out, so the version check that replaces an older running gateway can reach it.
        #[serde(default, skip_serializing_if = "CatalogHint::is_empty")]
        catalog: CatalogHint,
    },
    /// Selects the list clients case.
    ListClients {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Read collector configuration and delivery status.
    GetTelemetry {
        /// Correlates this response with its request.
        request_id: Arc<str>,
    },
    /// Read storage ownership and measured sizes without mutating files.
    GetStorageUsage {
        /// Correlates this response with its request.
        request_id: Arc<str>,
    },
    /// Replace collector configuration at an expected revision.
    ConfigureTelemetry {
        /// Correlates this response with its request.
        request_id: Arc<str>,
        /// Configuration revision observed before editing.
        expected_revision: u64,
        /// Configured collectors.
        sinks: Vec<crate::telemetry::TelemetrySink>,
        /// IDs whose existing credential sources must survive a redacted report edit.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preserve_auth: Vec<String>,
    },
    /// Selects the unpair client case.
    UnpairClient {
        /// The request identifier.
        request_id: Arc<str>,
        /// The client identifier.
        client_id: String,
    },
    /// Selects the list sessions case.
    ListSessions {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the list bot sessions case.
    ListBotSessions {
        /// The request identifier.
        request_id: Arc<str>,
        /// The bot identifier.
        bot_id: Arc<str>,
    },
    /// Selects the create session case.
    CreateSession {
        /// The request identifier.
        request_id: Arc<str>,
        /// The workspace, and Auto's fallback when it is in `auto`.
        workspace: PathBuf,
        /// The bot identifier, and Auto's fallback when it is in `auto`.
        bot_id: Arc<str>,
        /// The targets Auto routing may pick from `prompt`.
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        auto: BTreeSet<RouteTarget>,
        /// The first message, which Auto routes on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// Selects the create workspace directory case.
    CreateWorkspaceDirectory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The parent.
        parent: PathBuf,
        /// The name.
        name: String,
    },
    /// Opens a chat: `session_opened`, then either the replay frames after
    /// `last_sequence` when it is still inside the replay window or one
    /// `session_transcript` snapshot, then `session_replay_complete`.
    OpenSession {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The last sequence.
        last_sequence: Option<u64>,
    },
    /// Requests one complete durable turn page of any chat this client could select;
    /// answered by `session_history`. The selected chat answers itself. Any other chat
    /// is read without selecting, loading or starting it; when it is not running, the
    /// page carries only framework-rendered blocks, not middleware-rendered ones.
    GetSessionHistory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// A cursor from an earlier transcript or history page; `None` asks for the
        /// newest turn.
        before: Option<HistoryCursor>,
    },
    /// Selects the reassign session case.
    ReassignSession {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The bot identifier.
        bot_id: Arc<str>,
    },
    /// Selects the rename session case.
    RenameSession {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The title.
        title: String,
    },
    /// Selects the attach session folder case.
    AttachSessionFolder {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The folder.
        folder: PathBuf,
    },
    /// Selects the set session pinned case.
    SetSessionPinned {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The pinned.
        pinned: bool,
    },
    /// Pins or unpins one assistant message in the opened chat.
    SetMessagePinned {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The assistant message.
        target: MessageTarget,
        /// The pinned.
        pinned: bool,
    },
    /// Turns memory on or off for one opened chat, or back to its Bot's setting with `None`.
    /// Answered with `accepted`; the chat restarts when idle.
    SetSessionMemory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The override.
        memory: Option<bool>,
    },
    /// Lists every harness's memories, answered with `memories`.
    ListMemories {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Replaces one editable memory page's description and body, answered with `memories`.
    EditMemory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The memory identifier.
        id: Arc<str>,
        /// The new one-line description.
        description: String,
        /// The new Markdown body.
        text: String,
    },
    /// Forgets one editable memory, answered with `memories`.
    ForgetMemory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The memory identifier.
        id: Arc<str>,
    },
    /// Selects the delete sessions case.
    DeleteSessions {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifiers.
        session_ids: Vec<SessionId>,
        /// Required deletion scope; history is removed only for all.
        selection: mobius::backend::session_files::SessionFileSelection,
    },
    /// Selects the submit case.
    Submit {
        /// The session identifier.
        session_id: SessionId,
        /// The submission.
        submission: Submission,
    },
    /// Persist the gateway dictation preference. None selects Auto.
    ConfigureDictation {
        /// Correlation ID.
        request_id: Arc<str>,
        /// Explicit destination, or absent for automatic selection.
        target: Option<DictationTarget>,
    },
    /// Enable or disable cross-Bot coordination across this gateway.
    ConfigureBotSwarm {
        /// Correlation ID.
        request_id: Arc<str>,
        /// Whether Bots may discover, message, and observe across Bot boundaries.
        enabled: bool,
    },
    /// Open a transcription on the configured provider.
    StartDictation {
        /// Correlation ID reused for audio, events, and cancellation.
        request_id: Arc<str>,
        /// Configured dictation route.
        route: String,
        /// Optional language hint.
        language: Option<String>,
    },
    /// Append raw PCM16 mono 24 kHz audio to a transcription.
    DictationAudio {
        /// Original request ID.
        request_id: Arc<str>,
        /// Base64 encoded audio.
        audio: String,
    },
    /// Finish audio input and await the complete transcript.
    FinishDictation {
        /// Original request ID.
        request_id: Arc<str>,
    },
    /// Discard a recording or live transcription.
    CancelDictation {
        /// Original request ID.
        request_id: Arc<str>,
    },

    /// Selects the start realtime voice case.
    StartRealtimeVoice {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The offer sdp.
        offer_sdp: String,
    },
    /// Selects the end realtime voice case.
    EndRealtimeVoice {
        /// The session identifier.
        session_id: SessionId,
        /// The voice identifier.
        voice_id: Arc<str>,
    },
    /// Selects the get contributions case.
    GetContributions {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the submit contribution case.
    SubmitContribution {
        /// The request identifier.
        request_id: Arc<str>,
        /// The operation.
        operation: Op,
    },
    /// Selects the begin session file upload case.
    BeginSessionFileUpload {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The name.
        name: String,
        /// The size.
        size: u64,
        /// The media type.
        media_type: String,
    },
    /// Selects the upload session file chunk case.
    UploadSessionFileChunk {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The upload identifier.
        upload_id: String,
        /// The offset.
        offset: u64,
        #[serde(with = "base64_bytes")]
        /// The data.
        data: Vec<u8>,
    },
    /// Selects the finish session file upload case.
    FinishSessionFileUpload {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The upload identifier.
        upload_id: String,
    },
    /// Selects the list session files case.
    ListSessionFiles {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
    },
    /// Selects the read session file case.
    ReadSessionFile {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The file identifier.
        file_id: String,
        /// The offset.
        offset: u64,
        /// The max bytes.
        max_bytes: usize,
    },
    /// Creates a Bot on `harness`, configured from that harness's defaults.
    CreateBot {
        /// The request identifier.
        request_id: Arc<str>,
        /// The harness the Bot runs on, fixed for its lifetime.
        harness: HarnessKind,
        /// The name.
        name: String,
        /// The description.
        description: String,
    },
    /// Selects the list bots case.
    ListBots {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the update bot case.
    UpdateBot {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
        /// The expected revision.
        expected_revision: u64,
        /// The name.
        name: Arc<str>,
        /// The description.
        description: Arc<str>,
        /// The tint.
        tint: ProviderTint,
        /// The face's silhouette.
        shape: BotShape,
        /// The config, on the Bot's own harness.
        config: HarnessConfig,
    },
    /// Selects the delete bot case.
    DeleteBot {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
        /// The expected revision.
        expected_revision: u64,
    },
    /// Selects the configure bot defaults case.
    ConfigureBotDefaults {
        /// The request identifier.
        request_id: Arc<str>,
        /// The expected revision.
        expected_revision: u64,
        /// The config.
        config: AgentComposition,
    },
    /// Saves how new chats left on Auto are routed. Answered with `gateway_configured`.
    ConfigureAutoRouting {
        /// The request identifier.
        request_id: Arc<str>,
        /// Setting values that differ from their defaults; a missing setting resets.
        values: BTreeMap<String, mobius::protocol::FrontendSettingValue>,
    },
    /// Moves every Bot and the Bot defaults off retired models of one provider setup.
    SwitchBotModels {
        /// The request identifier.
        request_id: Arc<str>,
        /// The provider setup.
        instance: String,
        /// The retired models.
        from: Vec<String>,
        /// The model they move to, at its default effort.
        to: String,
    },
    /// Saves a CLI harness's executable override and new-Bot defaults, then detects it again.
    /// Answered with `gateway_configured`.
    ConfigureHarness {
        /// The request identifier.
        request_id: Arc<str>,
        /// The harness.
        kind: HarnessKind,
        /// The CLI to use instead of discovering one; `None` discovers it.
        cli_path: Option<PathBuf>,
        /// What new Bots on this harness start from.
        defaults: CliHarnessConfig,
    },
    /// Detects every harness's CLI again. Answered with `gateway_configured`.
    RefreshHarnesses {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Installs a declarative remote Connector (MCP, OAuth/Bearer, skills, automations).
    InstallConnector {
        /// The request identifier.
        request_id: Arc<str>,
        /// The declarative connector manifest.
        spec: Box<super::ConnectorSpec>,
    },
    /// Connects credentials for an installed Connector (Bearer/API key, webhook secret, or starts OAuth 2.1).
    ConnectExtension {
        /// The request identifier.
        request_id: Arc<str>,
        /// Installed connector identifier.
        id: Arc<str>,
        /// Static API key or Bearer token, for `bearer` connectors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
        /// Personal OAuth client ID, for `user_provided` OAuth connectors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        /// Optional personal OAuth client secret, for `user_provided` OAuth connectors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<String>,
        /// Client-provided HTTPS redirect URI for remote OAuth callbacks; when absent, the gateway binds localhost.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redirect_uri: Option<String>,
        /// Optional manual webhook signing secret when a trigger is not auto-provisioned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        webhook_secret: Option<String>,
    },
    /// Completes a remote OAuth 2.1 sign-in after the browser redirects back to the client.
    CompleteExtensionAuth {
        /// The request identifier.
        request_id: Arc<str>,
        /// Installed connector identifier.
        id: Arc<str>,
        /// OAuth state token originally issued by `ConnectorAuthStarted`.
        state: String,
        /// Authorization code returned by the OAuth provider (for gateway PKCE exchange).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Direct access token returned by a client-side OAuth relay, when `client_mode = cloud_relay`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_token: Option<String>,
        /// Optional refresh token returned by a client-side OAuth relay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
        /// Optional access-token lifetime in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_in_seconds: Option<u64>,
    },
    /// Disconnects and wipes stored credentials and provisioned webhooks for an installed Connector.
    DisconnectExtension {
        /// The request identifier.
        request_id: Arc<str>,
        /// Installed connector identifier.
        id: Arc<str>,
    },
    /// Selects the install extension case.
    InstallExtension {
        /// The request identifier.
        request_id: Arc<str>,
        /// The source.
        source: String,
        /// The reference.
        reference: Option<String>,
        /// The subdirectory.
        subdirectory: Option<String>,
    },
    /// Selects the update extension case.
    UpdateExtension {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
    },
    /// Selects the uninstall extension case.
    UninstallExtension {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
    },
    /// Selects the trust extension hooks case.
    TrustExtensionHooks {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
        /// The expected digest.
        expected_digest: Arc<str>,
        /// Whether to trust (`true`) or revoke trust in (`false`) the package's hooks.
        trusted: bool,
    },
    /// Selects the probe git credential case.
    ProbeGitCredential {
        /// The request identifier.
        request_id: Arc<str>,
        /// The target.
        target: String,
    },
    /// Selects the approve git credential case.
    ApproveGitCredential {
        /// The request identifier.
        request_id: Arc<str>,
        /// The target.
        target: String,
        /// The username.
        username: String,
        /// The token.
        token: String,
    },
    /// Selects the list ssh identities case.
    ListSshIdentities {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the get git diff case.
    GetGitDiff {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The scope.
        scope: GitDiffScope,
        /// Answer with Git's own line counts (`git_diff_totals`) instead of the display diff.
        totals: bool,
    },
    /// Selects the switch git branch case.
    SwitchGitBranch {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The branch.
        branch: String,
    },
    /// Selects the list directories case.
    ListDirectories {
        /// The request identifier.
        request_id: Arc<str>,
        /// The path.
        path: PathBuf,
        /// The include files.
        include_files: bool,
    },
    /// Selects the list workspace files case.
    ListWorkspaceFiles {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The scope.
        scope: WorkspaceFileScope,
    },
    /// Selects the read workspace file case.
    ReadWorkspaceFile {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The path.
        path: String,
        /// The offset.
        offset: u64,
        /// The max bytes.
        max_bytes: usize,
    },
    /// Deletes a file inside the selected workspace.
    DeleteWorkspaceFile {
        /// Request correlation identifier.
        request_id: Arc<str>,
        /// Selected project chat.
        session_id: SessionId,
        /// Relative regular file path.
        path: String,
    },
    /// Writes one workspace text file.
    WriteWorkspaceFile {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The path.
        path: String,
        /// The content.
        content: String,
    },
    /// Selects the clear provider credential case.
    ClearProviderCredential {
        /// The request identifier.
        request_id: Arc<str>,
        /// The instance.
        instance: String,
    },
    /// Selects the set provider credential case.
    SetProviderCredential {
        /// The request identifier.
        request_id: Arc<str>,
        /// The instance.
        instance: String,
        /// The provider.
        provider: String,
        /// A custom endpoint the credential is bound to; omitted for the default endpoint.
        base_url: Option<mobius::backend::model::provider::BaseUrl>,
        /// The API key.
        api_key: String,
        /// The expires at.
        expires_at: Option<u64>,
    },
    /// Saves edits from the gateway-advertised provider form.
    SaveProviderForm {
        /// Request correlation.
        request_id: Arc<str>,
        /// Current draft.
        form: super::ProviderForm,
    },
    /// Exercises the submitted group using ephemeral upstream requests.
    TestProviderGroup {
        /// Optional unsaved API key, used only for this probe.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        /// Request correlation.
        request_id: Arc<str>,
        /// Current draft, including unsaved endpoint changes.
        form: super::ProviderForm,
        /// Group to exercise.
        group: super::ProviderModelKind,
    },
    /// Operator-only provisioning for the local gateway CLI. Interactive clients submit a ProviderForm.
    RegisterProvider {
        /// The request identifier.
        request_id: Arc<str>,
        /// The config.
        config: ProviderConfig,
        /// Retain live catalogs, labels and model/search selection during an endpoint or credential refresh.
        #[serde(default)]
        preserve_selection: bool,
        /// Leave an uninstalled optional setup unconfigured.
        #[serde(default)]
        if_configured: bool,
        /// Omission retains the live label, or uses the provider label for a new setup.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Omission retains the live tint, or uses the default tint for a new setup.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tint: Option<ProviderTint>,
        /// An empty or omitted list retains existing models, or seeds a new setup.
        #[serde(default)]
        models: Vec<ConfiguredModel>,
        /// Omission retains live image models; an explicit empty list clears them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_model_ids: Option<Vec<String>>,
        /// Optional replacement for the configured voice models and variants.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice_models: Option<Vec<mobius::backend::model::provider::MediaModelPreset>>,
        /// Replace operation overrides, or preserve existing ones when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_endpoints: Option<Vec<super::GroupEndpointOverride>>,
        /// Omission retains live dictation models; an explicit empty list clears them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dictation_model_ids: Option<Vec<String>>,
        /// Omission retains live decision models; an explicit empty list clears them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision_model_ids: Option<Vec<String>>,
        /// Marks the setup's credential and usage limits as supplied by the gateway operator;
        /// accepted only from the operator's local connection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        operator_managed: bool,
    },
    /// Selects the remove provider case.
    RemoveProvider {
        /// The request identifier.
        request_id: Arc<str>,
        /// The instance.
        instance: String,
    },
    /// Selects the create pairing code case.
    CreatePairingCode {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the start provider login case.
    StartProviderLogin {
        /// The request identifier.
        request_id: Arc<str>,
        /// The provider.
        provider: String,
    },
    /// Selects the get profile case.
    GetProfile {
        /// The request identifier.
        request_id: Arc<str>,
        /// What to read beyond identity and token usage.
        parts: ProfileParts,
    },
    /// Reserve a test receiver for an unsaved named watch.
    PrepareWatch {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
        /// Event name matched by the eventual watch.
        name: String,
    },
    /// Change verification and filters on a prepared receiver.
    ConfigureWatch {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Prepared receiver identity.
        setup_id: Arc<str>,
        /// Verification, matching and projection rules.
        config: Box<super::WebhookReceiverConfig>,
        /// Provider-supplied secret, or generate one when omitted.
        secret: Option<String>,
    },
    /// Read recent admission outcomes for a saved receiver.
    WatchHistory {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Saved automation receiving the event.
        routine_id: Arc<str>,
    },
    /// Read the latest sender receipt during setup.
    GetWatchSetup {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Setup returned by prepare_watch.
        setup_id: Arc<str>,
    },
    /// Exercise the prepared receiver with a sample delivery.
    TestWatchSetup {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Setup returned by prepare_watch.
        setup_id: Arc<str>,
    },
    /// Create a validated routine definition.
    CreateRoutine {
        /// Request identity.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
        /// Adopt this prepared receiver atomically with the new rule.
        watch_setup_id: Option<Arc<str>>,
        /// Editable content and exact bindings.
        definition: RoutineDefinition,
    },
    /// List the current routine definitions.
    ListSubscriptions {
        /// Client correlation ID.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
    },
    /// Save an independent reporting or control binding.
    SetSubscription {
        /// Client correlation ID.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
        /// Saved trigger and action.
        binding: super::HookBinding<super::BotAction>,
        /// Admit future matching events.
        enabled: bool,
    },
    /// Remove an independent binding and cancel its pending actions.
    DeleteSubscription {
        /// Client correlation ID.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
        /// Binding identity scoped to this Bot.
        binding_id: Arc<str>,
    },
    /// Replace a scoped HTTPS producer credential, revoking its predecessor.
    ConnectWatch {
        /// Request identity.
        request_id: Arc<str>,
        /// Named-event automation to connect.
        routine_id: Arc<str>,
        /// Replacement supplied by the sender, or omitted to generate one.
        #[serde(skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
    },
    /// Revoke remote delivery while retaining the saved watch.
    DisconnectWatch {
        /// Request identity.
        request_id: Arc<str>,
        /// Named-event automation to disconnect.
        routine_id: Arc<str>,
    },
    /// Replace the event names a saved watch accepts; its credential is untouched.
    SetWatchEvents {
        /// Request identity.
        request_id: Arc<str>,
        /// Named-event automation to change.
        routine_id: Arc<str>,
        /// Event names to accept. An empty list accepts all.
        events: Vec<String>,
    },
    /// List routines.
    ListRoutines {
        /// Request identity.
        request_id: Arc<str>,
        /// Optional owning Bot.
        bot_id: Option<Arc<str>>,
    },
    /// Apply the same typed command used by timers and hooks.
    RoutineCommand {
        /// Request and command identity.
        request_id: Arc<str>,
        /// Target and action.
        command: super::RoutineCommand,
    },
    /// Record a named custom event for one Bot, as that Bot's `emit_hook` tool does.
    EmitHook {
        /// Optional exclusive receiver for the local script.
        receiver: Option<String>,
        /// Stable producer identity for one retryable delivery.
        delivery_key: Option<String>,
        /// Request and event identity.
        request_id: Arc<str>,
        /// The Bot the event is attributed to.
        bot_id: Arc<str>,
        /// The custom event name.
        name: String,
        /// JSON evidence carried by the event.
        data: Value,
    },
    /// Selects the list routine history case.
    ListRoutineHistory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Option<Arc<str>>,
    },
    /// Selects the delete routine run case.
    DeleteRoutineRun {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
    },
    /// Selects the get routine run preview case.
    GetRoutineRunPreview {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identifier.
        id: Arc<str>,
        /// A cursor from an earlier run page; `None` asks for the newest turn.
        before: Option<HistoryCursor>,
    },
}

/// One gateway-to-client frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServerFrame {
    /// Gateway communication contract.
    pub wire: u16,
    #[serde(flatten)]
    /// The message.
    pub message: ServerMessage,
}

impl<'de> Deserialize<'de> for ServerFrame {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (wire, message) = deserialize_envelope(deserializer)?;
        let message = serde_json::from_value(message).map_err(D::Error::custom)?;
        Ok(Self { wire, message })
    }
}

impl ServerFrame {
    /// Wraps a message in the current protocol version.
    #[must_use]
    pub const fn new(message: ServerMessage) -> Self {
        Self {
            wire: WIRE,
            message,
        }
    }
}

/// Results and broadcasts emitted by the gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ServerMessage {
    /// Acknowledges showing the gateway-owned computer.
    ComputerOpened {
        /// The request identifier.
        request_id: Arc<str>,
        /// The chat whose browser tab was shown.
        session_id: SessionId,
    },
    /// Acknowledges opening or closing this connection's desktop stream.
    DesktopStreamState {
        /// The request identifier.
        request_id: Arc<str>,
        /// Whether the stream is open.
        enabled: bool,
    },
    /// Ordered RFB bytes from the gateway desktop.
    DesktopData {
        /// The raw RFB data, limited to [`MAX_DESKTOP_CHUNK_BYTES`](crate::wire::MAX_DESKTOP_CHUNK_BYTES).
        #[serde(with = "desktop_bytes")]
        data: Vec<u8>,
    },
    /// The gateway's current desktop lease, relative to this connection.
    DesktopControlState {
        /// The acknowledged request, or absent for a broadcast update.
        request_id: Option<Arc<str>>,
        /// Whether execution is held for pending or granted human control.
        enabled: bool,
        /// Whether this connection owns control.
        is_owner: bool,
        /// The controlling chat, or the latest agent chat when watching.
        session_id: Option<SessionId>,
    },
    /// A committed source changed; clients refresh their existing snapshots.
    HookEvent {
        /// Committed typed lifecycle fact.
        event: super::HookEvent,
    },
    /// Fresh measured storage usage.
    StorageUsage {
        /// Correlates this response with its request.
        request_id: Arc<str>,
        /// Measured storage ownership and totals.
        usage: Arc<crate::storage_usage::StorageUsage>,
    },
    /// Collector configuration and delivery state.
    Telemetry {
        /// Correlates this response with its request.
        request_id: Arc<str>,
        /// Current collector configuration revision.
        revision: u64,
        /// Configured collectors.
        sinks: Vec<crate::telemetry::TelemetrySinkReport>,
    },
    /// Requests the local renderer's assigned page for one chat.
    BrowserPageRequested {
        /// The request identifier.
        request_id: Arc<str>,
        /// The chat identifier.
        session_id: SessionId,
        /// Whether the human explicitly asked to activate this page.
        foreground: bool,
    },
    /// Selects the desktop control requested case.
    DesktopControlRequested {
        /// The request identifier.
        request_id: Arc<str>,
        /// The execution identifier.
        execution_id: String,
        /// The session identifier.
        session_id: SessionId,
        /// The request.
        request: Value,
    },
    /// Selects the desktop control ended case.
    DesktopControlEnded {
        /// The execution identifier.
        execution_id: String,
    },
    /// Selects the paired case.
    Paired {
        /// The client identifier.
        client_id: String,
        /// The token.
        token: String,
    },
    /// Selects the authenticated case.
    Authenticated,
    /// Selects the ready case.
    Ready {
        /// The payload.
        payload: ReadyPayload,
    },
    /// Selects the session opened case.
    SessionOpened {
        /// The request identifier.
        request_id: Arc<str>,
        /// The payload.
        payload: SessionReadyPayload,
    },
    /// Selects the session replay complete case.
    SessionReplayComplete {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
    },
    /// One older history page, to prepend: a turn of the chat itself or, past its first
    /// turn, of the chat it was forked from.
    SessionHistory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The page.
        page: TranscriptPage,
        /// The cursor of the next older page.
        next: Option<HistoryCursor>,
    },
    /// The opened chat's whole live transcript, replacing whatever the client showed.
    SessionTranscript {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The last journal sequence the page includes; later agent events apply to it.
        through_sequence: u64,
        /// The page.
        page: TranscriptPage,
        /// The cursor of the next older page.
        next: Option<HistoryCursor>,
    },
    /// Selects the session changed case.
    SessionChanged {
        /// The payload.
        payload: SessionReadyPayload,
    },
    /// Replaces an opened chat's capability metadata after compaction or a model change.
    SessionMetaChanged {
        /// The session identifier.
        session_id: SessionId,
        /// The contributions.
        contributions: Vec<FrontendContribution>,
        /// The usage-meter denominator.
        context_limit_tokens: Option<i64>,
    },
    /// Computer control in this chat needs a desktop host, and this connection can be one.
    DesktopHostRequested {
        /// The session identifier.
        session_id: SessionId,
    },
    /// Replaces the opened chat's message pins without refreshing its runtime state.
    MessagePinsChanged {
        /// The session identifier.
        session_id: SessionId,
        /// Pinned assistant messages, in transcript order.
        pinned_messages: BTreeSet<MessageTarget>,
    },
    /// Current cumulative transcript of a live recording.
    DictationPartial {
        /// Original request ID.
        request_id: Arc<str>,
        /// Complete text so far.
        text: String,
    },
    /// Final transcript of a recording.
    DictationTranscript {
        /// Original request ID.
        request_id: Arc<str>,
        /// Complete transcription.
        text: String,
    },

    /// Selects the realtime voice started case.
    RealtimeVoiceStarted {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The voice identifier.
        voice_id: Arc<str>,
        /// The answer sdp.
        answer_sdp: String,
    },
    /// Selects the realtime voice failed case.
    RealtimeVoiceFailed {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The message.
        message: Arc<str>,
        /// Why a model provider call failed, when one did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<mobius::FailureClass>,
    },
    /// Selects the realtime voice ended case.
    RealtimeVoiceEnded {
        /// The session identifier.
        session_id: SessionId,
        /// The voice identifier.
        voice_id: Arc<str>,
        /// The reason.
        reason: Option<String>,
        /// Why a model provider call failed, when one did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<mobius::FailureClass>,
    },
    /// The provider accepted the requests for every model in the submitted group.
    ProviderGroupTested {
        /// Request correlation.
        request_id: Arc<str>,
    },
    /// Selects the gateway configured case.
    GatewayConfigured {
        /// The request identifier.
        request_id: Arc<str>,
        /// The payload.
        payload: ReadyPayload,
    },
    /// Every harness's memories.
    Memories {
        /// The request identifier.
        request_id: Arc<str>,
        /// The memories.
        memories: Vec<MemoryRecord>,
    },
    /// Selects the contributions case.
    Contributions {
        /// The request identifier.
        request_id: Arc<str>,
        /// The contributions.
        contributions: Vec<FrontendContribution>,
    },
    /// Selects the accepted case.
    Accepted {
        /// The request identifier.
        request_id: Arc<str>,
    },
    /// Selects the session file upload ready case.
    SessionFileUploadReady {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The upload identifier.
        upload_id: String,
        /// The max chunk bytes.
        max_chunk_bytes: usize,
    },
    /// Selects the session file upload chunk accepted case.
    SessionFileUploadChunkAccepted {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The upload identifier.
        upload_id: String,
        /// The next offset.
        next_offset: u64,
    },
    /// Selects the session file upload completed case.
    SessionFileUploadCompleted {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The file.
        file: SessionFileReference,
    },
    /// Selects the session files case.
    SessionFiles {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The files.
        files: Vec<SessionFileRecord>,
    },
    /// Selects the session file chunk case.
    SessionFileChunk {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The file identifier.
        file_id: String,
        /// The offset.
        offset: u64,
        #[serde(with = "base64_bytes")]
        /// The data.
        data: Vec<u8>,
        /// The next offset.
        next_offset: Option<u64>,
    },
    /// Selects the rejected case.
    Rejected {
        /// The request identifier.
        request_id: Arc<str>,
        /// The code.
        code: String,
        /// The message.
        message: Arc<str>,
        /// The fatal.
        fatal: bool,
    },
    /// Selects the agent event case.
    AgentEvent {
        /// Shared across the token events retained by a running session.
        session_id: SessionId,
        /// The record.
        record: RecordedEvent,
        /// The transcript changes this event makes, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        transcript: Vec<TranscriptOp>,
        /// Committed execution statistics ordered by this event, omitted on text-only updates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_stats: Option<Arc<RunStats>>,
    },
    /// Selects the sessions case.
    Sessions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The request identifier.
        request_id: Option<Arc<str>>,
        /// The sessions.
        sessions: Vec<SessionRecord>,
    },
    /// Selects the background approvals case.
    BackgroundApprovals {
        /// The approvals.
        approvals: Vec<Arc<BackgroundApproval>>,
    },
    /// The whole visible session catalog, in order, relative to the catalog this
    /// connection last received; unsolicited catalog updates arrive only in this form.
    SessionsChanged {
        /// Every session of the catalog, unchanged ones by ID.
        sessions: Vec<SessionSlot>,
        /// The new catalog's revision.
        revision: String,
    },

    /// Selects the bot sessions case.
    BotSessions {
        /// The request identifier.
        request_id: Arc<str>,
        /// The bot identifier.
        bot_id: Arc<str>,
        /// The sessions.
        sessions: Vec<SessionRecord>,
    },
    /// Selects the bots case.
    Bots {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The request identifier.
        request_id: Option<Arc<str>>,
        /// The bots.
        bots: Vec<BotRecord>,
    },

    /// Selects the clients case.
    Clients {
        /// The request identifier.
        request_id: Arc<str>,
        /// The current client identifier.
        current_client_id: String,
        /// The clients.
        clients: Vec<ClientStatus>,
    },
    /// Selects the provider credential cleared case.
    ProviderCredentialCleared {
        /// The request identifier.
        request_id: Arc<str>,
        /// The instance.
        instance: String,
    },
    /// Selects the provider credential saved case.
    ProviderCredentialSaved {
        /// The request identifier.
        request_id: Arc<str>,
        /// The instance.
        instance: String,
        /// The provider.
        provider: String,
    },
    /// Selects the pairing code case.
    PairingCode {
        /// The request identifier.
        request_id: Arc<str>,
        /// The code.
        code: String,
        /// The expires at.
        expires_at: i64,
    },
    /// Selects the provider login started case.
    ProviderLoginStarted {
        /// The request identifier.
        request_id: Arc<str>,
        /// The login identifier.
        login_id: String,
        /// The provider.
        provider: String,
        /// The verification URL.
        verification_url: String,
        /// The user code.
        user_code: String,
    },
    /// Selects the provider login finished case.
    ProviderLoginFinished {
        /// The request identifier.
        request_id: Arc<str>,
        /// The login identifier.
        login_id: String,
        /// The provider.
        provider: String,
    },
    /// Selects the git credential status case.
    GitCredentialStatus {
        /// The request identifier.
        request_id: Arc<str>,
        /// The available.
        available: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        /// The username.
        username: Option<String>,
    },
    /// Selects the ssh identities case.
    SshIdentities {
        /// The request identifier.
        request_id: Arc<str>,
        /// The identities.
        identities: Vec<SshIdentityRecord>,
    },
    /// Selects the profile case.
    Profile {
        /// The request identifier.
        request_id: Arc<str>,
        /// The profile.
        profile: ProfileSnapshot,
    },
    /// Selects the git diff case.
    GitDiff {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The scope.
        scope: GitDiffScope,
        /// The diff.
        diff: String,
        /// Whether the diff was cut to the frame budget.
        truncated: bool,
    },
    /// Line totals of a Git diff.
    GitDiffTotals {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The scope.
        scope: GitDiffScope,
        /// The totals.
        totals: DiffTotals,
    },
    /// Selects the directories case.
    Directories {
        /// The request identifier.
        request_id: Arc<str>,
        /// The listing.
        listing: DirectoryListing,
    },
    /// Selects the workspace files case.
    WorkspaceFiles {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The files.
        files: Vec<WorkspaceFileRecord>,
        /// The truncated.
        truncated: bool,
    },
    /// Selects the workspace file chunk case.
    WorkspaceFileChunk {
        /// The request identifier.
        request_id: Arc<str>,
        /// The session identifier.
        session_id: SessionId,
        /// The path.
        path: String,
        /// The offset.
        offset: u64,
        #[serde(with = "base64_bytes")]
        /// The data.
        data: Vec<u8>,
        /// The next offset.
        next_offset: Option<u64>,
    },
    /// Selects the routines case.
    Subscriptions {
        /// Client correlation ID.
        request_id: Arc<str>,
        /// Owning Bot.
        bot_id: Arc<str>,
        /// Independent saved event bindings.
        subscriptions: Vec<super::BotSubscription>,
    },
    /// Refresh visible subscriptions for one Bot.
    SubscriptionsChanged {
        /// Owning Bot.
        bot_id: Arc<str>,
    },
    /// OAuth 2.1 browser authorization challenge for a Connector.
    ConnectorAuthStarted {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Connector identifier being authorized.
        id: Arc<str>,
        /// Authorization URL to open in `ASWebAuthenticationSession` or system browser.
        auth_url: String,
        /// State parameter correlating the redirect callback.
        state: String,
        /// Whether the gateway is listening on localhost to complete the callback automatically.
        local_callback: bool,
    },
    /// Connection details for a temporary receiver. It dispatches no automation.
    WatchPrepared {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Pass this identity to create_routine to keep this receiver.
        setup_id: Arc<str>,
        /// Receiver path on this gateway.
        path: String,
    },
    /// A verified sample pushed only to its observing client.
    WatchSampleReceived {
        /// Redacted sender event.
        sample: super::WatchSample,
    },
    /// Saved receiver status and recent HTTP outcomes.
    WatchHistoryResult {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Saved automation receiving the event.
        routine_id: Arc<str>,
        /// Whether this automation has a receiver.
        connected: bool,
        /// Which side supplies a replacement credential.
        secret_source: super::ReceiverSecretSource,
        /// Event names the receiver accepts. An empty list accepts all.
        events: Vec<String>,
        /// Up to ten recent admission outcomes, newest first.
        deliveries: Vec<super::WatchDelivery>,
    },
    /// A sender receipt belongs to this specific preparation.
    WatchSetupStatus {
        /// Paired request identity.
        request_id: Arc<str>,
        /// Temporary receiver identity.
        setup_id: Arc<str>,
        /// Last real sender delivery in Unix seconds.
        received_at: Option<i64>,
    },
    /// One-time producer setup, delivered only to the requesting paired client.
    WatchConnected {
        /// Request identity.
        request_id: Arc<str>,
        /// Automation restricted to this credential.
        routine_id: Arc<str>,
        /// HTTPS path on this gateway.
        path: String,
        /// New bearer credential.
        secret: String,
    },
    /// Automation saved by this create request.
    RoutineCreated {
        /// The request identifier.
        request_id: Arc<str>,
        /// The newly saved automation.
        routine: Box<Routine>,
    },
    /// Listed routines.
    Routines {
        /// The request identifier.
        request_id: Arc<str>,
        /// The routines.
        routines: Vec<Routine>,
    },
    /// The result of `switch_bot_models`.
    BotModelsSwitched {
        /// The request identifier.
        request_id: Arc<str>,
        /// What changed.
        switch: BotModelSwitch,
    },
    /// One routine or run changed.
    RoutineChanged {
        /// What changed.
        change: RoutineChange,
    },
    /// Selects the routine history case.
    RoutineHistory {
        /// The request identifier.
        request_id: Arc<str>,
        /// The runs.
        runs: Vec<RoutineRun>,
    },
    /// Selects the routine run preview case.
    RoutineRunPreview {
        /// The request identifier.
        request_id: Arc<str>,
        /// The preview.
        preview: RoutineRunPreview,
    },
    /// Selects the error case.
    Error {
        /// The code.
        code: String,
        /// The message.
        message: Arc<str>,
        /// The fatal.
        fatal: bool,
    },
}

/// One gateway response failure with its connection-level terminality preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayResponseError<'a> {
    /// The message.
    pub message: &'a str,
    /// The fatal.
    pub fatal: bool,
}

impl ServerMessage {
    /// Returns the error which terminates a wait for `request_id`, if any.
    ///
    /// A correlated rejection terminates that request. An uncorrelated global error
    /// only terminates a wait when it also terminates the connection.
    #[must_use]
    pub fn response_error(&self, request_id: Option<&str>) -> Option<GatewayResponseError<'_>> {
        match self {
            Self::Rejected {
                request_id: actual,
                message,
                fatal,
                ..
            } if request_id == Some(&**actual) => Some(GatewayResponseError {
                message,
                fatal: *fatal,
            }),
            Self::Error {
                message,
                fatal: true,
                ..
            } => Some(GatewayResponseError {
                message,
                fatal: true,
            }),
            _ => None,
        }
    }
}
