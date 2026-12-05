use super::{
    AuthStore, CONNECTION_POLL_INTERVAL, ClientCapabilities, ClientMessage, CloudflareConfig,
    ConfigStore, Duration, Endpoint, Error, GatewayClient, GatewayConfig, Instant, PROCESS_FILE,
    PairingGrant, PairingStatus, PathBuf, Result, Serialize, ServerMessage, ShutdownSignals,
    StartupGuard, SystemTime, UNIX_EPOCH, Write, direct_loopback_endpoint, loopback_endpoint,
    print_line, reuse_current_gateway, running_process_pid, running_process_record,
    runtime_endpoint, start_background_gateway, stop_gateway,
};

pub(super) async fn connect(
    state_dir: PathBuf,
    endpoint: Option<Endpoint>,
    load_local_client: fn(&Endpoint) -> Result<Option<String>>,
) -> Result<()> {
    let (store, config) = ConfigStore::open(state_dir)?;
    let configured_endpoint = connection_endpoint(&config, endpoint)?;
    let startup = StartupGuard::create(store.state_dir())?;
    reuse_current_gateway(
        &store,
        &config,
        configured_endpoint.as_ref(),
        load_local_client,
    )
    .await?;
    if let Some((local_endpoint, pairing_endpoint)) =
        running_connection_endpoints(&store, &config, configured_endpoint.as_ref()).await?
    {
        let client_endpoint = local_endpoint.as_ref().unwrap_or(&pairing_endpoint);
        let token = load_local_client(client_endpoint)?.ok_or_else(|| {
            Error::Invalid(
                "this machine has no local gateway credential; restart the gateway once and retry"
                    .into(),
            )
        })?;
        drop(startup);
        let grant = request_running_pairing_code(client_endpoint, &token).await?;
        print_connection(&pairing_endpoint, local_endpoint.as_ref(), &grant.code)?;
        return Ok(print_line(format_args!("gateway remains running"))?);
    }
    ensure_gateway_stopped(&store, &config)?;
    let mut signals = ShutdownSignals::install()?;

    let auth = AuthStore::open(store.auth_path(), config.auth)?;
    let grant = auth.create_pairing_code()?;
    let deadline = pairing_deadline(grant.expires_at)?;
    let binary = std::env::current_exe()?;
    let process = match start_background_gateway(
        &store,
        &config,
        &binary,
        Some(&mut signals),
        load_local_client,
    )
    .await
    {
        Ok(Some(process)) => process,
        Ok(None) => {
            AuthStore::open(store.auth_path(), config.auth)?.revoke_pairing_code(&grant.code)?;
            return Ok(print_line(format_args!("connection cancelled"))?);
        }
        Err(error) => {
            if let Err(revoke) =
                AuthStore::open(store.auth_path(), config.auth)?.revoke_pairing_code(&grant.code)
            {
                return Err(Error::Internal(format!(
                    "{error}; failed to revoke one-time code: {revoke}"
                )));
            }
            return Err(error);
        }
    };
    let pid = process.pid;
    let runtime = tokio::select! {
        result = runtime_endpoint(&store, &config, &process) => result,
        () = signals.recv() => {
            cleanup_connect(&store, config.auth, pid, &grant.code)?;
            return Ok(print_line(format_args!("connection cancelled"))?);
        }
    };
    let endpoint = match runtime.and_then(|runtime| {
        runtime
            .or(configured_endpoint)
            .ok_or_else(|| Error::Internal("gateway did not publish its runtime endpoint".into()))
    }) {
        Ok(endpoint) => endpoint,
        Err(error) => return stop_connect_gateway(&store, config.auth, pid, &grant.code, error),
    };
    drop(startup);

    if let Some(hostname) = config
        .cloudflare
        .as_ref()
        .and_then(CloudflareConfig::hostname)
    {
        print_line(format_args!("Cloudflare connector is running."))?;
        print_line(format_args!(
            "If needed, publish {hostname} to http://{} now; möbius will keep waiting for pairing.",
            config.listen,
        ))?;
    }
    let local_endpoint = config
        .cloudflare
        .as_ref()
        .map(|_| loopback_endpoint(&config))
        .transpose()?;
    if let Err(error) = print_connection(&endpoint, local_endpoint.as_ref(), &grant.code) {
        return stop_connect_gateway(&store, config.auth, pid, &grant.code, error.into());
    }
    print_line(format_args!("waiting for a client…"))?;

    let process_path = store.state_dir().join(PROCESS_FILE);
    loop {
        let running = match running_process_pid(&process_path) {
            Ok(running) => running,
            Err(error) => {
                return stop_connect_gateway(&store, config.auth, pid, &grant.code, error);
            }
        };
        match running {
            Some(running) if running == pid => {}
            Some(running) => {
                return Err(Error::Internal(format!(
                    "gateway process changed from {pid} to {running} while waiting for a client"
                )));
            }
            None => {
                return stop_connect_gateway(
                    &store,
                    config.auth,
                    pid,
                    &grant.code,
                    Error::Internal("gateway stopped before a client paired".into()),
                );
            }
        }

        let pairing = match AuthStore::open(store.auth_path(), config.auth)
            .and_then(|auth| auth.pairing_status(&grant.code))
        {
            Ok(pairing) => pairing,
            Err(error) => {
                return stop_connect_gateway(&store, config.auth, pid, &grant.code, error);
            }
        };
        match pairing {
            PairingStatus::Consumed => {
                return Ok(print_line(format_args!(
                    "paired; gateway running in background (pid {pid})"
                ))?);
            }
            PairingStatus::Replaced => {
                return Ok(print_line(format_args!(
                    "another pairing code was issued; gateway remains running"
                ))?);
            }
            PairingStatus::Pending => {}
        }

        if Instant::now() >= deadline {
            return stop_connect_gateway(
                &store,
                config.auth,
                pid,
                &grant.code,
                Error::Invalid("one-time code expired before a client paired".into()),
            );
        }

        tokio::select! {
            () = signals.recv() => {
                cleanup_connect(&store, config.auth, pid, &grant.code)?;
                return Ok(print_line(format_args!("connection cancelled"))?);
            }
            () = tokio::time::sleep(CONNECTION_POLL_INTERVAL) => {}
        }
    }
}

