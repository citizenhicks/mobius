use super::{
    AccessLease, Arc, AsyncRead, AsyncWrite, AuthStore, AuthenticatedClient, BTreeMap, BTreeSet,
    BotStore, Callback, CatalogHint, CertificateDer, ClientCapabilities, ClientFrame,
    ClientIdentity, ClientStatus, ClientView, ConnectionSessionState, Error, ErrorResponse,
    FrameReader, GatewayHost, GatewayNotification, HOST, Instant, JoinSet, Mutex, ORIGIN, Path,
    PendingSessionFileWrite, PrivateKeyDer, ProfileSnapshot, Rejection, Request, Response, Result,
    SEC_WEBSOCKET_PROTOCOL, SelectedChat, ServerFrame, ServerMessage, SharedFrame, StatusCode,
    TcpStream, TlsConfig, Utc, Uuid, accept_hdr_async_with_config, broadcast, handle_message,
    read_frame, read_frame_with_limit, selected_broadcast, validate_wire, websocket_error,
    write_frame, write_rejection, write_server_error,
};
use crate::host::GatewayUpdate;
use crate::wire::ProfileParts;
use mobius::SessionId;

use std::fs::File;
use std::io::Cursor;

use std::sync::OnceLock;

use rustls::pki_types::pem::{self, PemObject as _};
use serde::Deserialize;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(super) use crate::wire::MAX_PRE_AUTH_FRAME_BYTES;

pub(super) struct ConnectionAdmission {
    pre_auth: Arc<Semaphore>,
    authenticated: Arc<Semaphore>,
}

pub(super) struct PreAuthConnectionAdmission {
    _permit: OwnedSemaphorePermit,
    authenticated: Arc<Semaphore>,
}

/// Listener state every connection on one gateway shares.
pub(super) struct ConnectionShared {
    pub(super) auth: Arc<AuthStore>,
    pub(super) host: Arc<GatewayHost>,
    pub(super) bots: Arc<BotStore>,
    pub(super) client_connections: Arc<ClientConnections>,
    pub(super) client_revocations: broadcast::Sender<String>,
    pub(super) tls: Option<DirectTls>,
    /// True when the gateway serves an operator-configured HTTPS reverse-proxy ingress.
    pub(super) ingress_https: bool,
    /// The public hostname WebSocket upgrades must name; empty until the tunnel has one.
    pub(super) websocket_host: Option<Arc<OnceLock<String>>>,
}

pub(super) struct ConnectionContext {
    pub(super) local: bool,
    pub(super) desktop_transport: bool,
    pub(super) shared: Arc<ConnectionShared>,
    pub(super) admission: PreAuthConnectionAdmission,
    pub(super) access_lease: Option<AccessLease>,
}

pub(super) type PendingProfile = super::PendingRequest<ProfileSnapshot>;

impl ConnectionAdmission {
    pub(super) fn new(pre_auth: usize, authenticated: usize) -> Self {
        Self {
            pre_auth: Arc::new(Semaphore::new(pre_auth)),
            authenticated: Arc::new(Semaphore::new(authenticated)),
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the admission owns its semaphores and never closes them"
    )]
    pub(super) async fn admit(&self) -> PreAuthConnectionAdmission {
        PreAuthConnectionAdmission {
            _permit: Arc::clone(&self.pre_auth)
                .acquire_owned()
                .await
                .expect("connection admission semaphore stays open"),
            authenticated: Arc::clone(&self.authenticated),
        }
    }
}

impl PreAuthConnectionAdmission {
    pub(super) fn promote(self) -> Option<OwnedSemaphorePermit> {
        self.authenticated.try_acquire_owned().ok()
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct PreAuthClientFrame {
    wire: u16,
    #[serde(flatten)]
    message: PreAuthClientMessage,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum PreAuthClientMessage {
    Pair {
        code: String,
        client_label: String,
        client: ClientCapabilities,
    },
    RepairPairing {
        code: String,
        replacement: crate::wire::ReplacementCredential,
        client_label: String,
        client: ClientCapabilities,
    },
    Authenticate {
        token: String,
        client: ClientCapabilities,
        #[serde(default)]
        catalog: CatalogHint,
    },
    #[serde(other)]
    Unsupported,
}

pub(super) struct WebSocketUpgradePolicy<'a> {
    pub(super) expected_host: Option<&'a OnceLock<String>>,
    pub(super) trace: &'a mut ConnectionTrace,
}

pub(super) struct ConnectionTrace {
    pub(super) id: Uuid,
    pub(super) stage: &'static str,
    probe: bool,
}

impl ConnectionTrace {
    pub(super) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            stage: "accept",
            probe: false,
        }
    }
}

pub(super) struct PlaintextHandshake<'a> {
    pub(super) trace: &'a mut ConnectionTrace,
    /// Whether the upgrade must name the configured WebSocket host.
    pub(super) verify_websocket_host: bool,
    pub(super) auth_deadline: Instant,
}

impl Callback for WebSocketUpgradePolicy<'_> {
    fn on_request(
        self,
        request: &Request,
        mut response: Response,
    ) -> std::result::Result<Response, ErrorResponse> {
        if request
            .uri()
            .path_and_query()
            .map(tokio_tungstenite::tungstenite::http::uri::PathAndQuery::as_str)
            != Some("/")
        {
            return Err(websocket_rejection(StatusCode::NOT_FOUND));
        }
        if request.headers().contains_key(ORIGIN) {
            return Err(websocket_rejection(StatusCode::FORBIDDEN));
        }
        if let Some(expected) = self.expected_host
            && !expected
                .get()
                .is_some_and(|expected| request_host_matches(request, expected))
        {
            return Err(websocket_rejection(StatusCode::FORBIDDEN));
        }
        let mut protocols = request.headers().get_all(SEC_WEBSOCKET_PROTOCOL).iter();
        if protocols.next().and_then(|value| value.to_str().ok())
            != Some(crate::channel::SUBPROTOCOL)
            || protocols.next().is_some()
        {
            return Err(websocket_rejection(StatusCode::BAD_REQUEST));
        }
        // Markers only select diagnostics or a close-only probe after every upgrade check.
        self.trace.probe = request
            .headers()
            .get("x-mobius-probe")
            .is_some_and(|h| h == "readiness");
        if let Some(id) = request
            .headers()
            .get("x-mobius-connection-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::try_parse(value).ok())
        {
            self.trace.id = id;
        }
        response.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                crate::channel::SUBPROTOCOL,
            ),
        );
        Ok(response)
    }
}

