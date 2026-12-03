//! Certificate fixtures shared by the gateway TLS client and listener tests.
use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SignatureAlgorithm,
};
use rustls::pki_types::CertificateDer;
use std::fs::File;
use std::io::Write as _;
use std::path::Path;

mod external_tls;

pub(crate) fn pem(label: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64::engine::general_purpose::STANDARD.encode(der)
    )
}

pub(crate) fn write_roots<'a>(path: &Path, roots: impl IntoIterator<Item = &'a Authority>) {
    let mut file = File::create_new(path).unwrap();
    for (cert, _) in roots {
        file.write_all(pem("CERTIFICATE", cert).as_bytes()).unwrap();
    }
}

pub(crate) type Authority = (CertificateDer<'static>, Issuer<'static, KeyPair>);
pub(crate) fn authority(algorithm: &'static SignatureAlgorithm, name: &str) -> Authority {
    let key = KeyPair::generate_for(algorithm).unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let root = params.self_signed(&key).unwrap().der().clone();
    (root, Issuer::new(params, key))
}

pub(crate) fn localhost_cert(
    authority: &Authority,
    signature: &'static SignatureAlgorithm,
) -> (CertificateDer<'static>, Vec<u8>) {
    let key = KeyPair::generate_for(signature).unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, &authority.1)
        .unwrap();
    (leaf.der().clone(), key.serialize_der())
}