/// Returns the separate local client endpoint of a tunneled gateway, if any, and the
/// endpoint clients pair with.
pub(super) async fn running_connection_endpoints<'a>(
    store: &ConfigStore,
    config: &GatewayConfig,
    configured_endpoint: Option<&'a Endpoint>,
) -> Result<Option<(Option<Endpoint>, std::borrow::Cow<'a, Endpoint>)>> {
    let Some(process) = running_process_record(&store.state_dir().join(PROCESS_FILE))? else {
        return Ok(None);
    };
    let pairing_endpoint = runtime_endpoint(store, config, &process)
        .await?
        .map(std::borrow::Cow::Owned)
        .or_else(|| configured_endpoint.map(std::borrow::Cow::Borrowed))
        .ok_or_else(|| Error::Internal("gateway did not publish its runtime endpoint".into()))?;
    let local_endpoint = config
        .cloudflare
        .as_ref()
        .map(|_| loopback_endpoint(config))
        .transpose()?;
    Ok(Some((local_endpoint, pairing_endpoint)))
}

pub(super) async fn request_running_pairing_code(
    client_endpoint: &Endpoint,
    token: &str,
) -> Result<PairingGrant> {
    let client =
        GatewayClient::connect(client_endpoint, token, ClientCapabilities::default()).await?;
    let (sender, mut events) = client.into_parts();
    crate::client::request(
        &sender,
        &mut events,
        "pairing code",
        |request_id| ClientMessage::CreatePairingCode { request_id },
        |request_id, message| match message {
            ServerMessage::PairingCode {
                request_id: actual,
                code,
                expires_at,
            } if *actual == *request_id => Some(PairingGrant { code, expires_at }),
            _ => None,
        },
    )
    .await
}

pub(super) async fn pairing_code(
    state_dir: PathBuf,
    load_local_client: fn(&Endpoint) -> Result<Option<String>>,
) -> Result<()> {
    let (_, config) = ConfigStore::open(state_dir)?;
    let endpoint = direct_loopback_endpoint(&config)?;
    let token = load_local_client(&endpoint)?
        .ok_or_else(|| Error::Internal("gateway local control credential is unavailable".into()))?;
    let grant = request_running_pairing_code(&endpoint, &token).await?;
    Ok(print_line(format_args!("{}", pairing_code_json(&grant)?))?)
}

/// Far above any telemetry digest; bounds what is read from stdin.
const MAX_EMIT_BYTES: u64 = 64 * 1024;

pub(super) async fn emit(
    state_dir: PathBuf,
    bot: String,
    name: String,
    delivery_key: Option<String>,
    receiver: Option<String>,
    load_local_client: fn(&Endpoint) -> Result<Option<String>>,
) -> Result<()> {
    let bytes = mobius::read_within(std::io::stdin().lock(), MAX_EMIT_BYTES)?
        .ok_or_else(|| Error::Invalid(format!("event data exceeds {MAX_EMIT_BYTES} bytes")))?;
    let data = serde_json::from_slice(&bytes)?;
    let (_, config) = ConfigStore::open(state_dir)?;
    let endpoint = direct_loopback_endpoint(&config)?;
    let token = load_local_client(&endpoint)?
        .ok_or_else(|| Error::Internal("gateway local control credential is unavailable".into()))?;
    let client = GatewayClient::connect(&endpoint, &token, ClientCapabilities::default()).await?;
    let (sender, mut events) = client.into_parts();
    crate::client::request(
        &sender,
        &mut events,
        "emit",
        |request_id| ClientMessage::EmitHook {
            receiver,
            request_id,
            bot_id: bot.into(),
            name,
            data,
            delivery_key,
        },
        |request_id, message| {
            matches!(message, ServerMessage::Accepted { request_id: actual } if *actual == *request_id)
                .then_some(())
        },
    )
    .await
}