pub(super) fn request_host_matches(request: &Request, expected: &str) -> bool {
    let mut values = request.headers().get_all(HOST).iter();
    let Some(actual) = values.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    values.next().is_none()
        && (actual.eq_ignore_ascii_case(expected)
            || actual
                .strip_suffix(":443")
                .is_some_and(|host| host.eq_ignore_ascii_case(expected)))
}

pub(super) fn websocket_rejection(status: StatusCode) -> ErrorResponse {
    let mut response = ErrorResponse::new(None);
    *response.status_mut() = status;
    response
}

/// Open presence connections per paired client; other connections are not counted.
#[derive(Default)]
pub(super) struct ClientConnections {
    presence: Mutex<BTreeMap<String, usize>>,
    presence_persist: Mutex<()>,
}

pub(super) struct ClientConnectionGuard {
    connections: Arc<ClientConnections>,
    client_id: String,
    presence: bool,
    activity: Option<Arc<GatewayHost>>,
    bots: Arc<BotStore>,
}

impl ClientConnectionGuard {
    fn client_id(&self) -> &str {
        &self.client_id
    }
}

fn record_client_presence(bots: &BotStore, client_id: &str, connected: bool) -> Result<()> {
    use crate::wire::{HookData, HookEvent, HookSource};
    let transition = uuid::Uuid::new_v4();
    let occurred_at = Utc::now().timestamp();
    for bot in bots.bots()? {
        let data = if connected {
            HookData::ClientConnected {
                client_id: client_id.into(),
            }
        } else {
            HookData::ClientDisconnected {
                client_id: client_id.into(),
            }
        };
        bots.storage.record_hook(&HookEvent {
            id: format!("client-{transition}-{}", bot.id).into(),
            source: HookSource::Client {
                client_id: client_id.into(),
            },
            cause_id: None,
            ancestry: Vec::new(),
            bot_id: bot.id,
            occurred_at,
            data,
        })?;
    }
    Ok(())
}

impl ClientConnections {
    pub(super) fn presence_count(&self) -> Result<usize> {
        let presence = self.presence.try_lock().map_err(|error| {
            Error::Internal(format!("client-connection count is unavailable: {error}"))
        })?;
        Ok(presence.values().sum())
    }

    pub(super) fn register(
        self: &Arc<Self>,
        client_id: String,
        presence: bool,
        bots: Arc<BotStore>,
    ) -> Result<ClientConnectionGuard> {
        if presence {
            let _persist = self
                .presence_persist
                .lock()
                .map_err(crate::poisoned("client-connection persistence"))?;
            let first = {
                let mut entries = self
                    .presence
                    .lock()
                    .map_err(crate::poisoned("client-connection"))?;
                let first = !entries.contains_key(&client_id);
                let connections = entries.entry(client_id.clone()).or_default(); // rules-allow: the registry and the guard each keep the client ID
                *connections = connections
                    .checked_add(1)
                    .ok_or_else(|| Error::Internal("client connection count overflow".into()))?;
                first
            };
            if first && let Err(error) = record_client_presence(&bots, &client_id, true) {
                tracing::warn!(
                    error = %connection_diagnostic(&error), "client lifecycle persistence failed"
                );
            }
        }
        Ok(ClientConnectionGuard {
            connections: Arc::clone(self),
            client_id,
            presence,
            activity: None,
            bots,
        })
    }

    pub(super) fn snapshot(&self, paired: Vec<ClientIdentity>) -> Result<Vec<ClientStatus>> {
        let presence = self
            .presence
            .lock()
            .map_err(crate::poisoned("client-connection"))?;
        Ok(paired
            .into_iter()
            .map(|identity| ClientStatus {
                connections: presence.get(&identity.id).copied().unwrap_or_default(),
                client_id: identity.id,
                label: identity.label,
            })
            .collect())
    }
}

impl Drop for ClientConnectionGuard {
    fn drop(&mut self) {
        let close = || {
            if self.presence {
                let Ok(_persist) = self.connections.presence_persist.lock() else {
                    return;
                };
                let last = {
                    let Ok(mut entries) = self.connections.presence.lock() else {
                        return;
                    };
                    let Some(connections) = entries.get_mut(&self.client_id) else {
                        return;
                    };
                    if *connections > 1 {
                        *connections -= 1;
                        false
                    } else {
                        entries.remove(&self.client_id);
                        true
                    }
                };
                if last
                    && let Err(error) = record_client_presence(&self.bots, &self.client_id, false)
                {
                    tracing::warn!(
                        error = %connection_diagnostic(&error),
                        "client lifecycle persistence failed"
                    );
                }
            }
            if let Some(host) = &self.activity {
                host.mark_runtime_activity();
                host.telemetry.notify.notify_one();
            }
        };
        // Drop must commit the final presence fact before the guard disappears.
        // A multithreaded runtime can hand its worker to another thread during SQLite I/O.
        if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            tokio::task::block_in_place(close);
        } else {
            close();
        }
    }
}

pub(super) fn connection_diagnostic(error: &Error) -> impl std::fmt::Display + '_ {
    std::fmt::from_fn(move |formatter| match error {
        Error::Io(error) => write!(formatter, "I/O {:?}", error.kind()),
        Error::Json(error) => write!(
            formatter,
            "JSON {:?} at {}:{}",
            error.classify(),
            error.line(),
            error.column()
        ),
        Error::Invalid(_) => formatter.write_str("invalid request"),
        Error::Internal(_) => formatter.write_str("internal"),
        Error::Protocol(_) | Error::WebSocketUpgrade { .. } => formatter.write_str("protocol"),
        Error::Unauthorized => formatter.write_str("authentication"),
        Error::Mobius(_) | Error::HarnessUnavailable(_) => formatter.write_str("agent"),
        Error::Sqlite(_) => formatter.write_str("storage"),
        Error::PublicationApplied { .. } => formatter.write_str("storage publication uncertainty"),
    })
}

