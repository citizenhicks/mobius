use super::*;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SignatureAlgorithm,
};
use rustls::crypto::SupportedKxGroup;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const CUSTOM: Purpose = Purpose::External(TrustRoots::Operator);
const HOSTED: Purpose = Purpose::External(TrustRoots::Public);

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
    groups: Vec<&'static dyn SupportedKxGroup>,
    version: &'static rustls::SupportedProtocolVersion,
    authority: &Authority,
    signature: &'static SignatureAlgorithm,
) -> tokio_rustls::TlsAcceptor {
    let key = KeyPair::generate_for(signature).unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, &authority.1)
        .unwrap();
    let provider = CryptoProvider {
        kx_groups: groups,
        ..aws_lc_rs::default_provider()
    };
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[version])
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
async fn external_connections_require_pq_exchange_and_trusted_approved_signatures() {
    use aws_lc_rs::kx_group::{MLKEM768, X25519, X25519MLKEM768};
    use rcgen::{PKCS_ECDSA_P256_SHA256 as EC, PKCS_ED25519 as ED, PKCS_ML_DSA_65 as PQ};
    let pq_ca = authority(&PQ, "test ML-DSA root");
    let ec_ca = authority(&EC, "test ECDSA root");
    let ed_ca = authority(&ED, "test Ed25519 root");
    let rsa_ca = authority(&rcgen::PKCS_RSA_SHA256, "test RSA root");
    let unknown = authority(&EC, "unknown ECDSA root");
    let mut roots = rustls::RootCertStore::empty();
    for root in [&pq_ca.0, &ec_ca.0, &ed_ca.0, &rsa_ca.0] {
        roots.add(root.clone()).unwrap();
    }
    let client = http_builder(&CUSTOM.config(roots).unwrap())
        .no_proxy()
        .build()
        .unwrap();
    let cases = [
        (MLKEM768, &pq_ca, &PQ, true),
        (MLKEM768, &ec_ca, &EC, true),
        (MLKEM768, &unknown, &EC, false),
        (X25519MLKEM768, &pq_ca, &PQ, true),
        (X25519MLKEM768, &ec_ca, &EC, true),
        (X25519MLKEM768, &rsa_ca, &rcgen::PKCS_RSA_SHA256, true),
        (X25519MLKEM768, &unknown, &EC, false),
        (MLKEM768, &rsa_ca, &rcgen::PKCS_RSA_SHA256, true),
        (X25519, &pq_ca, &PQ, false),
        (MLKEM768, &pq_ca, &EC, true),
        (MLKEM768, &ec_ca, &PQ, true),
        (X25519MLKEM768, &pq_ca, &EC, true),
        (X25519MLKEM768, &ec_ca, &PQ, true),
        (X25519MLKEM768, &ed_ca, &EC, false),
        (X25519MLKEM768, &ec_ca, &ED, false),
        (X25519, &ec_ca, &EC, false),
    ];
    futures_util::future::join_all(cases.into_iter().map(|(group, authority, leaf, allowed)| {
        let client = &client;
        async move {
            // A dual-capable peer with a classical identity may choose standalone ML-KEM.
            let groups = if group.name() == rustls::NamedGroup::MLKEM768 {
                vec![group, X25519MLKEM768]
            } else {
                vec![group]
            };
            let acceptor = server(groups, &rustls::version::TLS13, authority, leaf);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let serving = async {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(tls) = acceptor.accept(tcp).await else {
                    assert!(!allowed);
                    return;
                };
                assert!(allowed, "forbidden handshake completed");
                assert_eq!(
                    tls.get_ref()
                        .1
                        .negotiated_key_exchange_group()
                        .unwrap()
                        .name(),
                    group.name()
                );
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
    let config = CUSTOM.config(rustls::RootCertStore::empty()).unwrap();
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
        EXTERNAL_SIGNATURES.supported_schemes()
    );
}

#[test]
fn github_git_exception_requires_the_canonical_https_origin() {
    assert!(github_git_origin("GitHub.com", 443));
    for (host, port) in [
        ("github.com", 8443),
        ("codeberg.org", 443),
        ("gist.github.com", 443),
        ("github.com.example", 443),
    ] {
        assert!(!github_git_origin(host, port));
    }
}

#[tokio::test]
async fn conventional_tls_is_available_only_in_an_exception_and_still_requires_trust() {
    use rcgen::PKCS_ECDSA_P256_SHA256 as EC;
    let ca = authority(&EC, "test ECDSA root");
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let server = server(vec![aws_lc_rs::kx_group::X25519], version, &ca, &EC);
        for (purpose, trusted, host, allowed) in [
            (Purpose::Model, true, "localhost", true),
            (Purpose::GitHub, true, "localhost", true),
            (CUSTOM, true, "localhost", false),
            (HOSTED, true, "localhost", false),
            (Purpose::Model, false, "localhost", false),
            (Purpose::GitHub, true, "wrong.example", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let mut roots = rustls::RootCertStore::empty();
            if trusted {
                roots.add(ca.0.clone()).unwrap();
            }
            let connector = tokio_rustls::TlsConnector::from(purpose.config(roots).unwrap());
            let (peer, client) = tokio::join!(
                async { server.accept(listener.accept().await.unwrap().0).await },
                connector.connect(ServerName::try_from(host).unwrap(), socket),
            );
            assert_eq!(client.is_ok(), allowed);
            assert_eq!(peer.is_ok(), allowed);
        }
    }
}

#[test]
fn only_operator_managed_routes_read_the_extra_ca_file() {
    let missing = Some(Path::new("absent-operator-test-ca.pem"));
    assert!(HOSTED.load(missing).is_ok());
    assert!(Purpose::GitHub.load(missing).is_ok());
    assert!(Purpose::Model.load(missing).is_err());
    assert!(CUSTOM.load(missing).is_err());
}
