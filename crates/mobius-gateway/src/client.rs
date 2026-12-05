//! Reusable async client for CLI and native frontends.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use mobius::protocol::tls::external::TrustRoots;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::http::uri::Authority;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Request};

use crate::wire::read_frame_with_limit;
use crate::wire::{
    CatalogHint, ClientCapabilities, ClientFrame, ClientMessage, FrameReader,
    MAX_PRE_AUTH_FRAME_BYTES, ServerFrame, ServerMessage, read_frame, validate_versions,
    websocket_error, write_frame,
};
use crate::{Error, Result};

const DEFAULT_ENDPOINT: &str = "tcp://127.0.0.1:8741";

/// Maximum number of frames a focused client flow may temporarily defer.
pub const MAX_PENDING_FRAMES: usize = 1024;

trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> Transport for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

type BoxedTransport = Box<dyn Transport>;

const GATEWAY_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Validated plaintext-loopback, authenticated-root TLS, or WSS endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    security: Security,
    host: String,
    port: u16,
    websocket_authorization: Option<HeaderValue>,
    relay_roots: TrustRoots,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Security {
    Plaintext,
    Tls,
    WebSocketTls,
}

/// Token returned while pairing a new client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedClient {
    /// The client identifier.
    pub client_id: String,
    /// The token.
    pub token: String,
}

/// What a connection sends with its authentication.
#[derive(Debug, Default)]
pub struct ConnectOptions {
    /// The catalog this client already holds, or does not need.
    pub catalog: CatalogHint,
    /// Requests sent right behind authentication; the gateway answers them after Ready.
    pub pipelined: Vec<ClientMessage>,
}

/// Connected client before its command and event halves are separated.
#[derive(Debug)]
pub struct GatewayClient {
    sender: GatewaySender,
    events: GatewayEvents,
}

/// Cloneable framed command writer.
#[derive(Clone)]
pub struct GatewaySender {
    writer: Arc<Mutex<Option<WriteHalf<BoxedTransport>>>>,
}

impl fmt::Debug for GatewaySender {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GatewaySender")
            .finish_non_exhaustive()
    }
}

/// Single-owner framed event reader.
pub struct GatewayEvents {
    reader: FrameReader<ReadHalf<BoxedTransport>>,
    pending: VecDeque<ServerFrame>,
    scoped_deferred: usize,
}

impl fmt::Debug for GatewayEvents {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GatewayEvents")
            .field("pending", &self.pending)
            .field("scoped_deferred", &self.scoped_deferred)
            .finish_non_exhaustive()
    }
}

/// A focused read which restores every explicitly deferred frame when it ends.
#[derive(Debug)]
pub struct GatewayEventScope<'a> {
    events: &'a mut GatewayEvents,
    deferred: Vec<ServerFrame>,
}

impl Endpoint {
    /// Resolves `MOBIUS_GATEWAY_ENDPOINT`, defaulting to local plaintext.
    /// # Errors
    ///
    /// Returns an error if the input cannot be parsed or validated.
    pub fn from_env() -> Result<Self> {
        env::var("MOBIUS_GATEWAY_ENDPOINT")
            .unwrap_or_else(|_| DEFAULT_ENDPOINT.into())
            .parse()
    }

    /// Returns whether this endpoint uses loopback-only plaintext transport.
    #[must_use]
    pub const fn is_plaintext(&self) -> bool {
        matches!(self.security, Security::Plaintext)
    }

    /// Returns whether this endpoint uses secure WebSocket transport.
    #[must_use]
    pub const fn is_websocket(&self) -> bool {
        matches!(self.security, Security::WebSocketTls)
    }

    /// Requires public CA roots for a known hosted WSS relay. The inner channel is always pinned.
    /// The application must first verify the endpoint against its bundled service origin.
    /// # Errors
    /// Returns an error for endpoints other than WSS on port 443.
    pub fn with_hosted_relay(mut self) -> Result<Self> {
        if !self.is_websocket() || self.port != 443 {
            return Err(Error::Invalid(
                "hosted relay requires WSS on port 443".into(),
            ));
        }
        self.relay_roots = TrustRoots::Public;
        Ok(self)
    }