fn authentication_deadline(
    elapsed: &tokio::time::error::Elapsed,
    close_signal: Option<&crate::channel::CloseSignal>,
) -> Error {
    if let Some(signal) = close_signal {
        signal.set_auth_timeout();
    }
    tracing::debug!(%elapsed, "connection missed its authentication deadline");
    Error::Unauthorized
}

pub(super) async fn serve_tls_connection<S: AsyncRead + AsyncWrite + Unpin>(
    stream: tokio_rustls::server::TlsStream<S>,
    trace: &mut ConnectionTrace,
    connection: ConnectionContext,
    deadline: Instant,
) -> Result<()> {
    use tokio::io::AsyncBufReadExt as _;
    let mut stream = tokio::io::BufReader::with_capacity(1, stream);
    let first = tokio::time::timeout_at(deadline, stream.fill_buf())
        .await
        .map_err(|e| authentication_deadline(&e, None))??;
    if matches!(first.first(), Some(b'P' | b'G')) {
        return super::watch_http::serve(stream, &connection, deadline, None).await;
    }
    let exporter = crate::channel::tls::exporter(stream.get_ref().get_ref().1)
        .map_err(|error| Error::Protocol(format!("gateway TLS exporter unavailable: {error}")))?;
    serve_bound_connection(stream, connection, deadline, exporter, trace, None).await
}

pub(super) async fn serve_ingress_connection(
    stream: TcpStream,
    connection: ConnectionContext,
    handshake: PlaintextHandshake<'_>,
) -> Result<()> {
    use tokio::io::AsyncReadExt as _;
    // Both a valid HTTP request and a WebSocket upgrade have a longer request line.
    // Read once, including when fragmented, then replay the prefix to the chosen parser.
    let (mut reader, writer) = stream.into_split();
    let mut prefix = [0; 11];
    tokio::time::timeout_at(handshake.auth_deadline, reader.read_exact(&mut prefix))
        .await
        .map_err(|elapsed| authentication_deadline(&elapsed, None))??;
    let stream = tokio::io::join(Cursor::new(prefix).chain(reader), writer);
    if prefix.starts_with(b"POST ") || &prefix == b"GET /hooks/" {
        let hostname = if handshake.verify_websocket_host {
            connection
                .shared
                .websocket_host
                .as_ref()
                .and_then(|host| host.get())
                .map(String::as_str)
        } else {
            None
        };
        return super::watch_http::serve(stream, &connection, handshake.auth_deadline, hostname)
            .await;
    }
    serve_websocket(stream, connection, handshake).await
}

pub(super) async fn serve_plaintext_connection(
    stream: TcpStream,
    connection: ConnectionContext,
    handshake: PlaintextHandshake<'_>,
) -> Result<()> {
    let auth_deadline = handshake.auth_deadline;
    let mut first = [0_u8; 1];
    let read = tokio::time::timeout_at(auth_deadline, stream.peek(&mut first))
        .await
        .map_err(|elapsed| authentication_deadline(&elapsed, None))??;
    if read == 1
        && matches!(first[0], b'P' | b'G')
        && connection.local
        && connection
            .shared
            .websocket_host
            .as_ref()
            .is_some_and(|host| host.get().is_some())
    {
        return serve_ingress_connection(stream, connection, handshake).await;
    }
    if read == 1 && first[0] == b'G' {
        serve_websocket(stream, connection, handshake).await
    } else {
        serve_connection_inner(
            stream,
            connection,
            auth_deadline,
            None,
            handshake.trace,
            None,
        )
        .await
    }
}

pub(super) async fn serve_websocket<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    mut connection: ConnectionContext,
    handshake: PlaintextHandshake<'_>,
) -> Result<()> {
    connection.local = false;
    connection.desktop_transport = true;
    let PlaintextHandshake {
        trace,
        verify_websocket_host,
        auth_deadline,
    } = handshake;
    let config = crate::channel::websocket_config();
    trace.stage = "websocket_upgrade";
    let websocket = tokio::time::timeout_at(
        auth_deadline,
        accept_hdr_async_with_config(
            stream,
            WebSocketUpgradePolicy {
                expected_host: connection
                    .shared
                    .websocket_host
                    .as_deref()
                    .filter(|_| verify_websocket_host),
                trace,
            },
            Some(config),
        ),
    )
    .await
    .map_err(|elapsed| authentication_deadline(&elapsed, None))?
    .map_err(websocket_error)?;
    if trace.probe {
        trace.stage = "readiness";
        tokio::time::timeout_at(auth_deadline, crate::channel::finish_probe(websocket))
            .await
            .map_err(|e| authentication_deadline(&e, None))??;
        tracing::debug!(connection_id = %trace.id, "gateway_readiness_checked");
        return Ok(());
    }
    trace.stage = "tls_accept";
    let close_signal = crate::channel::CloseSignal::new();
    let tls = tokio::time::timeout_at(
        auth_deadline,
        connection.shared.auth.channel_acceptor().accept(
            crate::channel::byte_stream_with_close_signal(
                websocket,
                Some(trace.id),
                Some(close_signal.share()),
            ),
        ),
    )
    .await
    .map_err(|e| authentication_deadline(&e, Some(&close_signal)))??;
    let exporter = crate::channel::tls::exporter(tls.get_ref().1)
        .map_err(|error| Error::Protocol(format!("gateway TLS exporter unavailable: {error}")))?;
    serve_bound_connection(
        tls,
        connection,
        auth_deadline,
        exporter,
        trace,
        Some(&close_signal),
    )
    .await
}

