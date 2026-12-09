use super::*;
use crate::wire::{
    HookKind, HookSelector, HookSource, RoutineAction, RoutineBinding, RoutineDefinition,
    RoutineDestination,
};
use mobius::SessionId;
use std::net::SocketAddr;

#[tokio::test]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the flagged value moves into the gateway task; the lint misses that move"
)]
async fn queued_client_requests_do_not_starve_gateway_broadcasts() {
    let root = tempfile::tempdir().unwrap();
    let (server, grant) = configured_test_server(root.path().join("state")).await;
    let identity = server.auth.pair(&grant.code, "busy client").unwrap();
    let connection = ConnectionContext {
        shared: connection_shared(&server, 1),
        desktop_transport: false,
        local: true,
        admission: ConnectionAdmission::new(1, 1).admit().await,
        access_lease: None,
    };
    let (client, stream) = tokio::io::duplex(1024 * 1024);
    let (reader, mut writer) = tokio::io::split(client);
    let mut reader = FrameReader::new(reader);
    write_frame(
        &mut writer,
        &ClientFrame::new(ClientMessage::Authenticate {
            token: identity.token,
            client: PRESENT_CLIENT,
            catalog: Default::default(),
        }),
    )
    .await
    .unwrap();
    let mut serving = Box::pin(serve_connection(
        stream,
        connection,
        Instant::now()
            + Duration::from_secs(ConnectionPolicy::default().authentication_timeout_seconds),
    ));
    tokio::select! {
        result = &mut serving => panic!("connection stopped: {result:?}"),
        () = async {
            while !matches!(read_frame::<ServerFrame>(&mut reader).await.unwrap().unwrap().message, ServerMessage::Ready { .. }) {}
        } => {}
    }
    // Pause connection polling so both directions are ready before testing fairness.
    for id in 0..128 {
        write_frame(
            &mut writer,
            &ClientFrame::new(ClientMessage::SetNotifications {
                request_id: id.to_string().into(),
                disabled: BTreeSet::new(),
            }),
        )
        .await
        .unwrap();
    }
    server
        .host
        .create_bot(
            crate::wire::HarnessKind::Mobius,
            "Fairness",
            "Transport test",
        )
        .await
        .unwrap();
    tokio::select! {
        result = &mut serving => panic!("connection stopped: {result:?}"),
        () = async {
            let mut responses = 0;
            loop {
                match read_frame::<ServerFrame>(&mut reader).await.unwrap().unwrap().message {
                    ServerMessage::Bots { .. } => break,
                    ServerMessage::Accepted { .. } => responses += 1,
                    _ => {}
                }
                assert!(responses < 128, "input drained before an already-ready broadcast");
            }
        } => {}
    }
    drop(serving);
    server.host.shutdown().await;
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the flagged value moves into the gateway task; the lint misses that move"
)]
async fn non_reading_client_releases_its_authenticated_connection_slot() {
    let root = tempfile::tempdir().unwrap();
    let (server, grant) = configured_test_server(root.path().join("state")).await;
    let identity = server.auth.pair(&grant.code, "stalled").unwrap();
    let admission = ConnectionAdmission::new(1, 1);
    let connection = ConnectionContext {
        shared: connection_shared(&server, 1),
        desktop_transport: false,
        local: true,
        admission: admission.admit().await,
        access_lease: None,
    };
    let (mut client, stream) = tokio::io::duplex(64);
    let serving = tokio::spawn(serve_connection(
        stream,
        connection,
        Instant::now()
            + Duration::from_secs(ConnectionPolicy::default().authentication_timeout_seconds),
    ));
    write_frame(
        &mut client,
        &ClientFrame::new(ClientMessage::Authenticate {
            token: identity.token,
            client: PRESENT_CLIENT,
            catalog: Default::default(),
        }),
    )
    .await
    .unwrap();
    let error = serving
        .await
        .unwrap()
        .expect_err("stalled write closes the connection");
    assert!(matches!(error, Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut));
    assert!(admission.admit().await.promote().is_some());
    server.host.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn access_lease_stops_the_server_and_closes_existing_clients() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (mut server, grant) = GatewayServer::bootstrap(
        root.path().join("state"),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .await
    .expect("bootstrap gateway");
    let listen = server.listen_addr();
    server.access_lease = Some(AccessLease {
        expires_at: SystemTime::now() + Duration::from_secs(30),
        deadline: Instant::now() + Duration::from_secs(30),
    });
    let serving = tokio::spawn(server.serve_until(std::future::pending()));
    let endpoint = format!("tcp://{listen}")
        .parse::<Endpoint>()
        .expect("endpoint");
    let (client, _) = GatewayClient::pair(&endpoint, grant.code, "lease test", REMOTE_VIEWER)
        .await
        .expect("pair client");
    let (_, mut events) = client.into_parts();
    wait_gateway_ready(&mut events).await;

    tokio::time::advance(Duration::from_secs(30)).await;
    // Completion drops the owned listener; reconnecting can hit another test's reused port.
    serving
        .await
        .expect("gateway task")
        .expect("lease shutdown");
    assert!(events.next().await.expect("client disconnect").is_none());
}

#[test]
fn websocket_upgrade_rejects_browser_origins_and_waits_for_the_tunnel_hostname() {
    let browser = Request::builder()
        .uri("/")
        .header(ORIGIN, "https://attacker.example")
        .body(())
        .expect("request");
    let rejection = WebSocketUpgradePolicy {
        expected_host: None,
    }
    .on_request(&browser, Response::new(()))
    .expect_err("Origin header must fail");
    assert_eq!(rejection.status(), StatusCode::FORBIDDEN);

    let request = Request::builder()
        .uri("/")
        .header(HOST, "bright-river.trycloudflare.com")
        .header(SEC_WEBSOCKET_PROTOCOL, crate::channel::SUBPROTOCOL)
        .body(())
        .expect("request");
    let hostname = std::sync::OnceLock::new();

    let rejection = WebSocketUpgradePolicy {
        expected_host: Some(&hostname),
    }
    .on_request(&request, Response::new(()))
    .expect_err("an upgrade before the tunnel has a hostname must fail");
    assert_eq!(rejection.status(), StatusCode::FORBIDDEN);

    hostname
        .set("bright-river.trycloudflare.com".to_owned())
        .expect("hostname");
    WebSocketUpgradePolicy {
        expected_host: Some(&hostname),
    }
    .on_request(&request, Response::new(()))
    .expect("the tunnel hostname is accepted once assigned");
}

#[tokio::test]
async fn websocket_preserves_a_pipelined_bulk_frame_across_authentication() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let root = tempfile::tempdir().expect("temporary directory");
    let (server, grant) = GatewayServer::bootstrap(
        root.path().join("state"),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .await
    .expect("bootstrap gateway");
    let listen = server.listen_addr();
    let gateway = RunningGateway::start(server).await;
    let mut request = format!("ws://{listen}").into_client_request().unwrap();
    request.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        crate::channel::SUBPROTOCOL.parse().unwrap(),
    );
    let (websocket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let mut transport = crate::channel::connect(
        websocket,
        crate::channel::credential_key(&grant.code).unwrap(),
    )
    .await
    .unwrap();
    crate::channel::verify_gateway(&mut transport, &grant.code)
        .await
        .unwrap();
    let mut pairing = Vec::new();
    write_frame(
        &mut pairing,
        &ClientFrame::new(ClientMessage::Pair {
            code: String::new(),
            client_label: "WebSocket test".into(),
            client: REMOTE_VIEWER,
        }),
    )
    .await
    .unwrap();
    let request_id = "post-auth-list";
    let mut post_auth = Vec::new();
    write_frame(
        &mut post_auth,
        &ClientFrame::new(ClientMessage::UploadSessionFileChunk {
            request_id: request_id.into(),
            session_id: SessionId::new("missing-session").unwrap(),
            upload_id: "missing-upload".into(),
            offset: 0,
            data: vec![0; MAX_PRE_AUTH_FRAME_BYTES],
        }),
    )
    .await
    .unwrap();
    assert!(post_auth.len() > MAX_PRE_AUTH_FRAME_BYTES);
    pairing.extend(post_auth);
    transport.write_all(&pairing).await.unwrap();
    transport.flush().await.unwrap();
    let mut reader = FrameReader::new(transport);
    let paired = read_frame::<ServerFrame>(&mut reader)
        .await
        .unwrap()
        .unwrap();
    let authenticated = read_frame::<ServerFrame>(&mut reader)
        .await
        .unwrap()
        .unwrap();
    let ready = read_frame::<ServerFrame>(&mut reader)
        .await
        .unwrap()
        .unwrap();
    let rejection = read_frame::<ServerFrame>(&mut reader)
        .await
        .unwrap()
        .unwrap();

    assert!(matches!(
        (
            paired.message,
            authenticated.message,
            ready.message,
            rejection.message
        ),
        (
            ServerMessage::Paired { .. },
            ServerMessage::Authenticated,
            ServerMessage::Ready { .. },
            ServerMessage::Rejected { request_id: actual, .. }
        ) if actual.as_ref() == request_id
    ));
    drop(reader);
    gateway.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn websocket_upgrade_and_authentication_share_one_deadline() {
    let root = tempfile::tempdir().expect("temporary directory");
    let (server, _) = GatewayServer::bootstrap(
        root.path().join("state"),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
    )
    .await
    .expect("bootstrap gateway");
    let listen = server.listen_addr();
    let shared = connection_shared(&server, ConnectionPolicy::default().total());
    let GatewayServer { listener, .. } = server;
    let admission = ConnectionAdmission::new(1, 1).admit().await;
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept connection");
        let auth_deadline = Instant::now()
            + Duration::from_secs(ConnectionPolicy::default().authentication_timeout_seconds);
        accepted_tx.send(()).expect("report accepted connection");
        serve_plaintext_connection(
            stream,
            ConnectionContext {
                shared,
                desktop_transport: false,
                local: true,
                admission,
                access_lease: None,
            },
            PlaintextHandshake {
                verify_websocket_host: false,
                auth_deadline,
            },
        )
        .await
    });
    let mut stream = TcpStream::connect(listen).await.expect("connect gateway");
    accepted_rx.await.expect("connection accepted");

    tokio::time::advance(Duration::from_secs(2)).await;
    stream.write_all(b"G").await.expect("start upgrade");
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    stream
        .write_all(
            format!(
                "ET / HTTP/1.1\r\nHost: {listen}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mobius-wire-3-pq\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("finish upgrade");
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        let read = stream.read(&mut byte).await.expect("read upgrade response");
        assert_eq!(read, 1, "upgrade response ended early");
        response.push(byte[0]);
    }
    assert!(response.starts_with(b"HTTP/1.1 101"));
    let mut websocket = WebSocketStream::from_raw_socket(stream, Role::Client, None).await;

    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    let closed = tokio::time::timeout(Duration::from_secs(1), websocket.next())
        .await
        .expect("authentication deadline must close the socket");

    assert!(matches!(
        closed,
        None | Some(Ok(Message::Close(_)) | Err(_))
    ));
    assert!(matches!(
        serving.await.expect("gateway task"),
        Err(Error::Unauthorized)
    ));
}

#[test]
fn only_presence_connections_count_and_announce_the_client() {
    let root = tempfile::tempdir().expect("temporary directory");
    let bots = Arc::new(BotStore::open(root.path()).expect("Bots"));
    bots.create_bot(
        "fixture",
        "Fixture",
        crate::wire::AgentComposition::default().into(),
    )
    .expect("Bot");
    let connections = Arc::new(ClientConnections::default());
    let identity = |id: &str| crate::auth::ClientIdentity {
        id: id.into(),
        label: id.into(),
    };

    let tool = connections
        .register("tool".into(), false, Arc::clone(&bots))
        .expect("register tool");
    assert_eq!(connections.presence_count().expect("count"), 0);
    assert!(
        bots.storage
            .unpublished_events(10)
            .expect("events")
            .is_empty()
    );

    let app = connections
        .register("app".into(), true, Arc::clone(&bots))
        .expect("register app");
    assert_eq!(connections.presence_count().expect("count"), 1);
    let clients = connections
        .snapshot(vec![identity("tool"), identity("app")])
        .expect("snapshot");
    assert_eq!(clients[0].connections, 0);
    assert_eq!(clients[1].connections, 1);
    let events = bots.storage.unpublished_events(10).expect("events");
    assert!(matches!(
        &events[..],
        [crate::wire::HookEvent { data: crate::wire::HookData::ClientConnected { client_id }, .. }]
            if &**client_id == "app"
    ));
    drop((tool, app));
}

/// Generate the headers as a sender would, independently of the gateway's verifier.
fn watch_headers(source: &str, secret: &str, event: &str, body: &str) -> String {
    use aws_lc_rs::hmac;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use chrono::Utc;
    use std::fmt::Write as _;

    match source {
        "github" => {
            let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
            let mut hash = String::with_capacity(64);
            for byte in hmac::sign(&key, body.as_bytes()).as_ref() {
                write!(hash, "{byte:02x}").unwrap();
            }
            format!(
                "X-GitHub-Event: {event}\r\nX-GitHub-Delivery: delivery\r\nX-Hub-Signature-256: sha256={hash}"
            )
        }
        "agentmail" => {
            let key = STANDARD
                .decode(secret.strip_prefix("whsec_").unwrap())
                .unwrap();
            let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
            let timestamp = Utc::now().timestamp();
            let hash = hmac::sign(&key, format!("delivery.{timestamp}.{body}").as_bytes());
            let hash = STANDARD.encode(hash.as_ref());
            format!("svix-id: delivery\r\nsvix-timestamp: {timestamp}\r\nsvix-signature: v1,{hash}")
        }
        "custom" => format!("Authorization: Bearer {secret}\r\nIdempotency-Key: delivery"),
        _ => panic!("unexpected external source: {source}"),
    }
}

async fn post_watch(ingress: SocketAddr, path: &str, headers: &str, body: &str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut http = TcpStream::connect(ingress).await.expect("connect ingress");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: ingress.internal\r\n{headers}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    http.write_all(request.as_bytes())
        .await
        .expect("write hook");
    let mut reply = String::new();
    http.read_to_string(&mut reply).await.expect("read reply");
    reply
}

async fn assert_watch_sample(events: &mut GatewayEvents, setup: &str, event: &str, matched: bool) {
    loop {
        if let ServerMessage::WatchSampleReceived { sample } = next_gateway_message(events).await {
            assert_eq!(sample.setup_id, setup);
            assert_eq!(sample.event_name, event);
            assert_eq!(sample.matched, matched);
            assert!(
                sample.preview.contains("Ingress check"),
                "inspector should show sender data"
            );
            let preview: serde_json::Value = serde_json::from_str(&sample.preview).unwrap();
            assert!(
                preview.as_object().unwrap().keys().is_sorted(),
                "the preview preserves canonical key order even for an ignored event"
            );
            return;
        }
    }
}

#[tokio::test]
async fn paired_watch_setup_receives_each_source_before_arming() {
    use chrono::Utc;
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ingress = reservation.local_addr().unwrap();
    let (server, grant) = configured_test_server_with(root.path().join("state"), |config| {
        config.runtime.ingress = Some(ingress);
    })
    .await;
    drop(reservation);
    let endpoint = format!("tcp://{}", server.listen_addr()).parse().unwrap();
    let operator = server
        .auth
        .provision_local_client()
        .expect("local operator credential");
    let bots = Arc::clone(&server.bots);
    let gateway = RunningGateway::start(server).await;
    let (client, _) = GatewayClient::pair(&endpoint, grant.code, "watch editor", PRESENT_CLIENT)
        .await
        .unwrap();
    let (sender, mut events) = client.into_parts();
    let presets = wait_gateway_ready(&mut events).await.watch_presets;
    assert_eq!(
        presets
            .iter()
            .map(|preset| preset.id.as_str())
            .collect::<Vec<_>>(),
        ["github", "agentmail", "custom", "local"]
    );
    let operator = GatewayClient::connect(&endpoint, &operator.token, PRESENT_CLIENT)
        .await
        .unwrap();
    let (operator, mut operator_events) = operator.into_parts();
    wait_gateway_ready(&mut operator_events).await;
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (_session_id, bot_id) = create_bot_chat(&sender, &mut events, &workspace).await;

    for (source, name) in [
        ("github", "issues"),
        ("agentmail", "message.received"),
        ("custom", "build.finished"),
        ("local", "script.finished"),
    ] {
        sender
            .send(ClientMessage::PrepareWatch {
                request_id: "prepare".into(),
                bot_id: Arc::clone(&bot_id),
                name: name.into(),
            })
            .await
            .unwrap();
        let (setup_id, path) = loop {
            if let ServerMessage::WatchPrepared { setup_id, path, .. } =
                next_gateway_message(&mut events).await
            {
                break (setup_id, path);
            }
        };
        assert!(
            bots.storage
                .receiver(&setup_id, Utc::now().timestamp())
                .unwrap()
                .is_none(),
            "preparing a draft must not enable HTTP"
        );
        if source == "local" {
            let emit = |request_id: &str| ClientMessage::EmitHook {
                request_id: request_id.into(),
                receiver: Some(setup_id.to_string()),
                delivery_key: Some("delivery".into()),
                bot_id: Arc::clone(&bot_id),
                name: name.into(),
                data: json!({"conclusion":"Ingress check"}),
            };
            operator.send(emit("draft")).await.unwrap();
            assert_watch_sample(&mut events, &setup_id, name, true).await;
            sender
                .send(ClientMessage::CreateRoutine {
                    request_id: "save-local".into(),
                    bot_id: Arc::clone(&bot_id),
                    watch_setup_id: Some(Arc::clone(&setup_id)),
                    definition: local_watch_definition(&workspace, &bot_id, name),
                })
                .await
                .unwrap();
            loop {
                match next_gateway_message(&mut events).await {
                    ServerMessage::RoutineCreated { routine, .. } => {
                        assert_eq!(routine.id, setup_id);
                        break;
                    }
                    ServerMessage::Rejected { code, message, .. } => panic!("{code}: {message}"),
                    _ => {}
                }
            }
            assert!(!bots.storage.watch_history(&setup_id).unwrap().connected);
            // A retry of the draft delivery exercises the saved binding without starting a turn.
            operator.send(emit("saved")).await.unwrap();
            loop {
                if matches!(next_gateway_message(&mut operator_events).await,
                    ServerMessage::Accepted { request_id } if request_id.as_ref() == "saved")
                {
                    break;
                }
            }
            let history = bots.storage.watch_history(&setup_id).unwrap();
            assert!(!history.connected);
            assert_eq!(history.deliveries[0].status, "duplicate");
            sender
                .send(ClientMessage::ConnectWatch {
                    request_id: "enable-https".into(),
                    routine_id: Arc::clone(&setup_id),
                    secret: None,
                })
                .await
                .unwrap();
            let secret = loop {
                if let ServerMessage::WatchConnected {
                    routine_id, secret, ..
                } = next_gateway_message(&mut events).await
                {
                    assert_eq!(routine_id, setup_id);
                    break secret;
                }
            };
            assert!(bots.storage.watch_history(&setup_id).unwrap().connected);
            let headers = format!("Authorization: Bearer {secret}\r\nIdempotency-Key: delivery");
            let reply = post_watch(
                ingress,
                &path,
                &headers,
                r#"{"conclusion":"Ingress check"}"#,
            )
            .await;
            assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
            continue;
        }

        let mut config = presets
            .iter()
            .find(|preset| preset.id == source)
            .expect("advertised source")
            .config
            .clone()
            .expect("HTTP receiver");
        config.events = vec![name.into()];
        let supplied = (source == "agentmail").then(|| "whsec_dGVzdC1zZWNyZXQ=".to_owned());
        sender
            .send(ClientMessage::ConfigureWatch {
                request_id: "configure".into(),
                setup_id: Arc::clone(&setup_id),
                config: Box::new(config),
                secret: supplied.clone(),
            })
            .await
            .unwrap();
        let secret = loop {
            if let ServerMessage::WatchConnected {
                routine_id, secret, ..
            } = next_gateway_message(&mut events).await
            {
                assert_eq!(routine_id, setup_id);
                break secret;
            }
        };
        if let Some(supplied) = supplied {
            assert_eq!(secret, supplied);
        }
        let payload = |event: &str| {
            match source {
                "github" => json!({"action":"opened","issue":{"title":"Ingress check"}}),
                "agentmail" => json!({"event_type":event,"message":{"subject":"Ingress check"}}),
                "custom" => json!({"type":event,"result":"Ingress check"}),
                _ => unreachable!(),
            }
            .to_string()
        };
        let ignored = payload("ignored");
        let headers = watch_headers(source, &secret, "ignored", &ignored);
        let reply = post_watch(ingress, &path, &headers, &ignored).await;
        assert!(
            reply.ends_with(r#"{"ignored":true}"#),
            "{source} filter: {reply}"
        );
        assert_watch_sample(&mut events, &setup_id, "ignored", false).await;
        assert_eq!(
            bots.storage
                .watch_setup_status(&setup_id, Utc::now().timestamp())
                .unwrap(),
            None,
            "{source} filtered sample must not confirm a match"
        );

        let data = payload(name);
        let headers = watch_headers(source, &secret, name, &data);
        for _ in 0..2 {
            let reply = post_watch(ingress, &path, &headers, &data).await;
            assert!(reply.starts_with("HTTP/1.1 200"), "{source} retry: {reply}");
        }
        assert_watch_sample(&mut events, &setup_id, name, true).await;
        let changed = data.replace("Ingress check", "Changed content");
        let headers = watch_headers(source, &secret, name, &changed);
        let reply = post_watch(ingress, &path, &headers, &changed).await;
        assert!(
            reply.starts_with("HTTP/1.1 409"),
            "{source} reused delivery ID: {reply}"
        );
    }
    assert!(
        bots.storage
            .pending_actions(Utc::now().timestamp(), 1)
            .unwrap()
            .is_empty(),
        "draft samples must not start a Bot turn"
    );
    gateway.shutdown().await;
}

fn local_watch_definition(workspace: &Path, bot_id: &Arc<str>, name: &str) -> RoutineDefinition {
    RoutineDefinition {
        answer_in: RoutineDestination::Bot,
        workspace: workspace.to_owned(),
        instructions: "Report the script outcome".into(),
        bindings: vec![RoutineBinding {
            id: "script".into(),
            on: HookSelector::Event {
                source: HookSource::Bot {
                    bot_id: Arc::clone(bot_id),
                },
                kind: HookKind::CustomReceived,
                custom_name: Some(name.into()),
                routine_outcome: None,
                session_outcome: None,
            },
            action: RoutineAction::Start,
        }],
        completion_policy: None,
    }
}

#[tokio::test]
async fn local_only_watch_setup_omits_external_sources() {
    let root = tempfile::tempdir().unwrap();
    let (server, grant) = configured_test_server(root.path().join("state")).await;
    let endpoint = format!("tcp://{}", server.listen_addr()).parse().unwrap();
    let gateway = RunningGateway::start(server).await;
    let (client, _) = GatewayClient::pair(&endpoint, grant.code, "watch editor", PRESENT_CLIENT)
        .await
        .unwrap();
    let (_sender, mut events) = client.into_parts();
    let ready = wait_gateway_ready(&mut events).await;
    let [local] = ready.watch_presets.as_ref() else {
        panic!("a local-only gateway must advertise exactly the local script");
    };
    assert_eq!(local.id, "local");
    assert!(local.config.is_none());
    assert_eq!(ready.automation_recipes.len(), 2);
    assert!(ready.automation_recipes[0].available);
    assert_eq!(&*ready.automation_recipes[1].id, "bot_email");
    assert!(!ready.automation_recipes[1].available);
    gateway.shutdown().await;
}

#[tokio::test]
async fn hybrid_webhook_port_never_accepts_a_valid_gateway_proof() {
    use crate::tests::{authority, localhost_cert, pem};
    use rcgen::PKCS_ML_DSA_65 as PQ;
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let dir = tempfile::tempdir().unwrap();
    let ca = authority(&PQ, "gateway");
    let (leaf, key) = localhost_cert(&ca, &PQ);
    let gateway = TlsConfig {
        certificate: dir.path().join("gateway.pem"),
        private_key: dir.path().join("gateway.key"),
    };
    std::fs::write(
        &gateway.certificate,
        pem("CERTIFICATE", &leaf) + &pem("CERTIFICATE", &ca.0),
    )
    .unwrap();
    std::fs::write(&gateway.private_key, pem("PRIVATE KEY", &key)).unwrap();
    let (server, grant) = configured_test_server_with(dir.path().join("state"), |config| {
        config.tls = Some(gateway);
    })
    .await;
    let addr = server.listener.local_addr().unwrap();
    let (done, stop) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve_until(async {
        drop(stop.await);
    }));
    let provider = rustls::crypto::CryptoProvider {
        kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768],
        ..rustls::crypto::CryptoProvider::clone(&mobius::protocol::tls::PROVIDER)
    };
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.0).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"http/1.1".to_vec()];
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client))
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        tls.get_ref()
            .1
            .negotiated_key_exchange_group()
            .unwrap()
            .name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    let exporter = crate::channel::tls::exporter(tls.get_ref().1).unwrap();
    let digest = crate::auth::credential_digest(&grant.code).unwrap();
    let proof = crate::channel::tls::proof(&digest, b"client", &exporter);
    tls.write_all(&[crate::channel::tls::PROOF_MARKER])
        .await
        .unwrap();
    tls.write_all(&proof).await.unwrap();
    tls.write_all(b"\r\n\r\n").await.unwrap();
    tls.flush().await.unwrap();
    let mut reply = [0; 12];
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tls.read_exact(&mut reply),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&reply, b"HTTP/1.1 400");
    done.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn bot_email_recipe_advertises_on_https_watch_and_deduplicates_signed_agentmail_retries() {
    let root = tempfile::tempdir().unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ingress = reservation.local_addr().unwrap();
    let (server, grant) = configured_test_server_with(root.path().join("state"), |config| {
        config.runtime.ingress = Some(ingress);
    })
    .await;
    drop(reservation);
    let endpoint = format!("tcp://{}", server.listen_addr()).parse().unwrap();
    let bots = Arc::clone(&server.bots);
    let gateway = RunningGateway::start(server).await;
    let (client, _) = GatewayClient::pair(&endpoint, grant.code, "email recipe", PRESENT_CLIENT)
        .await
        .unwrap();
    let (sender, mut events) = client.into_parts();
    let ready = wait_gateway_ready(&mut events).await;
    assert_eq!(ready.automation_recipes.len(), 2);
    assert!(
        ready
            .automation_recipes
            .iter()
            .all(|recipe| recipe.available),
        "both pilot recipes must be available when HTTPS watch ingress is enabled"
    );

    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (_session_id, bot_id) = create_bot_chat(&sender, &mut events, &workspace).await;

    // Prepare + configure first AgentMail watch setup and create the bot_email routine.
    sender
        .send(ClientMessage::PrepareWatch {
            request_id: "prep-1".into(),
            bot_id: Arc::clone(&bot_id),
            name: "message.received".into(),
        })
        .await
        .unwrap();
    let (setup_id, path) = loop {
        if let ServerMessage::WatchPrepared { setup_id, path, .. } =
            next_gateway_message(&mut events).await
        {
            break (setup_id, path);
        }
    };
    let mut config = ready
        .watch_presets
        .iter()
        .find(|preset| preset.id == "agentmail")
        .expect("agentmail preset")
        .config
        .clone()
        .expect("agentmail config");
    config.events = vec!["message.received".into()];
    let secret = "whsec_dGVzdC1zZWNyZXQ=".to_owned();
    sender
        .send(ClientMessage::ConfigureWatch {
            request_id: "cfg-1".into(),
            setup_id: Arc::clone(&setup_id),
            config: Box::new(config.clone()),
            secret: Some(secret.clone()),
        })
        .await
        .unwrap();
    loop {
        if matches!(
            next_gateway_message(&mut events).await,
            ServerMessage::WatchConnected { .. }
        ) {
            break;
        }
    }

    let definition = crate::wire::RoutineDefinition {
        answer_in: crate::wire::RoutineDestination::Run,
        workspace: workspace.clone(),
        instructions: "Triage incoming email.".into(),
        bindings: vec![crate::wire::RoutineBinding {
            id: "watch-email".into(),
            on: crate::wire::HookSelector::Event {
                source: crate::wire::HookSource::Bot {
                    bot_id: Arc::clone(&bot_id),
                },
                kind: crate::wire::HookKind::CustomReceived,
                routine_outcome: None,
                session_outcome: None,
                custom_name: Some("message.received".into()),
            },
            action: crate::wire::RoutineAction::Start,
        }],
        completion_policy: Some(crate::wire::RoutineCompletionPolicy::NotifyPersistentChat {
            recipe: Some("bot_email".into()),
        }),
    };

    sender
        .send(ClientMessage::CreateRoutine {
            request_id: "create-email-1".into(),
            bot_id: Arc::clone(&bot_id),
            definition: definition.clone(),
            watch_setup_id: Some(Arc::clone(&setup_id)),
        })
        .await
        .unwrap();
    let first_routine = loop {
        if let ServerMessage::RoutineCreated { routine, .. } =
            next_gateway_message(&mut events).await
        {
            break routine;
        }
    };

    // Second creation for the same (bot_id, bot_email) with a fresh watch setup must converge
    // to the existing routine and discard the unused second setup.
    sender
        .send(ClientMessage::PrepareWatch {
            request_id: "prep-2".into(),
            bot_id: Arc::clone(&bot_id),
            name: "message.received".into(),
        })
        .await
        .unwrap();
    let (second_setup_id, _) = loop {
        if let ServerMessage::WatchPrepared { setup_id, path, .. } =
            next_gateway_message(&mut events).await
        {
            break (setup_id, path);
        }
    };
    sender
        .send(ClientMessage::CreateRoutine {
            request_id: "create-email-2".into(),
            bot_id: Arc::clone(&bot_id),
            definition,
            watch_setup_id: Some(Arc::clone(&second_setup_id)),
        })
        .await
        .unwrap();
    let second_routine = loop {
        if let ServerMessage::RoutineCreated { routine, .. } =
            next_gateway_message(&mut events).await
        {
            break routine;
        }
    };
    assert_eq!(first_routine.id, second_routine.id);
    assert!(
        bots.storage
            .watch_setup_status(&second_setup_id, Utc::now().timestamp())
            .is_err(),
        "unused watch setup must be discarded on single-instance convergence"
    );

    // Send signed AgentMail webhook twice with the same svix-id -> deduplicated at ingress.
    let body = serde_json::json!({
        "event_type": "message.received",
        "message": { "id": "msg-1", "from": "alice@example.com", "subject": "Action required" }
    })
    .to_string();
    let headers = watch_headers("agentmail", &secret, "message.received", &body);
    for _ in 0..2 {
        let reply = post_watch(ingress, &path, &headers, &body).await;
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "agentmail reply: {reply}"
        );
    }
    let pending = bots
        .storage
        .pending_actions(Utc::now().timestamp(), 10)
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "duplicate signed Svix delivery must queue at most one routine start action"
    );
    gateway.shutdown().await;
}