    /// Adds a bearer credential to the secure WebSocket upgrade only.
    /// The caller must verify that this endpoint is trusted to receive the credential.
    /// Gateway protocol authentication remains separate.
    /// # Errors
    ///
    /// Returns an error for other transports or an invalid bearer credential.
    pub fn with_websocket_bearer(mut self, token: &str) -> Result<Self> {
        if !self.is_websocket()
            || token.is_empty()
            || token.bytes().any(|byte| !byte.is_ascii_graphic())
        {
            return Err(Error::Invalid(
                "invalid secure WebSocket bearer credential".into(),
            ));
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|error| {
            Error::Invalid(format!(
                "invalid secure WebSocket bearer credential: {error}"
            ))
        })?;
        value.set_sensitive(true);
        self.websocket_authorization = Some(value);
        Ok(self)
    }

    /// Reports whether the endpoint accepts a TCP connection within `timeout`, without
    /// authenticating; a client uses it to decide when a full reconnect is worth trying.
    pub async fn is_reachable(&self, timeout: std::time::Duration) -> bool {
        let address = format_address(&self.host, self.port);
        matches!(
            tokio::time::timeout(timeout, TcpStream::connect(address)).await,
            Ok(Ok(_))
        )
    }

    /// Returns the validated endpoint host for server-side routing policy.
    #[must_use]
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    async fn connect(&self, credential: &str) -> Result<BoxedTransport> {
        if self.is_websocket() {
            return self
                .connect_websocket(crate::channel::credential_key(credential)?, credential)
                .await;
        }
        let address = format_address(&self.host, self.port);
        let stream = TcpStream::connect(&address).await?;
        self.secure_tcp(stream, credential).await
    }

    async fn secure_tcp(&self, stream: TcpStream, credential: &str) -> Result<BoxedTransport> {
        static TLS_CLIENT_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
        stream.set_nodelay(true)?;
        if self.security == Security::Plaintext {
            let peer = stream.peer_addr()?;
            if !peer.ip().is_loopback() {
                return Err(Error::Invalid(
                    "plaintext gateway connections are restricted to loopback".into(),
                ));
            }
            return Ok(Box::new(stream));
        }
        let config = if let Some(config) = TLS_CLIENT_CONFIG.get() {
            config
        } else {
            let trusted = mobius::protocol::tls::client_config()
                .map_err(|e| Error::Invalid(format!("direct TLS trust configuration: {e}")))?;
            TLS_CLIENT_CONFIG.get_or_init(|| trusted)
        };
        let name = ServerName::try_from(self.host.clone()) // rules-allow: the TLS session owns its server name
            .map_err(|error| {
                Error::Invalid(format!("TLS endpoint has an invalid server name: {error}"))
            })?;
        let mut stream = tokio::time::timeout(
            GATEWAY_HANDSHAKE_TIMEOUT,
            TlsConnector::from(Arc::clone(config)).connect(name, stream),
        )
        .await
        .map_err(|elapsed| Error::Protocol(format!("gateway TLS handshake timed out: {elapsed}")))?
        .map_err(|error| Error::Protocol(format!("TLS handshake failed: {:?}", error.kind())))?;
        crate::channel::verify_gateway(&mut stream, credential).await?;
        Ok(Box::new(stream))
    }