struct ChannelCredential {
    digest: [u8; 32],
    exporter: [u8; 32],
}

async fn serve_bound_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    connection: ConnectionContext,
    deadline: Instant,
    exporter: [u8; 32],
    trace: &mut ConnectionTrace,
    close_signal: Option<&crate::channel::CloseSignal>,
) -> Result<()> {
    use crate::channel::tls;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    trace.stage = "pre_auth";
    let digest = tokio::time::timeout_at(deadline, async {
        let mut request = [0; 33];
        stream.read_exact(&mut request).await?;
        if request[0] != tls::PROOF_MARKER {
            return Err(Error::Unauthorized);
        }
        let verified = connection
            .shared
            .auth
            .verify_channel_credential(&exporter, &request[1..]);
        let response = match &verified {
            Ok(digest) => tls::proof(digest, b"server", &exporter),
            Err(Error::Unauthorized) => [0; 32],
            Err(_) => return verified,
        };
        stream.write_all(&response).await?;
        stream.flush().await?;
        verified
    })
    .await
    .map_err(|e| authentication_deadline(&e, close_signal))??;
    serve_connection_inner(
        stream,
        connection,
        deadline,
        Some(ChannelCredential { digest, exporter }),
        trace,
        close_signal,
    )
    .await
}

async fn register_client_connection(
    connections: &Arc<ClientConnections>,
    id: String,
    presence: bool,
    host: &Arc<GatewayHost>,
    bots: &Arc<BotStore>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<Option<ClientConnectionGuard>> {
    let admission = if presence {
        match host.begin_access().await {
            Ok(admission) => Some(admission),
            Err(rejection) => {
                write_server_error(writer, rejection.code, rejection.message, false).await?;
                return Ok(None);
            }
        }
    } else {
        None
    };
    let connections = Arc::clone(connections);
    let bots = Arc::clone(bots);
    let mut connection =
        tokio::task::spawn_blocking(move || connections.register(id, presence, bots))
            .await
            .map_err(|error| {
                Error::Internal(format!("client registration task failed: {error}"))
            })??;
    if admission.is_some() {
        host.mark_runtime_activity();
        host.telemetry.notify.notify_one();
        connection.activity = Some(Arc::clone(host));
    }
    drop(admission);
    Ok(Some(connection))
}

#[cfg(test)]
pub(super) async fn serve_connection<S>(
    stream: S,
    connection: ConnectionContext,
    auth_deadline: Instant,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    serve_connection_inner(
        stream,
        connection,
        auth_deadline,
        None,
        &mut ConnectionTrace::new(),
        None,
    )
    .await
}

async fn serve_connection_inner<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    connection: ConnectionContext,
    auth_deadline: Instant,
    credential: Option<ChannelCredential>,
    trace: &mut ConnectionTrace,
    close_signal: Option<&crate::channel::CloseSignal>,
) -> Result<()> {
    trace.stage = "pre_auth";
    let ConnectionContext {
        local,
        desktop_transport,
        shared,
        admission,
        access_lease,
    } = connection;
    let ConnectionShared {
        auth,
        host,
        bots,
        client_connections,
        client_revocations,
        ..
    } = &*shared;
    if access_lease.is_some_and(AccessLease::expired) {
        return Ok(());
    }
    let revocations = client_revocations.subscribe();
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = FrameReader::new(reader);
    let Some((client_id, client, _authenticated_admission, view)) = authenticate_connection(
        &mut reader,
        &mut writer,
        auth,
        admission,
        auth_deadline,
        credential.as_ref(),
        close_signal,
    )
    .await?
    else {
        return Ok(());
    };
    if access_lease.is_some_and(AccessLease::expired) {
        return Ok(());
    }

    trace.stage = "authenticated";
    let Some(client_connection) = register_client_connection(
        client_connections,
        client_id,
        client.presence,
        host,
        bots,
        &mut writer,
    )
    .await?
    else {
        return Ok(());
    };
    write_frame(&mut writer, &ServerFrame::new(ServerMessage::Authenticated)).await?;
    serve_authenticated_connection(
        reader,
        writer,
        host,
        AuthenticatedClient {
            local,
            desktop_transport,
            watch_https: shared.tls.is_some()
                || shared.ingress_https
                || shared
                    .websocket_host
                    .as_ref()
                    .is_some_and(|host| host.get().is_some()),
            public_base_url: shared
                .websocket_host
                .as_ref()
                .and_then(|host| host.get())
                .map(|host| Arc::<str>::from(format!("https://{host}"))),
            connection_id: Uuid::new_v4(),
            access_lease,
            client,
            id: client_connection.client_id(),
            connections: client_connections,
            revocations: client_revocations,
            bots,
            auth,
        },
        view,
        revocations,
    )
    .await
}

async fn initial_desktop_control(
    host: &GatewayHost,
    client: &AuthenticatedClient<'_>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    if client.desktop_transport && host.remote_desktop.available() {
        super::desktop::write_control_state(host, client.connection_id, None, writer).await?;
    }
    Ok(())
}

