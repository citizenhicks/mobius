use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::Ed25519KeyPair;
use futures_util::{SinkExt as _, StreamExt as _};
use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs as rustls_aws_lc_rs;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::stream::{MAX_RECORD, forward};
use super::*;
use crate::Error;

#[tokio::test]
async fn gateway_and_client_accept_the_last_valid_websocket_byte() {
    for role in [Role::Client, Role::Server] {
        let (a, b) = tokio::io::duplex(131_072);
        let other = if role == Role::Client {
            Role::Server
        } else {
            Role::Client
        };
        let mut receiver =
            WebSocketStream::from_raw_socket(a, role, Some(websocket_config())).await;
        let mut sender = WebSocketStream::from_raw_socket(b, other, None).await;
        for size in [65_535, 65_536] {
            sender
                .send(Message::Binary(vec![13; size].into()))
                .await
                .unwrap();
            let result = receiver.next().await.unwrap();
            if size == 65_535 {
                assert_eq!(result.unwrap().len(), size);
            } else {
                assert!(
                    matches!(
                        result,
                        Err(tokio_tungstenite::tungstenite::Error::Capacity(_))
                    ),
                    "oversized messages must fail"
                );
            }
        }
    }
}

#[tokio::test]
async fn paired_channel_requires_the_pinned_signer_and_standalone_mlkem() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::open(&dir.path().join("auth.json")).unwrap();
    let code = id.credential(&"a".repeat(32));
    for expected in [true, false] {
        let (a, b) = tokio::io::duplex(4096);
        let a = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let b = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let wrong = format!("m2.{}.{}", "0".repeat(64), "a".repeat(32));
        let acceptor = id.acceptor();
        let (client, server) = tokio::join!(
            connect(
                a,
                credential_key(if expected { &code } else { &wrong }).unwrap()
            ),
            acceptor.accept(byte_stream(b, None))
        );
        if !expected {
            assert!(client.is_err(), "wrong pin must fail");
            continue;
        }
        let mut client = client.unwrap();
        let mut server = server.unwrap();
        assert_eq!(
            client
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap()
                .name(),
            rustls::NamedGroup::MLKEM768
        );
        assert_eq!(
            client
                .get_ref()
                .1
                .negotiated_cipher_suite()
                .unwrap()
                .suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        );
        let payload = vec![42; crate::wire::MAX_FRAME_BYTES];
        let mut received = vec![0; payload.len()];
        let (sent, read) = tokio::join!(
            async {
                client.write_all(&payload).await?;
                client.flush().await
            },
            server.read_exact(&mut received)
        );
        sent.unwrap();
        read.unwrap();
        assert_eq!(received, payload);
        // A clean TLS close cannot turn an incomplete application frame into a message.
        client.write_all(b"\0\0\0\x02{").await.unwrap();
        client.shutdown().await.unwrap();
        let mut frames = crate::wire::FrameReader::new(server);
        assert!(
            matches!(crate::wire::read_frame::<String>(&mut frames).await,
            Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::UnexpectedEof),
            "truncated application frames must fail"
        );
    }
}

#[tokio::test]
async fn a_valid_tls_signer_alone_cannot_complete_gateway_authentication() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::open(&dir.path().join("auth.json")).unwrap();
    let credential = identity.credential(&"a".repeat(32));
    let (a, b) = tokio::io::duplex(4096);
    let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let acceptor = identity.acceptor();
    let (client, server) = tokio::join!(
        connect(client, identity.public),
        acceptor.accept(byte_stream(server, None))
    );
    let mut client = client.unwrap();
    let mut server = server.unwrap();
    let (result, ()) = tokio::join!(verify_gateway(&mut client, &credential), async {
        let mut hello = [0; 33];
        server.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello[0], tls::PROOF_MARKER);
        server.write_all(&[1; 32]).await.unwrap();
        server.flush().await.unwrap();
    });
    assert!(
        matches!(result, Err(Error::Unauthorized)),
        "forged server proof must fail with Unauthorized, got: {result:?}"
    );
}

#[tokio::test]
async fn paired_client_rejects_hybrid_and_classical_only_gateways() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::open(&dir.path().join("auth.json")).unwrap();
    for group in [
        rustls_aws_lc_rs::kx_group::X25519,
        rustls_aws_lc_rs::kx_group::X25519MLKEM768,
    ] {
        let provider = CryptoProvider {
            kx_groups: vec![group],
            ..rustls_aws_lc_rs::default_provider()
        };
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(&identity.config.cert_resolver));
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (client, server) = tokio::io::duplex(4096);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (client_result, server_result) = tokio::join!(
            connect(client, identity.public),
            acceptor.accept(byte_stream(server, None))
        );
        assert!(
            client_result.is_err(),
            "client must reject non-standalone group {:?}",
            group.name()
        );
        assert!(
            server_result.is_err(),
            "server handshake must fail for non-standalone group {:?}",
            group.name()
        );
    }
}

#[test]
fn pq_identity_is_separate_from_legacy_state_and_rejects_the_wrong_key() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("auth.json");
    let old_key = Ed25519KeyPair::generate_pkcs8v1(&SystemRandom::new()).unwrap();
    let legacy = state.with_extension("channel-signing-key");
    std::fs::write(&legacy, old_key.as_ref()).unwrap();
    let identity = Identity::open(&state).unwrap();
    let new_key = state.with_extension("channel-ml-dsa-key");
    assert_eq!(
        std::fs::metadata(&new_key).unwrap().permissions().mode() & 0o077,
        0
    );
    assert_eq!(std::fs::read(&legacy).unwrap(), old_key.as_ref());
    assert_eq!(Identity::open(&state).unwrap().public, identity.public);
    std::fs::write(&new_key, old_key.as_ref()).unwrap();
    assert!(
        Identity::open(&state).is_err(),
        "Ed25519 key in ML-DSA key file must be rejected"
    );
}