    pub(crate) async fn local_gateway_version(
        &self,
        mut listen: std::net::SocketAddr,
        token: &str,
    ) -> Result<String> {
        if self.is_websocket() {
            return Err(Error::Invalid(
                "local gateway control requires TCP or TLS".into(),
            ));
        }
        if listen.ip().is_unspecified() {
            listen.set_ip(match listen.ip() {
                IpAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        let transport = self
            .secure_tcp(TcpStream::connect(listen).await?, token)
            .await?;
        let (reader, mut writer) = tokio::io::split(transport);
        let mut reader = FrameReader::new(reader);
        write_frame(
            &mut writer,
            &ClientFrame::new(ClientMessage::Authenticate {
                token: self.wire_credential(token).into(),
                client: ClientCapabilities::default(),
                catalog: CatalogHint::default(),
            }),
        )
        .await?;
        let response = read_frame_with_limit::<ServerFrame>(&mut reader, 4 * 1024)
            .await?
            .ok_or_else(|| {
                Error::Protocol("gateway closed during version authentication".into())
            })?;
        validate_versions(crate::wire::WIRE, response.wire)?;
        match response.message {
            ServerMessage::Authenticated => {}
            ServerMessage::Error { code, message, .. } => {
                return Err(connection_error(&code, &message));
            }
            _ => {
                return Err(Error::Protocol(
                    "gateway did not authenticate the version check".into(),
                ));
            }
        }
        let mut frame = read_frame::<serde_json::Value>(&mut reader)
            .await?
            .ok_or_else(|| {
                Error::Protocol("gateway disconnected before reporting its version".into())
            })?;
        if frame.get("type").and_then(serde_json::Value::as_str) != Some("ready")
            || frame.get("wire").and_then(serde_json::Value::as_u64)
                != Some(u64::from(crate::wire::WIRE))
        {
            return Err(Error::Protocol(
                "gateway did not report a valid ready frame".into(),
            ));
        }
        match frame
            .get_mut("payload")
            .and_then(|payload| payload.get_mut("gateway_version"))
            .map(serde_json::Value::take)
        {
            Some(serde_json::Value::String(version)) => Ok(version),
            _ => Err(Error::Protocol("gateway did not report its version".into())),
        }
    }

    async fn connect_websocket(&self, pin: [u8; 32], credential: &str) -> Result<BoxedTransport> {
        let config = crate::channel::websocket_config();
        let request = self.websocket_request()?;
        let (websocket, _) = self
            .relay_roots
            .connect_relay(request, config)
            .await
            .map_err(|error| self.websocket_upgrade_error(error))?;
        let mut transport = tokio::time::timeout(
            GATEWAY_HANDSHAKE_TIMEOUT,
            crate::channel::connect(websocket, pin),
        )
        .await
        .map_err(|elapsed| {
            tracing::debug!(%elapsed, "gateway channel handshake timed out");
            Error::Unauthorized
        })??;
        crate::channel::verify_gateway(&mut transport, credential).await?;
        Ok(Box::new(transport))
    }

    fn wire_credential<'a>(&self, credential: &'a str) -> &'a str {
        if self.is_plaintext() { credential } else { "" }
    }

    fn websocket_upgrade_error(&self, error: tokio_tungstenite::tungstenite::Error) -> Error {
        use tokio_tungstenite::tungstenite::Error as WsError;
        use tokio_tungstenite::tungstenite::error::ProtocolError;
        match error {
            WsError::Http(response) if response.status().as_u16() == 400 => Error::Invalid(
                "WebSocket upgrade rejected; check the gateway address and update the gateway"
                    .into(),
            ),
            WsError::Http(response) if response.status().as_u16() == 426 => Error::Invalid(
                "gateway requires a different WebSocket protocol; update the client and gateway"
                    .into(),
            ),
            WsError::Protocol(ProtocolError::SecWebSocketSubProtocolError(_)) => Error::Invalid(
                "gateway does not support the encrypted WebSocket protocol; update the gateway"
                    .into(),
            ),
            WsError::Http(response)
                if self.websocket_authorization.is_some()
                    && matches!(response.status().as_u16(), 401 | 403) =>
            {
                Error::Invalid(
                    "gateway access was denied; sign in to the gateway service again".into(),
                )
            }
            WsError::Io(error) if error.kind() != std::io::ErrorKind::InvalidData => {
                Error::Protocol(
                    "could not reach the gateway; check the gateway address and network connection, then retry"
                        .into(),
                )
            }
            error => websocket_error(error),
        }
    }

    fn websocket_request(&self) -> Result<Request<()>> {
        let mut request = self
            .to_string()
            .into_client_request()
            .map_err(websocket_error)?;
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(crate::channel::SUBPROTOCOL),
        );
        if let Some(authorization) = &self.websocket_authorization {
            request
                .headers_mut()
                .insert(AUTHORIZATION, authorization.clone()); // rules-allow: every connection attempt sends the stored credential
        }
        Ok(request)
    }
}