async fn write_watch_sample(
    writer: &mut (impl AsyncWrite + Unpin),
    event: std::result::Result<Arc<crate::wire::WatchSample>, broadcast::error::RecvError>,
    setup_id: Option<&str>,
    bots: &Arc<BotStore>,
) -> Result<()> {
    let Some(setup_id) = setup_id else {
        return Ok(());
    };
    let sample = match event {
        Ok(sample) if sample.setup_id == setup_id => Some(Arc::unwrap_or_clone(sample)),
        Err(broadcast::error::RecvError::Lagged(_)) => {
            let bots = Arc::clone(bots);
            let id = setup_id.to_owned();
            tokio::task::spawn_blocking(move || bots.storage.sample(&id))
                .await
                .map_err(|e| Error::Internal(e.to_string()))??
        }
        _ => None,
    };
    if let Some(sample) = sample {
        write_frame(
            writer,
            &ServerFrame::new(ServerMessage::WatchSampleReceived { sample }),
        )
        .await?;
    }
    Ok(())
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "the remote desktop session serves the whole connection loop; the lint misreads its use inside tokio::select!"
)]
#[expect(
    clippy::cognitive_complexity,
    reason = "each independent client event source has one select arm and its own handler"
)]
async fn serve_authenticated_connection(
    mut reader: FrameReader<impl AsyncRead + Unpin>,
    mut writer: impl AsyncWrite + Unpin,
    host: &Arc<GatewayHost>,
    client: AuthenticatedClient<'_>,
    mut view: ClientView,
    mut revocations: broadcast::Receiver<String>,
) -> Result<()> {
    let client_id = client.id;
    let bots = client.bots;
    let mut gateway_broadcasts = host.subscribe();
    let mut samples = bots.storage.samples.subscribe();
    let mut desktop_changes = host.remote_desktop.subscribe();
    view.watch_https = client.watch_https;
    view.public_base_url = client.public_base_url.as_ref().map(Arc::clone);
    view.watch_presets = super::watch_http::presets(client.watch_https)?;
    view.desktop_transport = client.desktop_transport;
    view.local = client.local;
    view.client = client.client;
    let ready = host
        .ready()
        .await
        .map_err(|rejection| Error::Protocol(rejection.message.to_string()))?;
    view.write_catalog(&mut writer, None, Arc::new(ready))
        .await?;
    initial_desktop_control(host, &client, &mut writer).await?;
    let mut selected: Option<SelectedChat> = None;
    let mut voice = None;
    let mut dictation = None;
    let mut desktop = None;
    let mut desktop_host_requests =
        (client.local && client.client.desktop_host).then(|| host.desktop.host_requests());
    let mut browser = None;
    let mut remote_desktop = None;
    let mut pending_desktop_control = None;
    let session_files = host.session_file_store().await;
    let mut uploads: BTreeMap<(SessionId, String), PendingSessionFileWrite> = BTreeMap::new();
    let mut pending_requests = JoinSet::new();
    let mut pending_profile = None;
    let mut queued_profile_request = None;
    let mut readable = None;
    let mut disabled_notifications = BTreeSet::new();

    loop {
        // Check revocation before fairly polling ordinary input and output.
        if connection_revoked(&mut revocations, client_id) {
            return Ok(());
        }
        let incoming = tokio::select! {
            revoked = revocations.recv() => {
                if client_revoked(revoked, client_id) {
                    return Ok(());
                }
                None
            }
            event = samples.recv(), if view.watch_setup.is_some() => {
                write_watch_sample(&mut writer, event, view.watch_setup.as_deref(), bots).await?;
                None
            }
            incoming = read_frame::<ClientFrame>(&mut reader) => Some(incoming),
            outgoing = crate::computer_runtime::next_app_update(&mut desktop, &mut desktop_host_requests, &mut browser) => {
                crate::computer_runtime::write_app_update(outgoing, &mut desktop, &mut browser, &mut writer).await?;
                None
            }
            outgoing = super::desktop::next_update(&mut remote_desktop, &mut desktop_changes, &mut pending_desktop_control) => {
                super::desktop::write_update(outgoing, host, &client, &mut pending_requests, &mut writer).await?;
                None
            }
            outgoing = super::dictation::next(&mut dictation) => {
                write_frame(&mut writer,&ServerFrame::new(outgoing)).await?;
                None
            }
            outgoing = super::voice::next_update(&mut voice) => {
                super::voice::write_update(&mut voice, outgoing, &mut writer).await?;
                None
            }
            profile = PendingProfile::next(&mut pending_profile) => {
                complete_profile_request(
                    profile,
                    host,
                    &mut pending_profile,
                    &mut queued_profile_request,
                    &mut writer,
                )
                .await?;
                None
            }
            Some(message) = pending_requests.join_next() => {
                write_request_result(message, &mut writer).await?;
                None
            }
            outgoing = gateway_broadcasts.recv() => {
                handle_gateway_broadcast(outgoing, host, &disabled_notifications, &mut view, &mut writer).await?;
                None
            }
            outgoing = selected_broadcast(&mut selected) => {
                handle_selected_broadcast(outgoing, &mut selected, &mut writer).await?;
                None
            }
        };
        let Some(incoming) = incoming else {
            continue;
        };
        let Some(frame) = incoming? else {
            return Ok(());
        };
        if !dispatch_authenticated_frame(
            frame,
            &client,
            host,
            ConnectionSessionState {
                gateway: host,
                disabled_notifications: &mut disabled_notifications,
                view: &mut view,
                selected: &mut selected,
                requests: &mut pending_requests,
                session_files: &session_files,
                bots,
                uploads: &mut uploads,
                dictation: &mut dictation,
                voice: &mut voice,
                desktop: &mut desktop,
                browser: &mut browser,
                remote_desktop: &mut remote_desktop,
                pending_desktop_control: &mut pending_desktop_control,
                pending_profile: &mut pending_profile,
                queued_profile: &mut queued_profile_request,
                readable: &mut readable,
            },
            &mut writer,
        )
        .await?
        {
            return Ok(());
        }
    }
}

async fn dispatch_authenticated_frame(
    frame: ClientFrame,
    client: &AuthenticatedClient<'_>,
    host: &Arc<GatewayHost>,
    connection: ConnectionSessionState<'_>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<bool> {
    if client.access_lease.is_some_and(AccessLease::expired) {
        return Ok(false);
    }
    // One match handles every message, so its future is large; keep it off the stack.
    Box::pin(handle_message(
        frame.message,
        client.auth,
        host,
        client.bots,
        client,
        connection,
        writer,
    ))
    .await?;
    Ok(true)
}

fn connection_revoked(revocations: &mut broadcast::Receiver<String>, client_id: &str) -> bool {
    loop {
        match revocations.try_recv() {
            Ok(revoked) if revoked != client_id => {}
            Err(broadcast::error::TryRecvError::Empty) => return false,
            _ => return true,
        }
    }
}

