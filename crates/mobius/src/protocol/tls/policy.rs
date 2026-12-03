//! TLS policy shared by gateway transports and outbound model connections.
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::{ClientConfig, ConfigBuilder, Error, ServerConfig, SignatureScheme, WantsVerifier};
use std::sync::{Arc, LazyLock};

static SIGNATURE_ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::aws_lc_rs::ML_DSA_65],
    mapping: &[(SignatureScheme::ML_DSA_65, &[webpki::aws_lc_rs::ML_DSA_65])],
};
pub(super) const RECORD_SUITE: rustls::SupportedCipherSuite =
    aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384;
pub(super) const PURE_GROUP: &dyn rustls::crypto::SupportedKxGroup = aws_lc_rs::kx_group::MLKEM768;
pub(super) const VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// Cryptographic policy for Mobius-owned TLS connections.
pub static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(CryptoProvider {
        cipher_suites: vec![RECORD_SUITE],
        kx_groups: vec![PURE_GROUP],
        signature_verification_algorithms: SIGNATURE_ALGORITHMS,
        ..aws_lc_rs::default_provider()
    })
});

/// Builds a TLS 1.3 client restricted to the Mobius PQ profile.
/// # Errors
/// Returns a rustls configuration error if the provider is incompatible.
pub fn client_builder() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, Error> {
    ClientConfig::builder_with_provider(Arc::clone(&PROVIDER)).with_protocol_versions(VERSIONS)
}

/// Builds a TLS 1.3 server with the same profile.
/// # Errors
/// Returns a rustls configuration error if the provider is incompatible.
pub fn server_builder() -> Result<ConfigBuilder<ServerConfig, WantsVerifier>, Error> {
    ServerConfig::builder_with_provider(Arc::clone(&PROVIDER)).with_protocol_versions(VERSIONS)
}

/// Builds a PKI client using the operator's PQ CA bundle from `SSL_CERT_FILE`.
/// An empty trust store permits local plaintext clients to initialize while TLS fails closed.
/// # Errors
/// Returns an error if an explicitly configured bundle cannot be read or parsed.
pub fn client_config() -> Result<Arc<ClientConfig>, Error> {
    let path = std::env::var_os("SSL_CERT_FILE");
    Ok(Arc::new(
        client_builder()?
            .with_root_certificates(managed_roots(path.as_deref().map(std::path::Path::new))?)
            .with_no_client_auth(),
    ))
}

/// Reads the optional operator-managed PEM trust bundle.
/// # Errors
/// Returns an error when the explicit bundle is unreadable, invalid or empty.
pub fn managed_roots(path: Option<&std::path::Path>) -> Result<rustls::RootCertStore, Error> {
    use rustls::pki_types::{CertificateDer, pem::PemObject as _};
    use std::io::Read as _;
    const MAX_BYTES: usize = 1024 * 1024;
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = path {
        let invalid = |e| Error::General(format!("invalid SSL_CERT_FILE: {e}"));
        let mut contents = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut contents))
            .map_err(|error| Error::General(format!("read SSL_CERT_FILE: {error}")))?;
        if contents.len() > MAX_BYTES {
            return Err(Error::General("SSL_CERT_FILE exceeds 1 MiB".into()));
        }
        for cert in CertificateDer::pem_slice_iter(&contents) {
            roots.add(cert.map_err(invalid)?)?;
        }
        if roots.is_empty() {
            return Err(Error::General(
                "SSL_CERT_FILE contains no certificates".into(),
            ));
        }
    }
    Ok(roots)
}