impl FromStr for Endpoint {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let (security, authority) = if let Some(authority) = value.strip_prefix("tcp://") {
            (Security::Plaintext, authority)
        } else if let Some(authority) = value.strip_prefix("tls://") {
            (Security::Tls, authority)
        } else if let Some(authority) = value.strip_prefix("wss://") {
            (Security::WebSocketTls, authority)
        } else {
            return Err(Error::Invalid(
                "gateway endpoint must use tcp://, tls://, or wss://".into(),
            ));
        };
        if authority.contains(['/', '?', '#', '@']) {
            return Err(Error::Invalid(
                "gateway endpoint must contain only a host and port".into(),
            ));
        }
        let authority = authority.parse::<Authority>().map_err(|error| {
            Error::Invalid(format!(
                "gateway endpoint has an invalid host or port: {error}"
            ))
        })?;
        let host = authority
            .host()
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or_else(|| authority.host());
        if host.is_empty() {
            return Err(Error::Invalid("gateway endpoint requires a host".into()));
        }
        let port = match authority.port_u16() {
            Some(port) => port,
            None if authority.as_str().len() != authority.host().len() => {
                return Err(Error::Invalid(
                    "gateway endpoint has an invalid port".into(),
                ));
            }
            None if security == Security::WebSocketTls => 443,
            None => return Err(Error::Invalid("gateway endpoint requires a port".into())),
        };
        if port == 0 {
            return Err(Error::Invalid(
                "gateway endpoint port must be greater than zero".into(),
            ));
        }
        if security == Security::Plaintext
            && !mobius::protocol::tls::external::is_loopback_host(host)
        {
            return Err(Error::Invalid(
                "tcp:// endpoints are restricted to loopback; use tls:// or wss:// remotely".into(),
            ));
        }
        Ok(Self {
            security,
            host: host.into(),
            port,
            websocket_authorization: None,
            relay_roots: if security == Security::WebSocketTls
                && port == 443
                && crate::cloudflare::quick_hostname(host)
            {
                TrustRoots::Public
            } else {
                TrustRoots::Operator
            },
        })
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = match self.security {
            Security::Plaintext => "tcp",
            Security::Tls => "tls",
            Security::WebSocketTls => "wss",
        };
        if self.security == Security::WebSocketTls && self.port == 443 {
            if self.host.contains(':') {
                return write!(formatter, "{scheme}://[{}]", self.host);
            }
            return write!(formatter, "{scheme}://{}", self.host);
        }
        write!(
            formatter,
            "{scheme}://{}",
            format_address(&self.host, self.port)
        )
    }
}

impl GatewayClient {
    /// Authenticates an existing client and leaves the gateway Ready frame for `events`.
    /// # Errors
    ///
    /// Returns an error if the transport fails or returns invalid data.
    pub async fn connect(
        endpoint: &Endpoint,
        token: &str,
        client: ClientCapabilities,
    ) -> Result<Self> {
        Self::connect_with(endpoint, token, client, &mut ConnectOptions::default()).await
    }

    /// [`Self::connect`] with a catalog hint and pipelined requests, which `options` holds
    /// again afterwards, whether or not the connection succeeded.
    /// # Errors
    ///
    /// Returns an error if the transport fails or returns invalid data.
    pub async fn connect_with(
        endpoint: &Endpoint,
        token: &str,
        capabilities: ClientCapabilities,
        options: &mut ConnectOptions,
    ) -> Result<Self> {
        // A WebSocket's first encrypted record, which may carry both, must stay small.
        let pipelined_bytes = options.pipelined.iter().try_fold(0, |total, message| {
            serde_json::to_vec(message).map(|encoded| total + encoded.len())
        })?;
        if pipelined_bytes > MAX_PRE_AUTH_FRAME_BYTES / 2 {
            return Err(Error::Invalid(
                "requests sent with authentication must stay under 2 KiB".into(),
            ));
        }
        let transport = endpoint.connect(token).await?;
        let (reader, writer) = tokio::io::split(transport);
        let client = Self::from_parts(reader, writer);
        let authentication = ClientFrame::new(ClientMessage::Authenticate {
            // The owned wire message is the one copy; callers keep their token.
            token: endpoint.wire_credential(token).to_owned(),
            client: capabilities,
            catalog: std::mem::take(&mut options.catalog),
        });
        let pipelined: Vec<_> = std::mem::take(&mut options.pipelined)
            .into_iter()
            .map(ClientFrame::new)
            .collect();
        let written = client
            .sender
            .write_frames(&authentication, &pipelined)
            .await;
        if let ClientMessage::Authenticate { catalog, .. } = authentication.message {
            options.catalog = catalog;
        }
        options.pipelined = pipelined.into_iter().map(|frame| frame.message).collect();
        written?;
        client.expect_authenticated().await
    }

