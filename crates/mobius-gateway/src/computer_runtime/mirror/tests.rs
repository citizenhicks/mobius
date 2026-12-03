use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::*;

#[test]
fn only_the_official_registry_uses_public_compatibility_tls_for_downloads() {
    let config = ComputerConfig::default();
    let missing = Some(Path::new("absent-operator-test-ca.pem"));
    for (registry, allowed) in [
        ("https://registry.npmjs.org:443/", true),
        ("https://registry.npmjs.org:8443/", false),
        ("http://registry.npmjs.org/", false),
        ("https://registry.npmjs.org/mirror/", false),
        ("https://registry.npmjs.org.example/", false),
        ("https://registry.npmjs.org@packages.example/", false),
    ] {
        let registry = Url::parse(registry).unwrap();
        assert_eq!(
            super::super::download_client(&config, missing, Some(&registry)).is_ok(),
            allowed,
            "unexpected compatibility policy for {registry}"
        );
    }
    assert!(
        super::super::download_client(&config, missing, None).is_err(),
        "non-npm download must load the explicit CA bundle"
    );
}

#[tokio::test]
async fn each_installer_can_read_only_its_approved_artifacts() {
    let mut mirror = Mirror::open(&ComputerConfig::default(), InstallerKind::Npm)
        .await
        .unwrap();
    mirror.registry = source("https://mirror.example/packages").unwrap();
    mirror.chromium = source("https://browser.example/downloads").unwrap();
    let url = |artifact: &str| format!("{}{artifact}", mirror.prefix);
    let tarball = url("npm/playwright/-/playwright-1.65.0.tgz");
    let browser = url("chromium/builds/cft/release/chrome.zip");
    assert_eq!(
        mirror.upstream(&tarball).unwrap().as_str(),
        "https://mirror.example/packages/playwright/-/playwright-1.65.0.tgz"
    );
    assert!(
        mirror.upstream(&browser).is_err(),
        "npm mirror must reject browser archive paths"
    );
    assert!(
        mirror.upstream(&url("npm/unlocked/-/other.tgz")).is_err(),
        "npm mirror must reject unlocked tarballs"
    );
    assert!(
        mirror
            .upstream("/unguessable/npm/playwright/-/playwright-1.65.0.tgz")
            .is_err(),
        "mirror must reject wrong path prefix"
    );
    mirror.kind = InstallerKind::Browser;
    assert_eq!(
        mirror.upstream(&browser).unwrap().as_str(),
        "https://browser.example/downloads/builds/cft/release/chrome.zip"
    );
    assert!(
        mirror.upstream(&tarball).is_err(),
        "browser mirror must reject npm tarballs"
    );
    for path in [
        "chromium/builds/../other.zip",
        "browser/builds/%2e%2e/other.zip",
        "browser/https://elsewhere.example/file.zip",
    ] {
        assert!(
            mirror.upstream(&url(path)).is_err(),
            "traversal or foreign path {path} must be rejected"
        );
    }
}

fn tls_source(dir: &Path) -> (PathBuf, tokio_rustls::TlsAcceptor) {
    use rcgen::PKCS_ML_DSA_65 as PQ;
    let ca = crate::tests::authority(&PQ, "mirror test root");
    let trust = dir.join("ca.pem");
    crate::tests::write_roots(&trust, [&ca]);
    let (leaf, key) = crate::tests::localhost_cert(&ca, &PQ);
    let tls = mobius::protocol::tls::server_builder()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
        )
        .unwrap();
    (trust, tokio_rustls::TlsAcceptor::from(Arc::new(tls)))
}

async fn local_get(address: SocketAddr, path: &str) -> TcpStream {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    socket
}