fn client_revoked(
    result: std::result::Result<String, broadcast::error::RecvError>,
    client_id: &str,
) -> bool {
    !matches!(result, Ok(revoked) if revoked != client_id)
}

async fn authenticate_connection(
    reader: &mut FrameReader<impl AsyncRead + Unpin>,
    writer: &mut (impl AsyncWrite + Unpin),
    auth: &AuthStore,
    admission: PreAuthConnectionAdmission,
    auth_deadline: Instant,
    credential: Option<&ChannelCredential>,
    close_signal: Option<&crate::channel::CloseSignal>,
) -> Result<Option<(String, ClientCapabilities, OwnedSemaphorePermit, ClientView)>> {
    let mut first = tokio::time::timeout_at(
        auth_deadline,
        read_frame_with_limit::<PreAuthClientFrame>(reader, MAX_PRE_AUTH_FRAME_BYTES),
    )
    .await
    .map_err(|elapsed| authentication_deadline(&elapsed, close_signal))??
    .ok_or(Error::Unauthorized)?;
    if let Err(error) = validate_wire(first.wire) {
        // The previous client validates the envelope before it can display the refusal.
        let mut refusal = ServerFrame::new(ServerMessage::Error {
            code: "wire_mismatch".into(),
            message: match error {
                Error::Protocol(reason) => reason.into(),
                other => other.to_string().into(),
            },
            fatal: true,
        });
        if first.wire == 2 {
            refusal.wire = first.wire;
        }
        write_frame(writer, &refusal).await?;
        return Ok(None);
    }
    let Some(authenticated_admission) = admission.promote() else {
        write_server_error(
            writer,
            "server_busy",
            "the gateway has reached its authenticated connection limit",
            true,
        )
        .await?;
        return Ok(None);
    };
    let view = ClientView::new(match &mut first.message {
        PreAuthClientMessage::Authenticate { catalog, .. } => std::mem::take(catalog),
        _ => CatalogHint::default(),
    });
    let Some((client_id, client)) =
        authenticate_client(first.message, auth, writer, credential).await?
    else {
        return Ok(None);
    };

    Ok(Some((client_id, client, authenticated_admission, view)))
}

async fn authenticate_client(
    message: PreAuthClientMessage,
    auth: &AuthStore,
    writer: &mut (impl AsyncWrite + Unpin),
    credential: Option<&ChannelCredential>,
) -> Result<Option<(String, ClientCapabilities)>> {
    let credential_digest = |field: &str| match credential {
        Some(bound) if field.is_empty() => Ok(bound.digest),
        Some(_) => Err(Error::Unauthorized),
        None => crate::auth::credential_digest(field),
    };
    let (issued, client) = match message {
        PreAuthClientMessage::Pair {
            code,
            client_label,
            client,
        } => (
            credential_digest(&code).and_then(|digest| {
                auth.pair_digest(&digest, &client_label, Utc::now().timestamp())
            }),
            client,
        ),
        PreAuthClientMessage::RepairPairing {
            code,
            replacement,
            client_label,
            client,
        } => (
            credential_digest(&code).and_then(|digest| {
                auth.repair_digest(&digest, &client_label, |stored| {
                    match (credential, &replacement) {
                        (Some(bound), crate::wire::ReplacementCredential::ChannelProof(proof)) => {
                            crate::channel::tls::verify_proof(
                                stored,
                                b"replace",
                                &bound.exporter,
                                proof,
                            )
                        }
                        (None, crate::wire::ReplacementCredential::LocalDigest(digest)) => {
                            crate::auth::equal_digest(stored, digest)
                        }
                        _ => false,
                    }
                })
            }),
            client,
        ),
        PreAuthClientMessage::Authenticate { token, client, .. } => {
            return if let Ok(identity) =
                credential_digest(&token).and_then(|digest| auth.authenticate_digest(&digest))
            {
                Ok(Some((identity.id, client)))
            } else {
                write_server_error(writer, "unauthorized", "authentication failed", true).await?;
                Ok(None)
            };
        }
        PreAuthClientMessage::Unsupported => {
            write_server_error(
                writer,
                "authentication_required",
                "the first frame must authenticate or pair",
                true,
            )
            .await?;
            return Ok(None);
        }
    };
    match issued {
        Ok(issued) => {
            let client_id = issued.client_id.clone(); // rules-allow: the paired frame and the connection both need the new ID
            write_frame(
                writer,
                &ServerFrame::new(ServerMessage::Paired {
                    client_id: issued.client_id,
                    token: issued.token,
                }),
            )
            .await?;
            Ok(Some((client_id, client)))
        }
        Err(error @ Error::PublicationApplied { .. }) => {
            write_server_error(writer, "publication_uncertain", error.to_string(), true).await?;
            Ok(None)
        }
        Err(_) => {
            write_server_error(writer, "unauthorized", "pairing failed", true).await?;
            Ok(None)
        }
    }
}

/// Starts a profile snapshot, or queues one behind the snapshot in flight.
pub(super) async fn request_profile(
    request_id: Arc<str>,
    parts: ProfileParts,
    host: &Arc<GatewayHost>,
    pending: &mut Option<PendingProfile>,
    queued_request: &mut Option<(Arc<str>, ProfileParts)>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    if pending.is_some() {
        queue_profile_request(writer, queued_request, request_id, parts).await
    } else {
        *pending = Some(profile_request(host, request_id, parts));
        Ok(())
    }
}

async fn complete_profile_request(
    profile: (Arc<str>, std::result::Result<ProfileSnapshot, Rejection>),
    host: &Arc<GatewayHost>,
    pending: &mut Option<PendingProfile>,
    queued_request: &mut Option<(Arc<str>, ProfileParts)>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    let (request_id, result) = profile;
    *pending = queued_request
        .take()
        .map(|(request_id, parts)| profile_request(host, request_id, parts));
    match result {
        Ok(profile) => {
            write_frame(
                writer,
                &ServerFrame::new(ServerMessage::Profile {
                    request_id,
                    profile,
                }),
            )
            .await
        }
        Err(rejection) => write_rejection(writer, request_id, rejection).await,
    }
}