    /// Consumes a pending pairing code and returns a connected independent client.
    /// # Errors
    ///
    /// Returns an error if authentication fails or its stored state is invalid.
    pub async fn pair(
        endpoint: &Endpoint,
        code: impl Into<String>,
        client_label: impl Into<String>,
        capabilities: ClientCapabilities,
    ) -> Result<(Self, PairedClient)> {
        let code = code.into();
        let transport = endpoint.connect(&code).await?;
        let (reader, writer) = tokio::io::split(transport);
        let mut client = Self::from_parts(reader, writer);
        client
            .sender
            .write(ClientMessage::Pair {
                code: endpoint.wire_credential(&code).into(),
                client_label: client_label.into(),
                client: capabilities,
            })
            .await?;
        let frame = client
            .events
            .handshake("gateway closed during pairing")
            .await?;
        let paired = match frame.message {
            ServerMessage::Paired { client_id, token } => PairedClient { client_id, token },
            ServerMessage::Error { code, message, .. } => {
                return Err(connection_error(&code, &message));
            }
            _ => {
                return Err(Error::Protocol(
                    "gateway did not return a paired response".into(),
                ));
            }
        };
        client = client.expect_authenticated().await?;
        Ok((client, paired))
    }

    /// Separates the clonable command writer from the single event reader.
    #[must_use]
    pub fn into_parts(self) -> (GatewaySender, GatewayEvents) {
        (self.sender, self.events)
    }

    fn from_parts(reader: ReadHalf<BoxedTransport>, writer: WriteHalf<BoxedTransport>) -> Self {
        Self {
            sender: GatewaySender {
                writer: Arc::new(Mutex::new(Some(writer))),
            },
            events: GatewayEvents {
                reader: FrameReader::new(reader),
                pending: VecDeque::new(),
                scoped_deferred: 0,
            },
        }
    }

    async fn expect_authenticated(mut self) -> Result<Self> {
        let frame = self
            .events
            .handshake("gateway closed during authentication")
            .await?;
        match frame.message {
            ServerMessage::Authenticated => Ok(self),
            ServerMessage::Error { code, message, .. } => Err(connection_error(&code, &message)),
            _ => Err(Error::Protocol(
                "gateway did not acknowledge authentication".into(),
            )),
        }
    }
}

fn connection_error(code: &str, message: &str) -> Error {
    if code == "unauthorized" {
        Error::Unauthorized
    } else {
        Error::Protocol(message.into())
    }
}

impl GatewaySender {
    /// Sends one authenticated operation.
    /// # Errors
    ///
    /// Returns an error if the transport fails or returns invalid data.
    pub async fn send(&self, message: ClientMessage) -> Result<()> {
        if matches!(
            message,
            ClientMessage::Pair { .. }
                | ClientMessage::RepairPairing { .. }
                | ClientMessage::Authenticate { .. }
        ) {
            return Err(Error::Protocol(
                "authentication messages are valid only during connection setup".into(),
            ));
        }
        self.write(message).await
    }

    async fn write(&self, message: ClientMessage) -> Result<()> {
        self.write_frames(&ClientFrame::new(message), &[]).await
    }

    /// Writes `first` and then `then` without another writer interleaving.
    async fn write_frames(&self, first: &ClientFrame, then: &[ClientFrame]) -> Result<()> {
        let mut slot = self.writer.lock().await;
        let mut writer = slot.take().ok_or_else(|| {
            Error::Protocol("gateway writer is closed after a failed or cancelled write".into())
        })?;
        write_frame(&mut writer, first).await?;
        for frame in then {
            write_frame(&mut writer, frame).await?;
        }
        *slot = Some(writer);
        drop(slot);
        Ok(())
    }
}

impl GatewayEvents {
    /// Receives the next server frame; the protocol version is checked once at the handshake.
    /// # Errors
    ///
    /// Returns an error if the transport fails or returns invalid data.
    pub async fn next(&mut self) -> Result<Option<ServerFrame>> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }
        read_frame::<ServerFrame>(&mut self.reader).await
    }

    /// Receives a connection-setup frame and checks its protocol version.
    async fn handshake(&mut self, closed: &str) -> Result<ServerFrame> {
        let frame = self
            .next()
            .await?
            .ok_or_else(|| Error::Protocol(closed.into()))?;
        validate_versions(crate::wire::WIRE, frame.wire)?;
        Ok(frame)
    }

    /// Starts a focused response wait without consuming unrelated gateway events.
    pub fn scoped(&mut self) -> GatewayEventScope<'_> {
        GatewayEventScope {
            events: self,
            deferred: Vec::new(),
        }
    }
}

