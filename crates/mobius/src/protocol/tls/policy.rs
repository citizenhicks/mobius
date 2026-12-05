//! TLS policy shared by gateway transports and outbound model connections.

use std::env;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rustls::crypto::{CryptoProvider, SupportedKxGroup, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use rustls::version::TLS13;
use rustls::{
    ClientConfig, ConfigBuilder, Error, RootCertStore, ServerConfig, SignatureScheme,
    SupportedCipherSuite, SupportedProtocolVersion, WantsVerifier,
};

pub(super) static SIGNATURE_ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::aws_lc_rs::ML_DSA_65],
    mapping: &[(SignatureScheme::ML_DSA_65, &[webpki::aws_lc_rs::ML_DSA_65])],
};
pub(super) const RECORD_SUITE: SupportedCipherSuite =
    aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384;
pub(super) const PURE_GROUP: &dyn SupportedKxGroup = aws_lc_rs::kx_group::MLKEM768;
pub(super) const VERSIONS: &[&SupportedProtocolVersion] = &[&TLS13];

pub(super) fn provider(
    kx_groups: Vec<&'static dyn SupportedKxGroup>,
    signature_verification_algorithms: WebPkiSupportedAlgorithms,
) -> CryptoProvider {
    CryptoProvider {
        cipher_suites: vec![RECORD_SUITE],
        kx_groups,
        signature_verification_algorithms,
        ..aws_lc_rs::default_provider()
    }
}

pub(super) fn operator_ca_file() -> Option<PathBuf> {
    env::var_os("SSL_CERT_FILE").map(PathBuf::from)
}

/// Cryptographic policy for Mobius-owned TLS connections.
pub static PROVIDER: LazyLock<Arc<CryptoProvider>> =
    LazyLock::new(|| Arc::new(provider(vec![PURE_GROUP], SIGNATURE_ALGORITHMS)));

/// Builds a TLS 1.3 client restricted to the Mobius PQ profile.
/// # Errors
/// Returns a rustls configuration error if the provider is incompatible.
pub fn client_builder() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, Error> {
    ClientConfig::builder_with_provider(Arc::clone(&PROVIDER)).with_protocol_versions(VERSIONS)
}

/// Builds a TLS 1.3 server restricted to the supplied cryptographic provider.
/// # Errors
/// Returns a rustls configuration error if the provider is incompatible.
pub fn server_builder_with_provider(
    provider: Arc<CryptoProvider>,
) -> Result<ConfigBuilder<ServerConfig, WantsVerifier>, Error> {
    ServerConfig::builder_with_provider(provider).with_protocol_versions(VERSIONS)
}

/// Builds a TLS 1.3 server with the Mobius PQ profile.
/// # Errors
/// Returns a rustls configuration error if the provider is incompatible.
pub fn server_builder() -> Result<ConfigBuilder<ServerConfig, WantsVerifier>, Error> {
    server_builder_with_provider(Arc::clone(&PROVIDER))
}

/// Builds a PKI client using the operator's PQ CA bundle from `SSL_CERT_FILE`.
/// An empty trust store permits local plaintext clients to initialize while TLS fails closed.
/// # Errors
/// Returns an error if an explicitly configured bundle cannot be read or parsed.
pub fn client_config() -> Result<Arc<ClientConfig>, Error> {
    let path = operator_ca_file();
    Ok(Arc::new(
        client_builder()?
            .with_root_certificates(managed_roots(path.as_deref())?)
            .with_no_client_auth(),
    ))
}

/// Reads the optional operator-managed PEM trust bundle.
/// # Errors
/// Returns an error when the explicit bundle is unreadable, invalid or empty.
pub fn managed_roots(path: Option<&Path>) -> Result<RootCertStore, Error> {
    const MAX_BYTES: usize = 1024 * 1024;
    let mut roots = RootCertStore::empty();
    if let Some(path) = path {
        let invalid = |e| Error::General(format!("invalid CA trust bundle: {e}"));
        let mut contents = Vec::new();
        File::open(path)
            .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut contents))
            .map_err(|error| Error::General(format!("read CA trust bundle: {error}")))?;
        if contents.len() > MAX_BYTES {
            return Err(Error::General("CA trust bundle exceeds 1 MiB".into()));
        }
        for cert in CertificateDer::pem_slice_iter(&contents) {
            roots.add(cert.map_err(invalid)?)?;
        }
        if roots.is_empty() {
            return Err(Error::General(
                "CA trust bundle contains no certificates".into(),
            ));
        }
    }
    Ok(roots)
}