async fn queue_profile_request(
    writer: &mut (impl AsyncWrite + Unpin),
    queued_request: &mut Option<(Arc<str>, ProfileParts)>,
    request_id: Arc<str>,
    parts: ProfileParts,
) -> Result<()> {
    if let Some((displaced, _)) = queued_request.replace((request_id, parts)) {
        write_rejection(
            writer,
            displaced,
            Rejection::new(
                "profile_superseded",
                "profile request superseded by a newer request",
            ),
        )
        .await?;
    }
    Ok(())
}

fn profile_request(
    host: &Arc<GatewayHost>,
    request_id: Arc<str>,
    parts: ProfileParts,
) -> PendingProfile {
    let gateway = Arc::clone(host);
    PendingProfile {
        request_id,
        future: Box::pin(async move {
            gateway.reconcile_pending_bot_deletion().await?;
            gateway.profile(parts).await
        }),
    }
}

async fn handle_gateway_broadcast(
    outgoing: std::result::Result<GatewayUpdate, broadcast::error::RecvError>,
    host: &GatewayHost,
    disabled: &BTreeSet<GatewayNotification>,
    view: &mut ClientView,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    match outgoing {
        Ok(GatewayUpdate::Frame(frame)) => frame.write(writer).await,
        Ok(GatewayUpdate::Ready(payload)) => view.write_catalog(writer, None, payload).await,
        Ok(GatewayUpdate::Sessions(_)) if disabled.contains(&GatewayNotification::Sessions) => {
            Ok(())
        }
        Ok(GatewayUpdate::Sessions(catalog)) => view.write_session_changes(writer, catalog).await,
        Ok(GatewayUpdate::BotsChanged) if disabled.contains(&GatewayNotification::Bots) => Ok(()),
        Ok(GatewayUpdate::BotsChanged) => {
            // Read when written: a queued change can predate a mutation response here.
            let (revision, frame) = host
                .bots_broadcast()
                .await
                .map_err(|rejection| Error::Protocol(rejection.message.to_string()))?;
            view.write_bots_broadcast(writer, revision, &frame).await
        }
        Err(broadcast::error::RecvError::Lagged(_)) => {
            let ready = host
                .ready()
                .await
                .map_err(|rejection| Error::Protocol(rejection.message.to_string()))?;
            view.write_catalog(writer, None, Arc::new(ready)).await?;
            Ok(())
        }
        Err(broadcast::error::RecvError::Closed) => {
            Err(Error::Protocol("gateway event stream ended".into()))
        }
    }
}

async fn handle_selected_broadcast(
    outgoing: std::result::Result<SharedFrame, broadcast::error::RecvError>,
    selected: &mut Option<SelectedChat>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    match outgoing {
        Ok(frame) => frame.write(writer).await,
        Err(broadcast::error::RecvError::Lagged(_)) => {
            write_server_error(
                writer,
                "client_lagged",
                "the client fell behind the event stream; reconnect with the last sequence",
                true,
            )
            .await?;
            Err(Error::Protocol(
                "client fell behind the event stream".into(),
            ))
        }
        Err(broadcast::error::RecvError::Closed) => {
            *selected = None;
            Ok(())
        }
    }
}

async fn write_request_result(
    result: std::result::Result<ServerMessage, tokio::task::JoinError>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    match result {
        Ok(message) => write_frame(writer, &ServerFrame::new(message)).await,
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(Error::Protocol(format!(
            "connection request task failed: {error}"
        ))),
    }
}

const MAX_TLS_PEM_BYTES: u64 = 1024 * 1024;

pub(super) enum DirectTlsConnection {
    Gateway(tokio_rustls::server::TlsStream<TcpStream>),
    Webhook(tokio_rustls::server::TlsStream<TcpStream>),
}

pub(super) struct DirectTls {
    gateway: Arc<rustls::ServerConfig>,
    webhook: Arc<rustls::ServerConfig>,
}

impl DirectTls {
    pub(super) async fn accept(&self, stream: TcpStream) -> std::io::Result<DirectTlsConnection> {
        let hello =
            tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
                .await?;
        let client = hello.client_hello();
        let offers_pure = client
            .named_groups()
            .unwrap_or_default()
            .contains(&rustls::NamedGroup::MLKEM768);
        let http_only = !offers_pure
            && client
                .alpn()
                .is_some_and(|mut alpn| alpn.any(|p| p == b"http/1.1"));
        if http_only {
            Ok(DirectTlsConnection::Webhook(
                hello.into_stream(Arc::clone(&self.webhook)).await?,
            ))
        } else {
            Ok(DirectTlsConnection::Gateway(
                hello.into_stream(Arc::clone(&self.gateway)).await?,
            ))
        }
    }
}

