//! TLS for third-party services. The caller selects the profile for the operation.

use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use rustls::crypto::{CryptoProvider, SupportedKxGroup, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::{ServerName, SignatureVerificationAlgorithm, alg_id};
use rustls::{ClientConfig, Error, SignatureScheme};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Algorithm = &'static dyn SignatureVerificationAlgorithm;
type SignatureTable = (Vec<Algorithm>, Vec<(SignatureScheme, &'static [Algorithm])>);

const EXTERNAL_KX_GROUPS: [&dyn SupportedKxGroup; 2] = [
    super::policy::PURE_GROUP,
    aws_lc_rs::kx_group::X25519MLKEM768,
];

// Use AWS-LC's TLS mappings and certificate algorithms for the approved key types.
static EXTERNAL_SIGNATURES: LazyLock<WebPkiSupportedAlgorithms> = LazyLock::new(|| {
    fn approved(algorithm: Algorithm) -> bool {
        [
            alg_id::ML_DSA_65,
            alg_id::RSA_ENCRYPTION,
            alg_id::ECDSA_P256,
            alg_id::ECDSA_P384,
            alg_id::ECDSA_P521,
        ]
        .contains(&algorithm.public_key_alg_id())
    }
    static TABLE: LazyLock<SignatureTable> = LazyLock::new(|| {
        let defaults = aws_lc_rs::default_provider().signature_verification_algorithms;
        let chain = defaults
            .all
            .iter()
            .copied()
            .filter(|algorithm| approved(*algorithm))
            .collect();
        let mut handshake: Vec<_> = defaults
            .mapping
            .iter()
            .copied()
            .filter(|(_, algorithms)| algorithms.iter().copied().all(approved))
            .collect();
        handshake.sort_by_key(|(scheme, _)| *scheme != SignatureScheme::ML_DSA_65);
        (chain, handshake)
    });
    WebPkiSupportedAlgorithms {
        all: &TABLE.0,
        mapping: &TABLE.1,
    }
});

/// Inbound webhooks offer both exchanges with the gateway’s ML-DSA identity.
pub static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(super::policy::provider(
        EXTERNAL_KX_GROUPS.to_vec(),
        super::policy::SIGNATURE_ALGORITHMS,
    ))
});

/// Trust anchors for ordinary external TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrustRoots {
    /// Only the bundled public WebPKI roots.
    Public,
    /// Public roots plus the operator's configured CA bundle.
    Operator,
}

/// TLS handshake policy for an outbound third-party connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compatibility {
    /// External TLS 1.3 with post-quantum key exchange and operator trust roots.
    PostQuantum,
    /// Conventional TLS with public WebPKI roots only for a caller-scoped origin exception.
    ConventionalPublic,
}

#[derive(Clone, Copy)]
enum Profile {
    External(TrustRoots),
    Compatible(TrustRoots),
}

impl Profile {
    fn config(self, ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, Error> {
        let mut roots = super::managed_roots(ca_file)?;
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()); // rules-allow: the store owns its anchors
        let (provider, versions) = match self {
            Self::External(_) => (
                super::policy::provider(EXTERNAL_KX_GROUPS.to_vec(), *EXTERNAL_SIGNATURES),
                super::policy::VERSIONS,
            ),
            Self::Compatible(_) => {
                let mut kx_groups = Vec::with_capacity(EXTERNAL_KX_GROUPS.len() + 3);
                kx_groups.extend_from_slice(&EXTERNAL_KX_GROUPS);
                kx_groups.extend_from_slice(&[
                    aws_lc_rs::kx_group::X25519,
                    aws_lc_rs::kx_group::SECP256R1,
                    aws_lc_rs::kx_group::SECP384R1,
                ]);
                (
                    CryptoProvider {
                        kx_groups,
                        ..aws_lc_rs::default_provider()
                    },
                    rustls::DEFAULT_VERSIONS,
                )
            }
        };
        Ok(Arc::new(
            ClientConfig::builder_with_provider(Arc::new(provider))
                .with_protocol_versions(versions)?
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ))
    }

    fn cache_entry(self) -> (&'static OnceLock<Arc<ClientConfig>>, Option<PathBuf>) {
        static EXTERNAL: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static COMPAT_OPERATOR: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static COMPAT_PUBLIC: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static HOSTED: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        let (Self::External(roots) | Self::Compatible(roots)) = self;
        let ca_file = match roots {
            TrustRoots::Public => None,
            TrustRoots::Operator => super::policy::operator_ca_file(),
        };
        let cache = match (self, &ca_file) {
            (Self::External(_), None) => &HOSTED,
            (Self::External(_), Some(_)) => &EXTERNAL,
            (Self::Compatible(_), None) => &COMPAT_PUBLIC,
            (Self::Compatible(_), Some(_)) => &COMPAT_OPERATOR,
        };
        (cache, ca_file)
    }

    fn cached(self) -> Result<Arc<ClientConfig>, Error> {
        let (cache, ca_file) = self.cache_entry();
        if let Some(config) = cache.get() {
            return Ok(Arc::clone(config));
        }
        let config = self.config(ca_file.as_deref())?;
        Ok(Arc::clone(cache.get_or_init(|| config)))
    }