impl GatewayEventScope<'_> {
    /// Receives the next frame from the shared ordered stream.
    /// # Errors
    ///
    /// Returns an error if the transport fails or returns invalid data.
    pub async fn next(&mut self) -> Result<Option<ServerFrame>> {
        self.events.next().await
    }

    /// Reborrows the underlying stream for a nested focused operation.
    pub fn reborrow(&mut self) -> &mut GatewayEvents {
        self.events
    }

    /// Defers one unrelated frame for the scope's caller to consume later.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub fn defer(&mut self, frame: ServerFrame) -> Result<()> {
        if self
            .events
            .pending
            .len()
            .saturating_add(self.events.scoped_deferred)
            >= MAX_PENDING_FRAMES
        {
            return Err(Error::Protocol(format!(
                "gateway event backlog exceeds {MAX_PENDING_FRAMES} frames"
            )));
        }
        self.deferred.push(frame);
        self.events.scoped_deferred += 1;
        Ok(())
    }
}

impl Drop for GatewayEventScope<'_> {
    fn drop(&mut self) {
        self.events.scoped_deferred -= self.deferred.len();
        for frame in self.deferred.drain(..).rev() {
            self.events.pending.push_front(frame);
        }
    }
}

/// Sends the request `build` makes under a fresh ID and returns what `answer` takes from the
/// first response correlated with it; a correlated rejection fails. `what` names the
/// response in errors.
pub(crate) async fn request<T>(
    sender: &GatewaySender,
    events: &mut GatewayEvents,
    what: &str,
    build: impl FnOnce(Arc<str>) -> ClientMessage,
    mut answer: impl FnMut(&str, ServerMessage) -> Option<T>,
) -> Result<T> {
    let mut buffer = [0; uuid::fmt::Hyphenated::LENGTH];
    let request_id = uuid::Uuid::new_v4().hyphenated().encode_lower(&mut buffer);
    sender.send(build(request_id.into())).await?;
    for _ in 0..MAX_PENDING_FRAMES {
        let frame = events.next().await?.ok_or_else(|| {
            Error::Protocol(format!("gateway disconnected before the {what} response"))
        })?;
        if let Some(error) = frame.message.response_error(Some(request_id)) {
            return Err(Error::Protocol(error.message.into()));
        }
        if let Some(value) = answer(request_id, frame.message) {
            return Ok(value);
        }
    }
    Err(Error::Protocol(format!(
        "gateway sent {MAX_PENDING_FRAMES} unrelated frames before the {what} response"
    )))
}

/// Whether a multiplexed request connection is shared with the foreground or dedicated to jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestUsage {
    /// Shared with foreground event streaming; a single request timeout does not close the link.
    Shared,
    /// Dedicated background transfer connection; a request timeout closes the link.
    Dedicated,
}

/// Request/reply multiplexer over one authenticated [`GatewayClient`].
///
/// Dropping the reader closes every waiting background request even when a job still holds
/// an `Arc<GatewayRequests>`.
#[derive(Debug)]
pub struct GatewayLink {
    /// Shared request/reply handle for concurrent background jobs.
    pub requests: Arc<GatewayRequests>,
    events: GatewayEvents,
}

impl GatewayLink {
    /// Wraps an authenticated client in a foreground reader and shared background requester.
    #[must_use]
    pub fn new(client: GatewayClient, usage: RequestUsage) -> Self {
        let (sender, events) = client.into_parts();
        Self {
            requests: Arc::new(GatewayRequests {
                sender,
                usage,
                waiting: StdMutex::new(Some(HashMap::new())),
            }),
            events,
        }
    }