/// Reject incomplete, mixed-profile, or mismatched configured identities before accepting clients.
pub(super) fn tls_acceptor(config: &TlsConfig) -> Result<DirectTls> {
    use rustls::pki_types::UnixTime;
    use rustls::sign::CertifiedKey;
    let provider = Arc::clone(&mobius::protocol::tls::external::PROVIDER);
    let certificates = load_certificates(&config.certificate)?;
    let private_key = load_private_key(&config.private_key)?;
    let (leaf, issuers) = certificates
        .split_first()
        .ok_or_else(|| Error::Invalid("missing direct TLS certificate".into()))?;
    let (root, intermediates) = issuers.split_last().ok_or_else(|| {
        Error::Invalid(
            "direct TLS requires a complete certificate chain including its root CA".into(),
        )
    })?;
    let invalid = |e| Error::Invalid(format!("invalid direct TLS certificate chain: {e}"));
    let root_cert = webpki::EndEntityCert::try_from(root).map_err(invalid)?;
    if root_cert.subject() != root_cert.issuer() {
        return Err(Error::Invalid(
            "direct TLS certificate chain must end with its root CA".into(),
        ));
    }
    let anchors = [webpki::anchor_from_trusted_cert(root).map_err(invalid)?];
    let leaf = webpki::EndEntityCert::try_from(leaf).map_err(invalid)?;
    let verified = leaf
        .verify_for_usage(
            provider.signature_verification_algorithms.all,
            &anchors,
            intermediates,
            UnixTime::now(),
            webpki::KeyUsage::server_auth(),
            None,
            None,
        )
        .map_err(invalid)?;
    if verified.intermediate_certificates().count() != intermediates.len() {
        return Err(Error::Invalid(
            "unused certificate in direct TLS chain".into(),
        ));
    }
    let identity = CertifiedKey::from_der(certificates, private_key, &provider)
        .map_err(|e| Error::Invalid(format!("invalid TLS certificate or key: {e}")))?;
    if identity
        .key
        .choose_scheme(
            &provider
                .signature_verification_algorithms
                .supported_schemes(),
        )
        .is_none()
    {
        return Err(Error::Invalid(
            "direct TLS signing key does not match its allowed profile".into(),
        ));
    }
    let resolver: Arc<dyn rustls::server::ResolvesServerCert> =
        Arc::new(rustls::sign::SingleCertAndKey::from(identity));
    let server = |provider| -> Result<_> {
        let mut config = mobius::protocol::tls::server_builder_with_provider(provider)
            .map_err(|e| Error::Invalid(format!("invalid TLS policy: {e}")))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(&resolver));
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    };
    Ok(DirectTls {
        gateway: server(Arc::clone(&mobius::protocol::tls::PROVIDER))?,
        webhook: server(provider)?,
    })
}

pub(super) fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let contents = mobius::read_within(File::open(path)?, MAX_TLS_PEM_BYTES)?
        .ok_or_else(|| Error::Invalid("TLS certificate file exceeds 1 MiB".into()))?;
    let certificates: std::result::Result<Vec<_>, _> =
        CertificateDer::pem_slice_iter(&contents).collect();
    let certificates = certificates.map_err(pem_error)?;
    if certificates.is_empty() {
        return Err(Error::Invalid("TLS certificate file is empty".into()));
    }
    Ok(certificates)
}

pub(super) fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let contents = mobius::read_within(File::open(path)?, MAX_TLS_PEM_BYTES)?
        .ok_or_else(|| Error::Invalid("TLS private-key file exceeds 1 MiB".into()))?;
    PrivateKeyDer::pem_slice_iter(&contents)
        .next()
        .transpose()
        .map_err(pem_error)?
        .ok_or_else(|| Error::Invalid("TLS private-key file is empty".into()))
}

fn pem_error(error: pem::Error) -> std::io::Error {
    match error {
        pem::Error::Io(error) => error,
        error => std::io::Error::new(std::io::ErrorKind::InvalidData, error),
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::wire::{FrameReader, RunStats};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn repair_evidence_must_match_the_transport() {
        use crate::wire::ReplacementCredential::{ChannelProof, LocalDigest};
        let dir = tempfile::tempdir().unwrap();
        let (store, grant) =
            AuthStore::initialize(dir.path().join("auth.json"), Default::default()).unwrap();
        let old = store.pair(&grant.code, "device").unwrap();
        let previous = crate::auth::digest(&old.token);
        let code = store.create_pairing_code().unwrap();
        let bound = ChannelCredential {
            digest: crate::auth::digest(&code.code),
            exporter: [42; 32],
        };
        let tag = crate::channel::tls::proof(&previous, b"replace", &bound.exporter);
        for (credential, replacement, accepted) in [
            (Some(&bound), LocalDigest(previous), false),
            (None, ChannelProof(tag), false),
            (Some(&bound), ChannelProof(tag), true),
        ] {
            let request = PreAuthClientMessage::RepairPairing {
                code: if credential.is_some() {
                    String::new()
                } else {
                    code.code.clone()
                },
                replacement,
                client_label: "device".into(),
                client: ClientCapabilities::default(),
            };
            let result = authenticate_client(request, &store, &mut tokio::io::sink(), credential)
                .await
                .unwrap();
            assert_eq!(result.is_some(), accepted);
        }
    }

    fn profile() -> ProfileSnapshot {
        ProfileSnapshot {
            user_name: None,
            daily_usage: Vec::new(),
            provider_usage: Arc::default(),
            run_stats: RunStats::default(),
        }
    }

    #[tokio::test]
    async fn profile_queue_rejects_displaced_id_and_preserves_active_and_latest() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let mut reader = FrameReader::new(reader);
        let (release, wait) = oneshot::channel();
        let mut pending = Some(PendingProfile {
            request_id: "profile-1".into(),
            future: Box::pin(async move {
                wait.await.expect("active profile release");
                Ok::<_, Rejection>(profile())
            }),
        });
        let mut queued = None;
        let quotas = ProfileParts {
            provider_usage: true,
            run_stats: false,
        };

        queue_profile_request(
            &mut writer,
            &mut queued,
            "profile-2".into(),
            ProfileParts::default(),
        )
        .await
        .expect("first queued profile");
        queue_profile_request(&mut writer, &mut queued, "profile-3".into(), quotas)
            .await
            .expect("latest queued profile");

        let frame = read_frame::<ServerFrame>(&mut reader)
            .await
            .expect("superseded response")
            .expect("superseded frame");
        assert!(matches!(
            frame.message,
            ServerMessage::Rejected {
                request_id,
                code,
                fatal: false,
                ..
            } if request_id.as_ref() == "profile-2" && code == "profile_superseded"
        ));
        assert_eq!(queued.as_ref(), Some(&("profile-3".into(), quotas)));

        tokio::select! {
            biased;
            _ = PendingProfile::next(&mut pending) => panic!("profile completed before release"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(&*pending.as_ref().unwrap().request_id, "profile-1");

        release.send(()).expect("release active profile");
        let (request_id, result) = PendingProfile::next(&mut pending).await;
        assert_eq!(&*request_id, "profile-1");
        assert!(result.is_ok());
    }
}
