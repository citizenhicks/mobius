//! TLS for third-party services. The operation determines whether conventional TLS is allowed.
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::{ServerName, SignatureVerificationAlgorithm, alg_id};
use rustls::{ClientConfig, Error, SignatureScheme};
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
type Algorithm = &'static dyn SignatureVerificationAlgorithm;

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
    static CHAIN: LazyLock<Vec<Algorithm>> = LazyLock::new(|| {
        aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .all
            .iter()
            .copied()
            .filter(|algorithm| approved(*algorithm))
            .collect()
    });
    static HANDSHAKE: LazyLock<Vec<(SignatureScheme, &'static [Algorithm])>> =
        LazyLock::new(|| {
            let mut schemes: Vec<_> = aws_lc_rs::default_provider()
                .signature_verification_algorithms
                .mapping
                .iter()
                .copied()
                .filter(|(_, algorithms)| algorithms.iter().copied().all(approved))
                .collect();
            schemes.sort_by_key(|(scheme, _)| *scheme != SignatureScheme::ML_DSA_65);
            schemes
        });
    WebPkiSupportedAlgorithms {
        all: &CHAIN,
        mapping: &HANDSHAKE,
    }
});

/// Inbound webhooks offer both exchanges with the gateway’s ML-DSA identity.
pub static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(CryptoProvider {
        kx_groups: vec![
            super::policy::PURE_GROUP,
            aws_lc_rs::kx_group::X25519MLKEM768,
        ],
        ..CryptoProvider::clone(&super::PROVIDER) // rules-allow: retain the shared suite and signature policy
    })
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
                CryptoProvider {
                    signature_verification_algorithms: *EXTERNAL_SIGNATURES,
                    ..CryptoProvider::clone(&PROVIDER) // rules-allow: use the same PQ groups and record suite as external ingress
                },
                super::policy::VERSIONS,
            ),
            Self::Compatible(_) => {
                let mut provider = aws_lc_rs::default_provider();
                provider.kx_groups.clone_from(&PROVIDER.kx_groups);
                provider.kx_groups.extend([
                    aws_lc_rs::kx_group::X25519,
                    aws_lc_rs::kx_group::SECP256R1,
                    aws_lc_rs::kx_group::SECP384R1,
                ]);
                (provider, rustls::DEFAULT_VERSIONS)
            }
        };
        Ok(Arc::new(
            ClientConfig::builder_with_provider(Arc::new(provider))
                .with_protocol_versions(versions)?
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ))
    }

    fn cached(self) -> Result<Arc<ClientConfig>, Error> {
        static EXTERNAL: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static COMPAT_OPERATOR: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static COMPAT_PUBLIC: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        static HOSTED: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        let (Self::External(roots) | Self::Compatible(roots)) = self;
        let ca_file = match roots {
            TrustRoots::Public => None,
            TrustRoots::Operator => std::env::var_os("SSL_CERT_FILE").map(PathBuf::from),
        };
        let cache = match (self, &ca_file) {
            (Self::External(_), None) => &HOSTED,
            (Self::External(_), Some(_)) => &EXTERNAL,
            (Self::Compatible(_), None) => &COMPAT_PUBLIC,
            (Self::Compatible(_), Some(_)) => &COMPAT_OPERATOR,
        };
        if let Some(config) = cache.get() {
            return Ok(Arc::clone(config));
        }
        let config = self.config(ca_file.as_deref())?;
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

/// Selects TLS for the managed installer. Only the official npm registry may
/// use conventional TLS. The caller restricts that client to locked tarballs.
/// Custom registries and other downloads use ordinary external TLS.
/// # Errors
/// Returns an error if the selected TLS configuration cannot be built.
pub fn download_http_client_builder(
    ca_file: Option<&Path>,
    npm_registry: Option<&reqwest::Url>,
) -> Result<reqwest::ClientBuilder, Error> {
    if npm_registry.is_some_and(|url| url.as_str() == "https://registry.npmjs.org/") {
        let config = Profile::Compatible(TrustRoots::Public).cached()?;
        return Ok(http_builder(&config)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none()));
    }
    http_client_builder(ca_file)
}

fn http_builder(config: &ClientConfig) -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(ClientConfig::clone(config)) // rules-allow: reqwest takes an owned config and shares its verifier and roots
}

/// Opens the TLS connection for one HTTPS Git destination. Redirects are
/// classified again by the caller when it opens the next connection.
/// # Errors
/// Returns connection and certificate validation errors.
pub async fn connect_git_tls(
    host: &str,
    port: u16,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let profile = if github_git_origin(host, port) {
        Profile::Compatible(TrustRoots::Public)
    } else {
        Profile::External(TrustRoots::Operator)
    };
    let config = profile.cached().map_err(io::Error::other)?;
    let name = ServerName::try_from(host)
        .map_err(io::Error::other)?
        .to_owned();
    let stream = TcpStream::connect((host, port)).await?;
    tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
}

fn github_git_origin(host: &str, port: u16) -> bool {
    port == 443 && host.eq_ignore_ascii_case("github.com")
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
    nodelay: bool,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), tungstenite::Error> {
    websocket_tls(
        request,
        config,
        nodelay,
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
    if uri.scheme_str() == Some("ws") && !uri.host().is_some_and(loopback) {
        return Err(tungstenite::Error::Io(io::Error::other(
            "plaintext WebSockets require loopback",
        )));
    }
    let tls = profile.cached().map_err(io::Error::other)?;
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