    /// Reads the next foreground frame while routing `~`-prefixed background replies to waiters.
    ///
    /// # Errors
    ///
    /// Returns an error if reading or decoding the next frame fails.
    pub async fn next(&mut self) -> Result<Option<ServerFrame>> {
        while let Some(frame) = self.events.next().await? {
            if matches!(
                &frame.message,
                ServerMessage::Error { fatal: true, .. }
                    | ServerMessage::Rejected { fatal: true, .. }
            ) {
                self.requests.close();
                return Ok(Some(frame));
            }
            // The prefix also keeps a late reply to a cancelled job out of the foreground.
            let Some(id) = response_request_id(&frame.message).and_then(|s| s.strip_prefix('~'))
            else {
                return Ok(Some(frame));
            };
            let reply = uuid::Uuid::parse_str(id)
                .ok()
                .and_then(|id| self.requests.waiting.lock().ok()?.as_mut()?.remove(&id));
            if let Some(reply) = reply
                && reply.send(frame.message).is_err()
            {
                tracing::trace!("background request cancelled before delivery");
            }
        }
        Ok(None)
    }
}

impl Drop for GatewayLink {
    fn drop(&mut self) {
        self.requests.close();
    }
}

/// Shared sender and pending-reply registry for one [`GatewayLink`].
#[derive(Debug)]
pub struct GatewayRequests {
    sender: GatewaySender,
    waiting: StdMutex<Option<HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<ServerMessage>>>>,
    usage: RequestUsage,
}

impl GatewayRequests {
    /// Borrows the underlying authenticated command writer.
    #[must_use]
    pub const fn sender(&self) -> &GatewaySender {
        &self.sender
    }

    /// Returns whether the foreground reader is still routing replies.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.waiting.lock().is_ok_and(|waiting| waiting.is_some())
    }

    fn close(&self) {
        if let Ok(mut waiting) = self.waiting.lock() {
            *waiting = None;
        }
    }

    /// Sends one request correlated with a `~`-prefixed request ID and waits for its reply.
    ///
    /// # Errors
    ///
    /// Returns an error if the link closes, times out, or the gateway rejects the request.
    pub async fn request(
        &self,
        build: impl FnOnce(Arc<str>) -> ClientMessage,
    ) -> Result<ServerMessage> {
        let id = uuid::Uuid::new_v4();
        let (reply, response) = tokio::sync::oneshot::channel();
        self.waiting
            .lock()
            .map_err(|_poisoned| request_disconnected())?
            .as_mut()
            .ok_or_else(request_disconnected)?
            .insert(id, reply);
        let _waiting = PendingRequestGuard { requests: self, id };
        // 33 ASCII bytes, including the background marker. No second identifier on the wire.
        let mut bytes = [b'~'; 33];
        if let Some(tail) = bytes.get_mut(1..) {
            id.simple().encode_lower(tail);
        }
        let request_id =
            std::str::from_utf8(&bytes).map_err(|error| Error::Internal(error.to_string()))?;
        if let Err(error) = self.sender.send(build(request_id.into())).await {
            self.close();
            return Err(error);
        }
        let Ok(result) = tokio::time::timeout(std::time::Duration::from_secs(30), response).await
        else {
            if matches!(self.usage, RequestUsage::Dedicated) {
                self.close();
            }
            return Err(Error::Protocol("Gateway request timed out.".into()));
        };
        let message = result.map_err(|_closed| request_disconnected())?;
        if let Some(error) = message.response_error(Some(request_id)) {
            if matches!(&message, ServerMessage::Rejected { code, .. } if code == "storage_full") {
                return Err(mobius::Error::StorageFull.into());
            }
            return Err(Error::Protocol(error.message.into()));
        }
        Ok(message)
    }
}

struct PendingRequestGuard<'a> {
    requests: &'a GatewayRequests,
    id: uuid::Uuid,
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut waiting) = self.requests.waiting.lock()
            && let Some(waiting) = waiting.as_mut()
        {
            waiting.remove(&self.id);
        }
    }
}

/// Error reported when the gateway disconnects before answering a pending request.
#[must_use]
pub fn request_disconnected() -> Error {
    Error::Protocol("Gateway disconnected during the request.".into())
}

fn response_request_id(message: &ServerMessage) -> Option<&str> {
    match message {
        ServerMessage::SessionOpened { request_id, .. }
        | ServerMessage::SessionFileChunk { request_id, .. }
        | ServerMessage::SessionFileUploadReady { request_id, .. }
        | ServerMessage::SessionFileUploadChunkAccepted { request_id, .. }
        | ServerMessage::SessionFileUploadCompleted { request_id, .. }
        | ServerMessage::GitDiff { request_id, .. }
        | ServerMessage::GitDiffTotals { request_id, .. }
        | ServerMessage::WorkspaceFiles { request_id, .. }
        | ServerMessage::SessionFiles { request_id, .. }
        | ServerMessage::WorkspaceFileChunk { request_id, .. }
        | ServerMessage::SessionHistory { request_id, .. }
        | ServerMessage::Accepted { request_id }
        | ServerMessage::Rejected { request_id, .. } => Some(request_id),
        _ => None,
    }
}

