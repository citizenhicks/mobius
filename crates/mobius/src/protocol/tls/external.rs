//! Authenticated TLS profiles for connections to external services.
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::crypto::{
    ActiveKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms,
    aws_lc_rs,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, NamedGroup, SignatureScheme};
use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    self,
    handshake::client::{Request, Response},
    protocol::WebSocketConfig,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tower_service::Service;
use webpki::aws_lc_rs as alg;

// Each connector future has its own slot across polls, even if Tokio moves it between
// threads. A TLS group is recorded only after AWS-LC completes that connection’s exchange.
tokio::task_local! { static GROUP: Cell<Option<NamedGroup>>; }

#[derive(Debug)]
struct ExternalGroup(&'static dyn SupportedKxGroup);

impl SupportedKxGroup for ExternalGroup {
    fn name(&self) -> NamedGroup {
        self.0.name()
    }
    fn ffdhe_group(&self) -> Option<rustls::ffdhe_groups::FfdheGroup<'static>> {
        None
    }
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Ok(Box::new(ExternalExchange(self.0.start()?)))
    }
}

struct ExternalExchange(Box<dyn ActiveKeyExchange>);

impl ActiveKeyExchange for ExternalExchange {
    fn pub_key(&self) -> &[u8] {
        self.0.pub_key()
    }
    fn group(&self) -> NamedGroup {
        self.0.group()
    }
    fn ffdhe_group(&self) -> Option<rustls::ffdhe_groups::FfdheGroup<'static>> {
        None
    }
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let group = self.group();
        let secret = self.0.complete(peer)?;
        GROUP.try_with(|slot| slot.set(Some(group))).map_err(|e| {
            Error::General(format!("external TLS connection scope unavailable: {e}"))
        })?;
        Ok(secret)
    }
}

static PURE: ExternalGroup = ExternalGroup(super::policy::PURE_GROUP);
static HYBRID: ExternalGroup = ExternalGroup(aws_lc_rs::kx_group::X25519MLKEM768);
static CLASSICAL_SIGNATURES: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        alg::ECDSA_P256_SHA256,
        alg::ECDSA_P256_SHA384,
        alg::ECDSA_P256_SHA512,
        alg::ECDSA_P384_SHA256,
        alg::ECDSA_P384_SHA384,
        alg::ECDSA_P384_SHA512,
        alg::ECDSA_P521_SHA256,
        alg::ECDSA_P521_SHA384,
        alg::ECDSA_P521_SHA512,
        alg::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
        alg::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
        alg::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
        alg::RSA_PKCS1_2048_8192_SHA256,
        alg::RSA_PKCS1_2048_8192_SHA384,
        alg::RSA_PKCS1_2048_8192_SHA512,
        alg::RSA_PKCS1_2048_8192_SHA256_ABSENT_PARAMS,
        alg::RSA_PKCS1_2048_8192_SHA384_ABSENT_PARAMS,
        alg::RSA_PKCS1_2048_8192_SHA512_ABSENT_PARAMS,
    ],
    mapping: &[
        (
            SignatureScheme::ECDSA_NISTP256_SHA256,
            &[alg::ECDSA_P256_SHA256],
        ),
        (
            SignatureScheme::ECDSA_NISTP384_SHA384,
            &[alg::ECDSA_P384_SHA384],
        ),
        (
            SignatureScheme::ECDSA_NISTP521_SHA512,
            &[alg::ECDSA_P521_SHA512],
        ),
        (
            SignatureScheme::RSA_PSS_SHA256,
            &[alg::RSA_PSS_2048_8192_SHA256_LEGACY_KEY],
        ),
        (
            SignatureScheme::RSA_PSS_SHA384,
            &[alg::RSA_PSS_2048_8192_SHA384_LEGACY_KEY],
        ),
        (
            SignatureScheme::RSA_PSS_SHA512,
            &[alg::RSA_PSS_2048_8192_SHA512_LEGACY_KEY],
        ),
        // Advertise PKCS#1 for issuer signatures. rustls independently prohibits these
        // in TLS 1.3 CertificateVerify.
        (
            SignatureScheme::RSA_PKCS1_SHA256,
            &[alg::RSA_PKCS1_2048_8192_SHA256],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA384,
            &[alg::RSA_PKCS1_2048_8192_SHA384],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA512,
            &[alg::RSA_PKCS1_2048_8192_SHA512],
        ),
    ],
};

