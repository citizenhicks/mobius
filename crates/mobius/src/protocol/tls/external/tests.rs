use super::*;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SignatureAlgorithm,
};
use rustls::crypto::SupportedKxGroup;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

type Authority = (CertificateDer<'static>, Issuer<'static, KeyPair>);
fn authority(algorithm: &'static SignatureAlgorithm, name: &str) -> Authority {
    let key = KeyPair::generate_for(algorithm).unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let root = params.self_signed(&key).unwrap().der().clone();
    (root, Issuer::new(params, key))
}

fn server(
    group: &'static dyn SupportedKxGroup,
    authority: &Authority,
    signature: &'static SignatureAlgorithm,
) -> tokio_rustls::TlsAcceptor {
    let key = KeyPair::generate_for(signature).unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, &authority.1)
        .unwrap();
    let provider = CryptoProvider {
        kx_groups: vec![group],
        ..aws_lc_rs::default_provider()
    };
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

#[tokio::test]
async fn pooled_concurrent_connections_require_the_matching_key_exchange_leaf_and_ca() {
    use aws_lc_rs::kx_group::{MLKEM768, X25519, X25519MLKEM768};
    use rcgen::{PKCS_ECDSA_P256_SHA256 as EC, PKCS_ED25519 as ED, PKCS_ML_DSA_65 as PQ};
    let pq_ca = authority(&PQ, "test ML-DSA root");
    let ec_ca = authority(&EC, "test ECDSA root");
    let ed_ca = authority(&ED, "test Ed25519 root");
    let mut roots = rustls::RootCertStore::empty();
    for root in [&pq_ca.0, &ec_ca.0, &ed_ca.0] {
        roots.add(root.clone()).unwrap();
    }
    let client = http_builder(&config(roots).unwrap())
        .no_proxy()
        .build()
        .unwrap();
    let cases = [
        (MLKEM768, &pq_ca, &PQ, true),
        (X25519MLKEM768, &pq_ca, &PQ, true),
        (X25519MLKEM768, &ec_ca, &EC, false),
        (X25519, &pq_ca, &PQ, false),
        (MLKEM768, &pq_ca, &EC, false),
        (MLKEM768, &ec_ca, &PQ, false),
        (X25519MLKEM768, &pq_ca, &EC, false),
        (X25519MLKEM768, &ec_ca, &PQ, false),
        (X25519MLKEM768, &ed_ca, &EC, false),
        (X25519MLKEM768, &ec_ca, &ED, false),
        (X25519, &ec_ca, &EC, false),
    ];
    futures_util::future::join_all(cases.into_iter().map(|(group, authority, leaf, allowed)| {
        let client = &client;
        async move {
            let acceptor = server(group, authority, leaf);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let serving = async {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(tls) = acceptor.accept(tcp).await else {
                    assert!(!allowed);
                    return;
                };
                assert!(allowed, "forbidden handshake completed");
                let mut stream = tokio::io::BufReader::new(tls);
                // A relative redirect must keep the same authenticated, pooled connection.
                for status in ["302 Found\r\nLocation: /next", "204 No Content"] {
                    loop {
                        let mut line = String::new();
                        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    stream
                        .get_mut()
                        .write_all(
                            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                    stream.get_mut().flush().await.unwrap();
                }
            };
            let request = client
                .get(format!("https://localhost:{port}"))
                .bearer_auth("test")
                .send();
            let ((), response) = tokio::join!(serving, request);
            assert_eq!(response.is_ok_and(|r| r.status() == 204), allowed);
        }
    }))
    .await;
}

#[test]
fn client_offers_pure_first_even_without_a_managed_root() {
    let config = config(rustls::RootCertStore::empty()).unwrap();
    let mut client =
        rustls::ClientConnection::new(config, ServerName::try_from("service.example").unwrap())
            .unwrap();
    let mut bytes = Vec::new();
    client.write_tls(&mut bytes).unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    acceptor.read_tls(&mut bytes.as_slice()).unwrap();
    let accepted = acceptor.accept().unwrap().unwrap();
    let hello = accepted.client_hello();
    assert_eq!(
        hello.named_groups().unwrap(),
        &[
            rustls::NamedGroup::MLKEM768,
            rustls::NamedGroup::X25519MLKEM768
        ]
    );
    assert_eq!(
        hello.signature_schemes(),
        &[rustls::SignatureScheme::ML_DSA_65]
    );
}
