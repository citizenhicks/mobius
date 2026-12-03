// Shared gateway TLS policy for Rust clients and the iOS bridge.
pub(crate) use super::policy::{PROVIDER, client_builder, server_builder};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::verify_tls13_signature_with_raw_key;
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, DigitallySignedStruct, Error, ServerConfig, SignatureScheme};
use std::sync::Arc;
/// Decodes one lowercase hexadecimal digit already checked by the caller.
const fn hex_value(digit: u8) -> u8 {
    if digit.is_ascii_digit() {
        digit - b'0'
    } else {
        digit - b'a' + 10
    }
}

pub(crate) fn credential_key(credential: &str) -> Option<[u8; 32]> {
    let (key, secret) = credential
        .strip_prefix("m2.")
        .and_then(|value| value.split_once('.'))?;
    if key.len() != 64
        || !matches!(secret.len(), 32 | 64)
        || !key
            .bytes()
            .chain(secret.bytes())
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let mut public = [0u8; 32];
    for (byte, [high, low]) in public.iter_mut().zip(key.as_bytes().as_chunks::<2>().0) {
        *byte = hex_value(*high) << 4 | hex_value(*low);
    }
    Some(public)
}

#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the iOS bridge uses this constructor in gateway interoperability tests"
    )
)]
pub(crate) fn server(key_der: Vec<u8>) -> Result<(Arc<ServerConfig>, [u8; 32]), Error> {
    let key = PROVIDER
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(key_der).into())?;
    if key.choose_scheme(&[SignatureScheme::ML_DSA_65]).is_none() {
        return Err(Error::General(
            "gateway requires an ML-DSA-65 signing key".into(),
        ));
    }
    let public_key = key
        .public_key()
        .ok_or_else(|| Error::General("missing gateway signing public key".into()))?;
    let pin = ::aws_lc_rs::digest::digest(&::aws_lc_rs::digest::SHA256, public_key.as_ref())
        .as_ref()
        .try_into()
        .map_err(|error| Error::General(format!("invalid SHA-256 digest length: {error}")))?;
    let certified = CertifiedKey::new(
        vec![CertificateDer::from(public_key.as_ref().to_vec())],
        key,
    );
    let resolver = AlwaysResolvesServerRawPublicKeys::new(Arc::new(certified));
    let mut config = server_builder()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    config.send_tls13_tickets = 0;
    Ok((Arc::new(config), pin))
}

pub(crate) fn client(pin: [u8; 32]) -> Result<Arc<ClientConfig>, Error> {
    Ok(Arc::new(
        client_builder()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pin(pin)))
            .with_no_client_auth(),
    ))
}

/// RFC 7250 authenticates the gateway against its paired SubjectPublicKeyInfo fingerprint.
#[derive(Debug)]
struct Pin([u8; 32]);
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if ::aws_lc_rs::digest::digest(&::aws_lc_rs::digest::SHA256, cert.as_ref()).as_ref()
            != self.0
        {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature_with_raw_key(
            msg,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            sig,
            &PROVIDER.signature_verification_algorithms,
        )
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
        PROVIDER
            .signature_verification_algorithms
            .supported_schemes()
    }
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

pub(crate) const EXPORTER_LABEL: &[u8] = b"EXPORTER-mobius-gateway-auth-v1";
pub(crate) const PROOF_MARKER: u8 = 0xa3;

/// Separate roles prevent reflection of a client proof as the gateway response
/// or as authority to replace an existing device.
pub(crate) fn proof(digest: &[u8; 32], role: &[u8], exporter: &[u8; 32]) -> [u8; 32] {
    use ::aws_lc_rs::hmac::{Context, HMAC_SHA256, Key};
    let mut mac = Context::with_key(&Key::new(HMAC_SHA256, digest));
    mac.update(role);
    mac.update(exporter);
    let mut output = [0; 32];
    output.copy_from_slice(mac.sign().as_ref());
    output
}

pub(crate) fn verify_proof(
    digest: &[u8; 32],
    role: &[u8],
    exporter: &[u8; 32],
    presented: &[u8],
) -> bool {
    ::aws_lc_rs::constant_time::verify_slices_are_equal(&proof(digest, role, exporter), presented)
        .is_ok()
}

pub(crate) fn exporter<T: rustls::SideData>(
    session: &rustls::ConnectionCommon<T>,
) -> Result<[u8; 32], Error> {
    session.export_keying_material([0; 32], EXPORTER_LABEL, None)
}