#[derive(Serialize)]
struct PairingCodeOutput<'a> {
    code: &'a str,
    expires_at: i64,
}

pub(super) fn pairing_code_json(grant: &PairingGrant) -> Result<String> {
    Ok(serde_json::to_string(&PairingCodeOutput {
        code: &grant.code,
        expires_at: grant.expires_at,
    })?)
}

pub(super) fn connection_endpoint(
    config: &GatewayConfig,
    endpoint: Option<Endpoint>,
) -> Result<Option<Endpoint>> {
    if let Some(cloudflare) = &config.cloudflare {
        if endpoint.is_some() {
            return Err(Error::Invalid(
                "Cloudflare gateways determine their endpoint at startup; do not use --endpoint"
                    .into(),
            ));
        }
        return cloudflare.endpoint().as_deref().map(str::parse).transpose();
    }
    match (config.tls.is_some(), endpoint) {
        (true, None) => Err(Error::Invalid(
            "TLS gateways require --endpoint tls://HOST:PORT using the certificate hostname".into(),
        )),
        (true, Some(endpoint)) if endpoint.is_plaintext() || endpoint.is_websocket() => Err(
            Error::Invalid("a TLS gateway connection endpoint must use tls://".into()),
        ),
        (false, Some(endpoint)) if !endpoint.is_plaintext() => Err(Error::Invalid(
            "a plaintext gateway connection endpoint must use tcp://".into(),
        )),
        (_, Some(endpoint)) => Ok(Some(endpoint)),
        (false, None) => format!("tcp://{}", config.listen).parse().map(Some),
    }
}

pub(super) fn ensure_gateway_stopped(store: &ConfigStore, config: &GatewayConfig) -> Result<()> {
    if running_process_pid(&store.state_dir().join(PROCESS_FILE))?.is_some() {
        return Err(Error::Invalid(
            "gateway is already running; create a code from a connected client or run `mobius-gateway exit` first"
                .into(),
        ));
    }
    let _listener = std::net::TcpListener::bind(config.listen).map_err(|error| {
        Error::Invalid(format!(
            "gateway listener {} is unavailable; stop it before connecting: {error}",
            config.listen
        ))
    })?;
    Ok(())
}

pub(super) fn pairing_deadline(expires_at: i64) -> Result<Instant> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            Error::Internal(format!("system clock is before the Unix epoch: {error}"))
        })?
        .as_secs();
    let expires_at = u64::try_from(expires_at).map_err(|error| {
        Error::Internal(format!("pairing expiry {expires_at} is invalid: {error}"))
    })?;
    let remaining = expires_at
        .checked_sub(now)
        .ok_or_else(|| Error::Invalid("one-time code expired before startup".into()))?;
    Instant::now()
        .checked_add(Duration::from_secs(remaining))
        .ok_or_else(|| Error::Internal("pairing deadline overflow".into()))
}

pub(super) fn stop_connect_gateway<T>(
    store: &ConfigStore,
    policy: crate::auth::AuthConfig,
    pid: u32,
    code: &str,
    error: Error,
) -> Result<T> {
    match cleanup_connect(store, policy, pid, code) {
        Ok(()) => Err(error),
        Err(stop) => Err(Error::Internal(format!(
            "{error}; failed to clean up connection: {stop}"
        ))),
    }
}

pub(super) fn cleanup_connect(
    store: &ConfigStore,
    policy: crate::auth::AuthConfig,
    pid: u32,
    code: &str,
) -> Result<()> {
    stop_gateway(store.state_dir(), Some(pid))?;
    AuthStore::open(store.auth_path(), policy)?.revoke_pairing_code(code)
}

pub(super) fn print_connection(
    endpoint: &Endpoint,
    local_endpoint: Option<&Endpoint>,
    code: &str,
) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    write_connection(stdout.lock(), endpoint, local_endpoint, code)
}

pub(super) fn write_connection(
    mut output: impl Write,
    endpoint: &Endpoint,
    local_endpoint: Option<&Endpoint>,
    code: &str,
) -> std::io::Result<()> {
    if let Some(local_endpoint) = local_endpoint {
        writeln!(output, "public endpoint: {endpoint}")?;
        writeln!(output, "local endpoint: {local_endpoint}")?;
    } else {
        writeln!(output, "endpoint: {endpoint}")?;
    }
    writeln!(output, "one-time code: {code}")?;
    writeln!(
        output,
        "setup code: {}",
        pairing_setup_payload(endpoint, code)
    )?;
    writeln!(output, "copy the setup code into möbius")?;
    writeln!(output, "another terminal: mobius pair {endpoint} {code}")?;
    if let Some(local_endpoint) = local_endpoint {
        writeln!(
            output,
            "local terminal: mobius pair {local_endpoint} {code}"
        )?;
    }
    output.flush()
}

pub(super) fn pairing_setup_payload(endpoint: &Endpoint, code: &str) -> String {
    format!("mobius-pair:wire-3|{endpoint}|{code}")
}