/// Resolves the bearer token expected by the reusable CLI client.
/// # Errors
///
/// Returns an error if validation or an operation required by this function fails.
pub fn token_from_env() -> Result<String> {
    env::var("MOBIUS_GATEWAY_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| Error::Invalid("set MOBIUS_GATEWAY_TOKEN before connecting".into()))
}

fn format_address(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn silent_direct_tls_peer_times_out_before_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint: Endpoint = format!("tls://{addr}").parse().unwrap();
        let (client, peer) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (_silent_peer, _) = peer.unwrap();
        let Err(error) = endpoint.secure_tcp(client.unwrap(), "unused").await else {
            panic!("silent TLS peer must fail");
        };
        assert!(
            matches!(error, Error::Protocol(ref message) if message.contains("timed out")),
            "silent TLS peer must time out with a protocol error, got: {error}"
        );
    }

    #[tokio::test]
    async fn websocket_upgrade_errors_explain_legacy_gateways_and_redact_responses() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let endpoint = "wss://gateway.example"
            .parse::<Endpoint>()
            .expect("endpoint")
            .with_websocket_bearer("remote-secret")
            .expect("bearer");
        for (status, hint) in [
            ("400 Bad Request", "update the gateway"),
            ("426 Upgrade Required", "update the client and gateway"),
            ("302 Found", "HTTP 302"),
        ] {
            let (client, mut server) = tokio::io::duplex(2048);
            let response = tokio::spawn(async move {
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(server.read_u8().await.expect("request header"));
                }
                let header_text = String::from_utf8(headers).expect("headers");
                assert!(
                    header_text.contains("Bearer remote-secret"),
                    "upgrade request must include websocket authorization: {header_text}"
                );
                server.write_all(format!("HTTP/1.1 {status}\r\nLocation: https://example.invalid\r\nContent-Length: 13\r\n\r\nremote-secret").as_bytes())
                .await.expect("upgrade response");
            });
            let error = tokio_tungstenite::client_async(
                endpoint.websocket_request().expect("request"),
                client,
            )
            .await
            .expect_err("upgrade should fail");
            let error = endpoint.websocket_upgrade_error(error).to_string();
            assert!(
                error.contains(hint),
                "expected upgrade error to contain {hint:?}, got: {error}"
            );
            assert!(
                !error.contains("remote-secret"),
                "upgrade error must redact response secret: {error}"
            );
            response.await.expect("server");
        }
    }

    #[test]
    fn endpoint_rejects_remote_plaintext() {
        let error = "tcp://example.com:8741"
            .parse::<Endpoint>()
            .expect_err("remote plaintext must fail");

        assert!(error.to_string().contains("use tls://"));
        assert!("tcp://127.0.0.1:0".parse::<Endpoint>().is_err());
    }

    #[tokio::test]
    async fn scoped_wait_restores_deferred_frames_on_early_return() {
        let (transport, _peer) = tokio::io::duplex(64);
        let (reader, _writer) = tokio::io::split(Box::new(transport) as BoxedTransport);
        let mut events = GatewayEvents {
            reader: FrameReader::new(reader),
            pending: VecDeque::from([
                ServerFrame::new(ServerMessage::Accepted {
                    request_id: "unrelated".into(),
                }),
                ServerFrame::new(ServerMessage::Accepted {
                    request_id: "expected".into(),
                }),
            ]),
            scoped_deferred: 0,
        };

        {
            let mut scope = events.scoped();
            let unrelated = scope.next().await.expect("next").expect("unrelated");
            scope.defer(unrelated).expect("defer");
            let expected = scope.next().await.expect("next").expect("expected");
            assert!(matches!(
                expected.message,
                ServerMessage::Accepted { request_id } if request_id.as_ref() == "expected"
            ));
        }

        let restored = events.next().await.expect("next").expect("restored");
        assert!(matches!(
            restored.message,
            ServerMessage::Accepted { request_id } if request_id.as_ref() == "unrelated"
        ));
    }
}
