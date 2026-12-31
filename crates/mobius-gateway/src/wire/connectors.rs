//! Declarative wire types for gateway-managed Connectors (MCP, OAuth, skills, and automations).

use std::collections::BTreeMap;
use std::sync::Arc;

use mobius::protocol::FrontendSymbol;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AutomationRecipe, ReceiverPreset};

/// How an OAuth 2.1 Connector obtains its client registration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorOauthClientMode {
    /// RFC 9728 / OAuth 2.1 Dynamic Client Registration (1-tap zero-setup).
    #[default]
    Dcr,
    /// Owner supplies a personal OAuth client ID (and optional secret) once per auth group.
    UserProvided,
    /// Client exchanges the authorization code via an external OAuth relay and supplies tokens.
    CloudRelay,
}

/// How a Connector authenticates to its remote MCP or API endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectorAuthSpec {
    /// No API credential required (public MCP or skills/webhook only).
    #[default]
    None,
    /// OAuth 2.1 with PKCE (Dynamic Client Registration by default, or user/relay client).
    Oauth2 {
        /// Optional shared credential group so multiple services share one OAuth sign-in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<Arc<str>>,
        /// How the OAuth client ID is obtained.
        #[serde(default)]
        client_mode: ConnectorOauthClientMode,
        /// Optional public OAuth client ID (for example a Cloud-relayed or public PKCE app).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<Arc<str>>,
        /// Explicit authorization endpoint; discovered via RFC 9728 when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization_url: Option<Arc<str>>,
        /// Explicit token endpoint; discovered via RFC 9728 when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_url: Option<Arc<str>>,
        /// OAuth scopes requested by this Connector.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scopes: Vec<String>,
        /// Extra authorization query parameters (for example offline access or incremental grants).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        extra_params: BTreeMap<String, String>,
        /// Optional URL for creating a personal OAuth client when `client_mode = user_provided`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup_url: Option<Arc<str>>,
        /// Optional setup guidance displayed in clients.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup_instructions: Option<Arc<str>>,
    },
    /// Static Bearer or API key secret injected on outbound requests by the gateway host.
    Bearer {
        /// Display label for the secret input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<Arc<str>>,
        /// Header name (`Authorization` by default).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<Arc<str>>,
        /// Header value prefix (`"Bearer "` by default; empty string for a raw header value).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<Arc<str>>,
        /// Optional URL where the user generates the token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup_url: Option<Arc<str>>,
        /// Optional setup guidance displayed in clients.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup_instructions: Option<Arc<str>>,
    },
}

/// Declarative webhook auto-provisioning executed by the gateway using the Connector's Bearer token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorWebhookProvision {
    /// HTTPS endpoint to POST to create the webhook.
    pub create_url: Arc<str>,
    /// Optional HTTPS endpoint template containing `{id}` to DELETE on disconnect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_url: Option<Arc<str>>,
    /// JSON request body template where `{webhook_url}` and `{events}` are substituted.
    pub body: Value,
    /// JSON Pointer into the create response for the remote webhook identifier.
    pub id_pointer: Arc<str>,
    /// JSON Pointer into the create response for the returned signing secret.
    pub secret_pointer: Arc<str>,
}

/// One inline Markdown skill bundled with a remote Connector manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorSkillSpec {
    /// Stable kebab-case skill name.
    pub name: String,
    /// One-line summary shown in the skill catalog.
    pub description: String,
    /// Complete Markdown skill body.
    pub body: String,
}

/// Declarative remote Connector manifest sent to `InstallConnector`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorSpec {
    /// Stable kebab-case connector slug (becomes `connector:<name>`).
    pub name: String,
    /// Display title shown in clients (defaults to `name` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Arc<str>>,
    /// Short summary of what this Connector unlocks.
    #[serde(default)]
    pub description: String,
    /// Optional semantic fallback icon symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<FrontendSymbol>,
    /// Optional remote PNG/WebP icon URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<Arc<str>>,
    /// Optional remote Streamable HTTP MCP endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_url: Option<Arc<str>>,
    /// Authentication primitive for this Connector.
    #[serde(default)]
    pub auth: ConnectorAuthSpec,
    /// Optional inline Markdown skills materialized into an immutable snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<ConnectorSkillSpec>,
    /// Optional webhook receiver preset contributed to Automations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<ReceiverPreset>,
    /// Optional automatic webhook registration after OAuth/Bearer connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_provision: Option<ConnectorWebhookProvision>,
    /// Optional guided Automation recipe contributed by this Connector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<AutomationRecipe>,
}

/// One discovered MCP tool summary published on `ExtensionRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionToolRecord {
    /// Tool name exposed to the model (namespaced by connector).
    pub name: Arc<str>,
    /// Tool description reported by the MCP server.
    pub description: Arc<str>,
    /// Whether the MCP server explicitly annotated this tool as read-only.
    pub read_only: bool,
}

/// Auth state of an installed Connector (never includes secrets).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorAuthState {
    /// No credential required.
    #[default]
    NotRequired,
    /// Credential has not been connected yet.
    Disconnected,
    /// Authenticated and ready for tool calls.
    Connected,
}