/// Server-side TLS provider for external HTTP-only connections authenticated with RSA/ECDSA.
#[must_use]
pub fn hybrid_http_provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![aws_lc_rs::kx_group::X25519MLKEM768],
        cipher_suites: vec![super::policy::RECORD_SUITE],
        signature_verification_algorithms: CLASSICAL_SIGNATURES,
        ..aws_lc_rs::default_provider()
    }
}

#[derive(Debug)]
struct ExternalVerifier {
    pure: Option<Arc<WebPkiServerVerifier>>,
    hybrid: Arc<WebPkiServerVerifier>,
}

impl ExternalVerifier {
    fn selected(&self) -> Result<&WebPkiServerVerifier, Error> {
        match GROUP.try_with(Cell::get).ok().flatten() {
            Some(NamedGroup::MLKEM768) => self
                .pure
                .as_deref()
                .ok_or_else(|| Error::General("no trusted ML-DSA authority".into())),
            Some(NamedGroup::X25519MLKEM768) => Ok(&self.hybrid),
            _ => Err(Error::General("missing approved TLS key exchange".into())),
        }
    }
}

impl ServerCertVerifier for ExternalVerifier {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.selected()?
            .verify_server_cert(cert, chain, name, ocsp, now)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.selected()?
            .verify_tls13_signature(message, cert, signature)
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let mut schemes = Vec::new();
        if self.pure.is_some() {
            schemes.push(SignatureScheme::ML_DSA_65);
        }
        schemes.extend(CLASSICAL_SIGNATURES.supported_schemes());
        schemes
    }
}

fn config(mut roots: rustls::RootCertStore) -> Result<Arc<ClientConfig>, Error> {
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()); // rules-allow: the root store owns its trust anchors
    let roots = Arc::new(roots);
    let invalid = |e| Error::General(format!("external TLS trust configuration: {e}"));
    // A parsed trust anchor stores the contents of SubjectPublicKeyInfo. Inspect only the
    // canonical RFC 9881 AlgorithmIdentifier to avoid proposing an unusable key share.
    // The verifier still checks every actual signature in the selected trust path.
    let ml_dsa = rustls::pki_types::alg_id::ML_DSA_65.as_ref();
    let has_pq_anchor = roots.roots.iter().any(|root| {
        matches!(root.subject_public_key_info.as_ref(), [0x30, n, tail @ ..]
            if usize::from(*n) == ml_dsa.len() && tail.starts_with(ml_dsa))
    });
    let pure = if has_pq_anchor {
        Some(
            WebPkiServerVerifier::builder_with_provider(
                Arc::clone(&roots),
                Arc::clone(&super::PROVIDER),
            )
            .build()
            .map_err(invalid)?,
        )
    } else {
        None
    };
    let provider = Arc::new(CryptoProvider {
        kx_groups: if pure.is_some() {
            vec![&PURE, &HYBRID]
        } else {
            vec![&HYBRID]
        },
        ..hybrid_http_provider()
    });
    let hybrid = WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(&provider))
        .build()
        .map_err(invalid)?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(super::policy::VERSIONS)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ExternalVerifier { pure, hybrid }))
        .with_no_client_auth();
    // Every new connection must authenticate against its negotiated group.
    config.resumption = Resumption::disabled();
    Ok(Arc::new(config))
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

#[derive(Clone)]
struct ConnectionScope;

impl<S> tower_layer::Layer<S> for ConnectionScope {
    type Service = ScopedConnector<S>;
    fn layer(&self, inner: S) -> Self::Service {
        ScopedConnector(inner)
    }
}

#[derive(Clone)]
struct ScopedConnector<S>(S);

impl<T, S: Service<T>> Service<T> for ScopedConnector<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = tokio::task::futures::TaskLocalFuture<Cell<Option<NamedGroup>>, S::Future>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }
    fn call(&mut self, request: T) -> Self::Future {
        GROUP.scope(Cell::new(None), self.0.call(request))
    }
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
    reqwest::Client::builder()
        .tls_backend_preconfigured(ClientConfig::clone(config)) // rules-allow: reqwest takes an owned config and shares its verifier and roots
        .connector_layer(ConnectionScope)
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
    GROUP
        .scope(
            Cell::new(None),
            tokio_rustls::TlsConnector::from(config).connect(name, stream),
        )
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
    GROUP
        .scope(
            Cell::new(None),
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(config),
                nodelay,
                Some(tokio_tungstenite::Connector::Rustls(tls)),
            ),
        )
        .await
}

#[cfg(test)]
mod tests;