#[tokio::test]
async fn encrypted_relay_probe() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::open(&dir.path().join("auth.json")).unwrap();
    let code = identity.credential(&"c".repeat(32));
    let reply = b"private fixture transcript returned by the paired gateway";
    let (client, ingress) = tokio::io::duplex(4096);
    let (upstream, gateway) = tokio::io::duplex(4096);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut ingress = WebSocketStream::from_raw_socket(ingress, Role::Server, None).await;
    let mut upstream = WebSocketStream::from_raw_socket(upstream, Role::Client, None).await;
    let gateway = WebSocketStream::from_raw_socket(gateway, Role::Server, None).await;
    let (mut offered, mut returned) = (Vec::new(), Vec::new());
    let relay = async {
        loop {
            tokio::select! {
                Some(Ok(message)) = ingress.next() => {
                    if let Message::Binary(bytes) = &message { offered.extend_from_slice(bytes); }
                    upstream.send(message).await.unwrap();
                }
                Some(Ok(message)) = upstream.next() => {
                    if let Message::Binary(bytes) = &message { returned.extend_from_slice(bytes); }
                    ingress.send(message).await.unwrap();
                }
                else => break,
            }
        }
    };
    let exchange = async {
        let acceptor = identity.acceptor();
        let (client, gateway) = tokio::join!(
            connect(client, identity.public),
            acceptor.accept(byte_stream(gateway, None))
        );
        let mut client = client.unwrap();
        let mut gateway = gateway.unwrap();
        client.write_all(code.as_bytes()).await.unwrap();
        client.flush().await.unwrap();
        let mut received = vec![0; code.len()];
        gateway.read_exact(&mut received).await.unwrap();
        assert_eq!(received, code.as_bytes());
        gateway.write_all(reply).await.unwrap();
        gateway.flush().await.unwrap();
        let mut received = vec![0; reply.len()];
        client.read_exact(&mut received).await.unwrap();
        assert_eq!(received, reply);
    };
    tokio::select! {
        () = relay => panic!("relay closed before the exchange completed"),
        () = exchange => {}
    }
    for captured in [offered, returned] {
        assert!(!captured.is_empty(), "relay must observe ciphertext bytes");
        for needle in [code.as_bytes(), reply.as_slice()] {
            assert!(
                !captured.windows(needle.len()).any(|bytes| bytes == needle),
                "plaintext leaked into relayed ciphertext"
            );
        }
    }
}

#[tokio::test]
async fn tunnel_distinguishes_peer_close_from_an_unframed_disconnect() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    for framed in [true, false] {
        let (a, b) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let (_client, transport) = tokio::io::duplex(MAX_RECORD);
        if framed {
            peer.close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "private".into(),
            }))
            .await
            .unwrap();
        }
        drop(peer);
        let end = forward(socket, transport).await.unwrap();
        assert_eq!(
            end,
            if framed {
                ("peer_close", Some(1000))
            } else {
                ("missing_close_frame", None)
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn missing_or_stale_pong_closes_the_tunnel() {
    let (a, b) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
    let (_client, transport) = tokio::io::duplex(MAX_RECORD);
    let task = tokio::spawn(forward(socket, transport));

    let Some(Ok(Message::Ping(first))) = peer.next().await else {
        panic!("expected ping")
    };
    peer.send(Message::Pong(first.clone())).await.unwrap();
    let Some(Ok(Message::Ping(second))) = peer.next().await else {
        panic!("expected another ping")
    };
    assert_ne!(first, second);
    peer.send(Message::Pong(first)).await.unwrap();
    assert_eq!(task.await.unwrap().unwrap(), ("pong_timeout", None));
}

#[tokio::test]
async fn peer_ping_is_answered_on_an_idle_tunnel() {
    let (a, b) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
    let (_client, transport) = tokio::io::duplex(MAX_RECORD);
    let task = tokio::spawn(forward(socket, transport));

    let payload = Bytes::from_static(b"keepalive");
    peer.send(Message::Ping(payload.clone())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(2), peer.next())
        .await
        .expect("idle tunnel must flush pong promptly");
    assert_eq!(reply.unwrap().unwrap(), Message::Pong(payload));
    task.abort();
}

#[tokio::test]
async fn readiness_requires_a_normal_close_before_any_tls_bytes() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    for (data, code, expected) in [
        (false, Some(CloseCode::Normal), true),
        (true, Some(CloseCode::Normal), false),
        (false, Some(CloseCode::Away), false),
        (false, Some(CloseCode::Protocol), false),
        (false, None, false),
    ] {
        let (a, b) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        if data {
            peer.send(Message::Binary(Bytes::from_static(&[22])))
                .await
                .unwrap();
        }
        peer.close(code.map(|code| CloseFrame {
            code,
            reason: "".into(),
        }))
        .await
        .unwrap();
        assert_eq!(finish_probe(socket).await.is_ok(), expected);
    }
    let (a, b) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
    drop(b);
    assert!(finish_probe(socket).await.is_err());
}