    async fn cached_async(self) -> Result<Arc<ClientConfig>, Error> {
        let (cache, ca_file) = self.cache_entry();
        if let Some(config) = cache.get() {
            return Ok(Arc::clone(config));
        }
        let config = tokio::task::spawn_blocking(move || self.config(ca_file.as_deref()))
            .await
            .map_err(|error| Error::General(format!("load TLS configuration: {error}")))??;
        Ok(Arc::clone(cache.get_or_init(|| config)))
    }
}

/// Builds an HTTP client that authenticates against the negotiated external TLS profile.
/// An explicit CA file overrides the process's managed trust bundle.
/// # Errors
/// Returns an error for invalid certificates or TLS configuration.
pub fn http_client_builder(ca_file: Option<&Path>) -> Result<reqwest::ClientBuilder, Error> {
    let config = match ca_file {
        Some(path) => Profile::External(TrustRoots::Operator).config(Some(path))?,
        None => Profile::External(TrustRoots::Operator).cached()?,
    };
    Ok(http_builder(&config))
}

/// Builds an HTTPS-only, non-redirecting HTTP client with conventional TLS and bundled
/// public WebPKI roots for caller-scoped origin exceptions.
/// # Errors
/// Returns an error if the TLS configuration cannot be built.
pub fn compatible_public_http_client_builder() -> Result<reqwest::ClientBuilder, Error> {
    let config = Profile::Compatible(TrustRoots::Public).cached()?;
    Ok(http_builder(&config)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none()))
}

fn http_builder(config: &ClientConfig) -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(ClientConfig::clone(config)) // rules-allow: reqwest takes an owned config and shares its verifier and roots
}

/// Opens a TLS stream to a third-party host using the selected compatibility policy.
/// # Errors
/// Returns connection and certificate validation errors.
pub async fn connect_tls(
    host: &str,
    port: u16,
    compatibility: Compatibility,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let stream = TcpStream::connect((host, port)).await?;
    connect_tls_stream(host, stream, compatibility).await
}

/// Upgrades an already-connected TCP stream to TLS using the selected compatibility policy.
/// # Errors
/// Returns certificate and TLS handshake validation errors.
pub async fn connect_tls_stream(
    host: &str,
    stream: TcpStream,
    compatibility: Compatibility,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let profile = match compatibility {
        Compatibility::PostQuantum => Profile::External(TrustRoots::Operator),
        Compatibility::ConventionalPublic => Profile::Compatible(TrustRoots::Public),
    };
    let config = profile.cached_async().await.map_err(io::Error::other)?;
    let name = ServerName::try_from(host)
        .map_err(io::Error::other)?
        .to_owned();
    tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
}

/// Returns whether a URL host identifies the local loopback interface.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let parsed: Result<IpAddr, _> = host.trim_matches(['[', ']']).parse();
    host.eq_ignore_ascii_case("localhost") || parsed.is_ok_and(|ip| ip.is_loopback())
}

/// Returns whether a URL is HTTPS with a host and no embedded credentials, query, or fragment.
#[must_use]
pub fn is_clean_https_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Allows HTTPS to remote services and HTTP only to explicit loopback addresses.
#[must_use]
pub fn permits_http_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        url.scheme() == "https" || (url.scheme() == "http" && is_loopback_host(host))
    })
}

impl TrustRoots {
    /// Configures HTTP with ordinary PQ TLS and these trust anchors.
    /// # Errors
    /// Returns an error if the selected TLS profile cannot be configured.
    pub fn http_client_builder(self) -> Result<reqwest::ClientBuilder, Error> {
        Ok(http_builder(Profile::External(self).cached()?.as_ref()))
    }

    /// Connects a gateway relay over WSS with ordinary PQ TLS.
    /// # Errors
    /// Returns TLS, connection or WebSocket upgrade errors.
    pub async fn connect_relay(
        self,
        request: Request,
        config: WebSocketConfig,
    ) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
        if request.uri().scheme_str() != Some("wss") {
            return Err(tungstenite::Error::Io(io::Error::other(
                "relay requires WSS",
            )));
        }
        websocket_tls(request, config, true, Profile::External(self)).await
    }
}

/// Opens a provider API WebSocket with the model connection policy.
/// # Errors
/// Returns TLS validation, TCP, or HTTP upgrade errors.
pub async fn connect_model_websocket(
    request: Request,
    config: WebSocketConfig,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    websocket_tls(
        request,
        config,
        false,
        Profile::Compatible(TrustRoots::Operator),
    )
    .await
}

/// Builds a client for requests to a configured model API. Provider credentials
/// stay at their original destination. Callers validate loopback HTTP with `permits_http_url`.
/// # Errors
/// Returns an error if the operator’s CA bundle cannot be loaded.
pub fn model_http_client_builder() -> Result<reqwest::ClientBuilder, Error> {
    let config = Profile::Compatible(TrustRoots::Operator).cached()?;
    Ok(http_builder(&config).redirect(reqwest::redirect::Policy::none()))
}

async fn websocket_tls(
    request: Request,
    config: WebSocketConfig,
    nodelay: bool,
    profile: Profile,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    let uri = request.uri();
    if uri.scheme_str() == Some("ws") && !uri.host().is_some_and(is_loopback_host) {
        return Err(tungstenite::Error::Io(io::Error::other(
            "plaintext WebSockets require loopback",
        )));
    }
    let tls = profile.cached_async().await.map_err(io::Error::other)?;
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
