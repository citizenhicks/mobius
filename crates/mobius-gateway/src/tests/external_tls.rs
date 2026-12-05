//! Exercises the public external TLS clients used by the gateway.
use super::{Authority, authority, localhost_cert, write_roots};
use mobius::backend::model::provider::HttpClient;
use mobius::protocol::tls::external;
use rcgen::SignatureAlgorithm;
use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs};
use rustls::pki_types::PrivatePkcs8KeyDer;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

fn server(
    groups: Vec<&'static dyn SupportedKxGroup>,
    version: &'static rustls::SupportedProtocolVersion,
    authority: &Authority,
    signature: &'static SignatureAlgorithm,
) -> tokio_rustls::TlsAcceptor {
    let (leaf, key) = localhost_cert(authority, signature);
    let provider = CryptoProvider {
        kx_groups: groups,
        ..aws_lc_rs::default_provider()
    };
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf], PrivatePkcs8KeyDer::from(key).into())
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
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("roots.pem");
    write_roots(&bundle, [&pq_ca, &ec_ca, &ed_ca, &rsa_ca]);
    let client = external::http_client_builder(Some(&bundle))
        .unwrap()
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
            check(
                client,
                acceptor,
                group.name(),
                "localhost",
                &["302 Found\r\nLocation: /next", "204 No Content"],
                allowed,
            )
            .await;
        }
    }))
    .await;
}

#[tokio::test]
async fn compatibility_connections_still_check_the_hostname_and_trusted_ca() {
    use rcgen::PKCS_ECDSA_P256_SHA256 as EC;
    // Start a separate process with a private operator CA. rustls clients cache
    // SSL_CERT_FILE on first use; other tests must keep their own environment.
    const BUNDLE: &str = "MOBIUS_TEST_MODEL_CA_PATH";
    let Some(bundle) = std::env::var_os(BUNDLE) else {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operator.pem");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(BUNDLE, &path)
            .env("SSL_CERT_FILE", &path)
            .status()
            .unwrap();
        assert!(
            status.success() && path.is_file(),
            "subprocess exited with {status} and bundle exists={}",
            path.is_file()
        );
        return;
    };
    let ca = authority(&EC, "operator");
    let unknown = authority(&EC, "untrusted");
    write_roots(Path::new(&bundle), [&ca]);
    let model = external::model_http_client_builder()
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    let strict = external::http_client_builder(None)
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    let hosted = external::TrustRoots::Public
        .http_client_builder()
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    let public = external::compatible_public_http_client_builder()
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        for (client, issuer, host, allowed) in [
            (&model, &ca, "localhost", true),
            (&model, &ca, "127.0.0.1", false),
            (&model, &unknown, "localhost", false),
            (&strict, &ca, "localhost", false),
            (&public, &ca, "localhost", false),
        ] {
            let acceptor = server(vec![aws_lc_rs::kx_group::X25519], version, issuer, &EC);
            check(
                client,
                acceptor,
                rustls::NamedGroup::X25519,
                host,
                &["204 No Content"],
                allowed,
            )
            .await;
        }
    }
    for (client, allowed) in [(&strict, true), (&hosted, false), (&public, false)] {
        let acceptor = server(
            vec![aws_lc_rs::kx_group::MLKEM768],
            &rustls::version::TLS13,
            &ca,
            &EC,
        );
        check(
            client,
            acceptor,
            rustls::NamedGroup::MLKEM768,
            "localhost",
            &["204 No Content"],
            allowed,
        )
        .await;
    }
}

async fn check(
    client: &HttpClient,
    acceptor: tokio_rustls::TlsAcceptor,
    group: rustls::NamedGroup,
    host: &str,
    replies: &[&str],
    allowed: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let serve = async {
        let tcp = listener.accept().await.unwrap().0;
        let Ok(tls) = acceptor.accept(tcp).await else {
            assert!(!allowed, "expected handshake to succeed for {host}");
            return;
        };
        assert!(allowed, "forbidden handshake completed");
        assert_eq!(
            tls.get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap()
                .name(),
            group
        );
        // A relative redirect must reuse this authenticated connection.
        let mut stream = tokio::io::BufReader::new(tls);
        for status in replies {
            loop {
                let mut line = String::new();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .get_mut()
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                .await
                .unwrap();
            stream.get_mut().flush().await.unwrap();
        }
    };
    let request = client
        .get(format!("https://{host}:{port}"))
        .bearer_auth("test")
        .send();
    let ((), response) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(serve, request)
    })
    .await
    .unwrap();
    assert_eq!(response.is_ok_and(|r| r.status() == 204), allowed);
}
