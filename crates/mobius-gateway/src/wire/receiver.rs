//! Declarative configuration of an external event receiver.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Source of an event name or a delivery identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiverField {
    /// A single request header.
    Header(String),
    /// A JSON Pointer into the normalized body.
    Pointer(String),
}

/// Message framing covered by the HMAC signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignedContent {
    /// The exact request body.
    #[default]
    Body,
    /// Timestamp, dot, raw body. Timestamp and candidate signatures share a header.
    TimestampEnvelope,
    /// Version, colon, timestamp, colon, raw body.
    VersionTimestampBody,
    /// Delivery ID, dot, timestamp, dot, raw body.
    IdTimestampBody,
}

/// Request authentication at the ingress boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReceiverAuth {
    /// Authorization bearer.
    #[default]
    Bearer,
    /// Exact token in a configurable header.
    StaticHeader {
        /// Header containing the token.
        header: String,
    },
    /// Explicit opt-in URL token.
    QueryToken {
        /// Query parameter containing the token.
        parameter: String,
    },
    /// HMAC of the exact signed content.
    HmacSha256 {
        /// Header carrying the signature.
        header: String,
        /// Text preceding the encoded signature.
        #[serde(default)]
        prefix: String,
        /// Framing included in the signature.
        #[serde(default)]
        content: SignedContent,
        /// Whether signatures use base64 instead of hexadecimal.
        #[serde(default)]
        base64: bool,
        /// Header carrying the signed Unix time in seconds.
        timestamp_header: Option<String>,
        /// JSON Pointer to a signed body timestamp in milliseconds.
        timestamp_pointer_ms: Option<String>,
        /// Maximum permitted timestamp skew in seconds.
        window_seconds: Option<u32>,
    },
}

/// Verification response which never enqueues an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReceiverChallenge {
    /// Echo a string from a verified JSON body.
    Json {
        /// Body field identifying a challenge request.
        type_field: String,
        /// Value that identifies a verification request.
        type_value: String,
        /// Body field containing the challenge to echo.
        challenge_field: String,
    },
    /// Echo the challenge for an expected subscription.
    Query {
        /// Query parameter containing the challenge.
        parameter: String,
        /// Additional query values required for the handshake.
        required: BTreeMap<String, String>,
    },
}

/// Receiver verification, matching and context projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookReceiverConfig {
    /// Where a replacement signing secret comes from.
    pub secret_source: ReceiverSecretSource,
    /// Verification applied before dispatch.
    pub auth: ReceiverAuth,
    /// Optional sender-provided retry identity.
    pub delivery_id: Option<ReceiverField>,
    /// Where to read the event name.
    pub event_type: Option<ReceiverField>,
    /// Event names to accept. An empty list accepts all.
    pub events: Vec<String>,
    /// Exact scalar matches indexed by JSON Pointer.
    pub matches: BTreeMap<String, Value>,
    /// Output label to input JSON Pointer.
    pub fields: BTreeMap<String, String>,
    /// Optional verification exchange for new senders.
    pub challenge: Option<ReceiverChallenge>,
}

/// Which side creates the shared webhook secret for a preset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiverSecretSource {
    /// The gateway generates the secret and the user copies it into the sender.
    #[default]
    Generated,
    /// The external sender generates the secret and the user pastes it into the gateway.
    Provided,
}

/// A gateway-owned template rendered by all interactive clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverPreset {
    /// Stable template identifier.
    pub id: String,
    /// Name shown to the user.
    pub label: String,
    /// Semantic glyph shown on the source tile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<mobius::protocol::FrontendSymbol>,
    /// Setup guidance supplied by the gateway.
    pub instructions: String,
    /// Whether the gateway generates the secret or the user pastes one from the sender.
    #[serde(default)]
    pub secret_source: ReceiverSecretSource,
    /// Common event types offered as quick filter choices by clients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_events: Vec<String>,
    /// HTTP receiver settings. A local script uses the scoped gateway command instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<WebhookReceiverConfig>,
}

/// Latest verified draft event. Only the client observing this setup receives a push.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Eq)]
pub struct WatchSample {
    /// Identity of the draft receiver.
    pub setup_id: String,
    /// Gateway receipt time in Unix seconds.
    pub received_at: i64,
    /// Event type extracted from the request.
    pub event_name: String,
    /// Media type and byte count for HTTP samples. Excludes credentials and query parameters.
    pub headers_summary: Option<String>,
    /// Redacted, bounded evidence for the inspector.
    pub preview: String,
    /// Whether this event passes the configured filters.
    pub matched: bool,
}

/// One HTTP admission decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchDelivery {
    /// Gateway receipt time in Unix seconds.
    pub received_at: i64,
    /// Admission outcome for this receipt.
    pub status: String,
    /// HTTP status associated with this outcome.
    pub http_status: u16,
}