#[tokio::test]
async fn stalled_and_dropped_peers_leave_other_downloads_available() {
    let dir = tempfile::tempdir().unwrap();
    let (trust, tls) = tls_source(dir.path());
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut mirror = Mirror::open(&ComputerConfig::default(), InstallerKind::Browser)
        .await
        .unwrap();
    mirror.client = mobius::protocol::tls::external::http_client_builder(Some(&trust))
        .unwrap()
        .https_only(true)
        .no_proxy()
        .build()
        .unwrap();
    mirror.chromium = source(&format!(
        "https://localhost:{}",
        upstream.local_addr().unwrap().port()
    ))
    .unwrap();
    let address = mirror.listener.local_addr().unwrap();
    let artifact = format!("{}chromium/builds/test.zip", mirror.prefix);
    let listener = tokio::spawn(async move { mirror.serve().await });

    let source = tokio::spawn(async move {
        // First fetch fails TLS, second has a client that disconnects mid-body,
        // third serves a complete archive. All are sent over the real listener.
        drop(upstream.accept().await.unwrap());
        for (length, body) in [(1024, "x"), (7, "archive")] {
            let tcp = upstream.accept().await.unwrap().0;
            let mut stream = BufReader::new(tls.accept(tcp).await.unwrap());
            loop {
                let mut header = String::new();
                assert_ne!(stream.read_line(&mut header).await.unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
            }
            stream.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
            stream.get_mut().flush().await.unwrap();
            if length == 1024 {
                // The mirror must release upstream when the child disconnects.
                let mut byte = [0_u8; 1];
                let result = stream.read(&mut byte).await;
                assert!(
                    matches!(result, Ok(0) | Err(_)),
                    "upstream socket should close when child disconnects, got: {result:?}"
                );
            }
        }
    });

    let mut stalled = TcpStream::connect(address).await.unwrap();
    stalled.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    let mut abandoned = TcpStream::connect(address).await.unwrap();
    abandoned.write_all(b"GET /").await.unwrap();
    drop(abandoned);
    tokio::time::timeout(HEADER_TIMEOUT, async {
        let mut failure = String::new();
        local_get(address, &artifact)
            .await
            .read_to_string(&mut failure)
            .await
            .unwrap();
        assert!(
            failure.starts_with("HTTP/1.1 502"),
            "TLS failure should return 502, got: {failure}"
        );
        let mut partial = BufReader::new(local_get(address, &artifact).await);
        loop {
            let mut header = String::new();
            assert_ne!(partial.read_line(&mut header).await.unwrap(), 0);
            if header == "\r\n" {
                break;
            }
        }
        assert_eq!(partial.read_u8().await.unwrap(), b'x');
        drop(partial);
        let mut success = String::new();
        local_get(address, &artifact)
            .await
            .read_to_string(&mut success)
            .await
            .unwrap();
        assert!(
            success.starts_with("HTTP/1.1 200"),
            "complete download should return 200, got: {success}"
        );
        assert!(
            success.ends_with("archive"),
            "complete download body should match archive, got: {success}"
        );
        source.await.unwrap();
    })
    .await
    .expect("a partial header or previous failure blocked an independent download");
    let mut idle = Vec::new();
    tokio::time::timeout(
        HEADER_TIMEOUT + Duration::from_secs(1),
        stalled.read_to_end(&mut idle),
    )
    .await
    .expect("partial headers should expire")
    .unwrap();
    listener.abort();
}

#[tokio::test]
async fn pending_downloads_do_not_open_unbounded_upstream_connections() {
    let mut mirror = Mirror::open(&ComputerConfig::default(), InstallerKind::Browser)
        .await
        .unwrap();
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    mirror.chromium = source(&format!(
        "https://127.0.0.1:{}",
        upstream.local_addr().unwrap().port()
    ))
    .unwrap();
    mirror.client = mobius::protocol::tls::external::http_client_builder(None)
        .unwrap()
        .https_only(true)
        .no_proxy()
        .build()
        .unwrap();
    let address = mirror.listener.local_addr().unwrap();
    let artifact = format!("{}chromium/builds/test.zip", mirror.prefix);
    let serving = tokio::spawn(async move { mirror.serve().await });
    let mut local = Vec::new();
    for _ in 0..=MAX_CONNECTIONS {
        local.push(local_get(address, &artifact).await);
    }
    let mut pending = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        pending.push(
            tokio::time::timeout(HEADER_TIMEOUT, upstream.accept())
                .await
                .unwrap()
                .unwrap()
                .0,
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), upstream.accept())
            .await
            .is_err(),
        "mirror must cap concurrent upstream connections at {MAX_CONNECTIONS}"
    );
    drop(pending.pop());
    tokio::time::timeout(HEADER_TIMEOUT, upstream.accept())
        .await
        .expect("queued download did not start after a slot opened")
        .unwrap();
    drop(pending);
    for mut download in local {
        let mut reply = String::new();
        tokio::time::timeout(HEADER_TIMEOUT, download.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(
            reply.starts_with("HTTP/1.1 502"),
            "dropped upstream should return 502, got: {reply}"
        );
    }
    serving.abort();
}
