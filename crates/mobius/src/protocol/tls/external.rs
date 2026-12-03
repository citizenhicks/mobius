//! Authenticated TLS for connections to external services.
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, Error};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    self,
    handshake::client::{Request, Response},
    protocol::WebSocketConfig,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// External services may negotiate hybrid exchange with the same authenticated identity.
pub static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(CryptoProvider {
        kx_groups: vec![
            super::policy::PURE_GROUP,
            aws_lc_rs::kx_group::X25519MLKEM768,
        ],
        ..CryptoProvider::clone(&super::PROVIDER) // rules-allow: retain the shared suite and signature policy
    })
});

fn config(mut roots: rustls::RootCertStore) -> Result<Arc<ClientConfig>, Error> {
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()); // rules-allow: the root store owns its trust anchors
    Ok(Arc::new(
        ClientConfig::builder_with_provider(Arc::clone(&PROVIDER))
            .with_protocol_versions(super::policy::VERSIONS)?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

fn default_config() -> Result<Arc<ClientConfig>, Error> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(Arc::clone(config));
    }
    let ca_file = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from);
    let trusted = config(super::managed_roots(ca_file.as_deref())?)?;
    Ok(Arc::clone(CONFIG.get_or_init(|| trusted)))
}

/// Builds an HTTP client that authenticates against the negotiated external TLS profile.
/// An explicit CA file overrides the process's managed trust bundle.
/// # Errors
/// Returns an error for invalid certificates or TLS configuration.
pub fn http_client_builder(ca_file: Option<&Path>) -> Result<reqwest::ClientBuilder, Error> {
    let config = match ca_file {
        Some(path) => config(super::managed_roots(Some(path))?)?,
        None => default_config()?,
    };
    Ok(http_builder(&config))
}

fn http_builder(config: &ClientConfig) -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(ClientConfig::clone(config)) // rules-allow: reqwest takes an owned config and shares its verifier and roots
}

/// Connects a native client to a TLS-authenticated external host.
/// # Errors
/// Returns an error for connection, TLS profile, hostname, or trust validation failures.
pub async fn connect_tls(
    host: &str,
    port: u16,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let config = default_config().map_err(io::Error::other)?;
    let name = ServerName::try_from(host)
        .map_err(io::Error::other)?
        .to_owned();
    let stream = TcpStream::connect((host, port)).await?;
    tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Allows HTTPS to remote services and HTTP only to explicit loopback addresses.
#[must_use]
pub fn permits_http_url(url: &reqwest::Url) -> bool {
    url.host_str()
        .is_some_and(|host| url.scheme() == "https" || (url.scheme() == "http" && loopback(host)))
}

/// Opens an external WSS connection. Unencrypted WebSockets are restricted to loopback.
/// # Errors
/// Returns connection, TLS, or WebSocket upgrade errors.
pub async fn connect_websocket(
    request: Request,
    config: WebSocketConfig,
    nodelay: bool,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    let uri = request.uri();
    if uri.scheme_str() == Some("ws") && !uri.host().is_some_and(loopback) {
        return Err(tungstenite::Error::Io(io::Error::other(
            "plaintext WebSockets require loopback",
        )));
    }
    let tls = default_config().map_err(io::Error::other)?;
    websocket_tls(request, config, nodelay, tls).await
}

/// Opens a connection to an explicitly authorized platform WebSocket route.
/// The caller must match the platform origin before selecting this connector.
/// # Errors
/// Rejects non-WSS, nonstandard ports, and failed certificate or upgrade checks.
pub async fn connect_platform_relay(
    request: Request,
    config: WebSocketConfig,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    let uri = request.uri();
    if uri.scheme_str() != Some("wss") || uri.port_u16().unwrap_or(443) != 443 {
        return Err(tungstenite::Error::Io(io::Error::other(
            "platform relay requires WSS on port 443",
        )));
    }
    websocket_tls(
        request,
        config,
        true,
        platform_config().map_err(io::Error::other)?,
    )
    .await
}

/// Builds an HTTPS-only client for routes the application has matched to a fixed platform origin.
/// Public CA signatures are allowed on these routes. Redirects are disabled.
/// # Errors
/// Returns an error if the platform TLS profile cannot be configured.
pub fn platform_http_client_builder() -> Result<reqwest::ClientBuilder, Error> {
    let config = platform_config()?;
    Ok(http_builder(&config)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none()))
}

fn platform_config() -> Result<Arc<ClientConfig>, Error> {
    static PLATFORM: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(existing) = PLATFORM.get() {
        return Ok(Arc::clone(existing));
    }
    let provider = CryptoProvider {
        signature_verification_algorithms: aws_lc_rs::default_provider()
            .signature_verification_algorithms,
        ..CryptoProvider::clone(&PROVIDER) // rules-allow: retain the shared suite and exchange policy
    };
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()); // rules-allow: trust store owns its anchors
    let client = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(super::policy::VERSIONS)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::clone(PLATFORM.get_or_init(|| Arc::new(client))))
}

async fn websocket_tls(
    request: Request,
    config: WebSocketConfig,
    nodelay: bool,
    tls: Arc<ClientConfig>,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    tokio_tungstenite::connect_async_tls_with_config(
        request,
        Some(config),
        nodelay,
        Some(tokio_tungstenite::Connector::Rustls(tls)),
    )
    .await
}

#[cfg(test)]
mod tests;
