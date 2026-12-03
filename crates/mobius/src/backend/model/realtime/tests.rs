use super::*;
use crate::BoxFuture;
use crate::backend::model::authorization::ResolvedAuthorization;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

const SDP: &str = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";

fn request(api: VoiceApi) -> RealtimeVoiceRequest {
    let model = match api {
        VoiceApi::OpenAi => &OPENAI_MODELS[0],
        VoiceApi::Codex => &CODEX_MODELS[0],
    };
    RealtimeVoiceRequest {
        session_id: crate::SessionId::new("session-1").expect("session"),
        model: model.id.as_str().into(),
        voice: model.variants[0].id.as_str().into(),
        offer_sdp: SDP.into(),
        instructions: "Delegate requested work to the workspace.".into(),
    }
}

#[derive(Default)]
struct Auth(AtomicBool);

impl OpenAiAuthorization for Auth {
    fn authorize_http<'a>(
        &'a self,
        streaming: bool,
        session: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        assert!(!streaming);
        assert_eq!(session, Some("session-1"));
        Box::pin(async move {
            Ok(ResolvedAuthorization {
                token: if self.0.load(Ordering::SeqCst) {
                    "renewed"
                } else {
                    "secret"
                }
                .into(),
                headers: vec![("chatgpt-account-id", "account-1".into())],
            })
        })
    }
    fn authorize_websocket<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ResolvedAuthorization<'a>>> {
        panic!("voice must use call-create authorization, without Responses socket headers")
    }
    fn recover_unauthorized<'a>(&'a self, rejected: &'a str) -> BoxFuture<'a, Result<bool>> {
        assert_eq!(rejected, "secret");
        self.0.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(true) })
    }
}

async fn transport(api: VoiceApi) -> (Arc<RealtimeTransport>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    if api == VoiceApi::OpenAi {
        let base = format!("http://{}/api/native/v1/", listener.local_addr().unwrap());
        return (
            Arc::new(
                RealtimeTransport::new_openai(
                    &BaseUrl::new(base.as_str()).unwrap(),
                    Arc::new(Auth::default()),
                    crate::backend::model::ModelTransportSettings::default(),
                )
                .unwrap(),
            ),
            listener,
        );
    }
    let base = format!("http://{}/v1/realtime", listener.local_addr().unwrap());
    let mut calls_url = Url::parse(&format!("{base}/calls")).unwrap();
    calls_url.set_query(Some("intent=quicksilver&architecture=avas"));
    (
        Arc::new(RealtimeTransport {
            api,
            platform_live: false,
            client: crate::backend::model::provider::http_client_builder()
                .unwrap()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            auth: Arc::new(Auth::default()),
            calls_url,
            api_url: Url::parse(&base.replace("/realtime", "/live")).unwrap(),
            settings: crate::backend::model::ModelTransportSettings::default(),
        }),
        listener,
    )
}

struct InspectUpgrade(VoiceApi);

impl tokio_tungstenite::tungstenite::handshake::server::Callback for InspectUpgrade {
    fn on_request(
        self,
        request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> std::result::Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        assert_eq!(request.headers()["authorization"], "Bearer secret");
        assert_eq!(request.headers()["chatgpt-account-id"], "account-1");
        assert!(!request.headers().contains_key("openai-beta"));
        if self.0 == VoiceApi::Codex {
            assert_eq!(request.uri().path(), "/v1/live/rtc_test");
            assert_eq!(request.uri().query(), None);
            assert_eq!(request.headers()["openai-alpha"], "quicksilver=v2");
            assert_eq!(request.headers()["x-session-id"], "session-1");
        } else {
            assert_eq!(
                request.uri().path(),
                "/api/native/v1/live/sessions/live_test/attach"
            );
            assert_eq!(request.uri().query(), None);
            assert!(!request.headers().contains_key("openai-alpha"));
        }
        Ok(response)
    }
}

async fn read_request(socket: &mut TcpStream) -> (String, String) {
    let request = crate::backend::model::test_support::read_http_request(socket).await;
    let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP request");
    (
        format!("{}\r\n\r\n", headers.to_lowercase()),
        body.to_owned(),
    )
}

async fn accept_hangup(listener: &TcpListener, expected: &str) {
    let (mut http, _) = listener.accept().await.unwrap();
    let (headers, body) = read_request(&mut http).await;
    assert!(headers.starts_with(expected));
    assert!(headers.contains("authorization: bearer secret\r\n"));
    assert!(body.is_empty());
    respond(&mut http, "200 OK", "", "").await;
}

async fn respond(socket: &mut TcpStream, status: &str, extra: &str, body: &str) {
    socket
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

fn live_answer(id: &str, sdp: &str) -> String {
    json!({"session":{"id":id},"transport":{"type":"webrtc","sdp":sdp}}).to_string()
}

fn delegation(api: VoiceApi, id: &str) -> Value {
    match api {
        VoiceApi::OpenAi => {
            json!({"type":"session.delegation.created","offset_ms":1000,"delegation":{"id":id,"type":"delegation","target":"client"}})
        }
        VoiceApi::Codex => {
            json!({"type":"delegation.created","item":{"id":id,"type":"delegation","target":"client","content":[{"type":"input_text","text":"Fix the actual bug, please."}]}})
        }
    }
}

#[tokio::test]
async fn live_and_codex_wire_contracts_delegate_once_reply_and_close() {
    for api in [VoiceApi::OpenAi, VoiceApi::Codex] {
        let (transport, listener) = transport(api).await;
        let reply_text = format!("x{}", "🗣".repeat(300));
        let expected_reply = reply_text.clone();
        let server = tokio::spawn(async move {
            let (mut http, _) = listener.accept().await.unwrap();
            let (headers, body) = read_request(&mut http).await;
            assert!(headers.contains("authorization: bearer secret\r\n"));
            assert!(headers.contains("content-type: application/json\r\n"));
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["session"]["delegation"]["type"], "client");
            assert!(body["session"].get("tools").is_none());
            if api == VoiceApi::Codex {
                assert!(
                    headers.starts_with(
                        "post /v1/realtime/calls?intent=quicksilver&architecture=avas "
                    )
                );
                assert_eq!(body["sdp"], SDP);
                assert_eq!(body["session"]["model"], "gpt-live-1-codex");
                assert!(body["session"].get("wake_policy").is_none());
                assert!(body["session"].get("idle_timeout_s").is_none());
                assert_eq!(body["session"]["audio"]["output"]["voice"], "maple");
                respond(
                    &mut http,
                    "201 Created",
                    "Location: /v1/realtime/calls/rtc_test\r\n",
                    SDP,
                )
                .await;
            } else {
                assert!(headers.starts_with("post /api/native/v1/live/sessions "));
                assert_eq!(body["transport"], json!({"type":"webrtc","sdp":SDP}));
                assert_eq!(body["session"]["model"], "gpt-live-1.1");
                assert_eq!(body["session"]["wake_policy"], json!({"type":"speech"}));
                assert_eq!(body["session"]["idle_timeout_s"], 15);
                assert_eq!(body["session"]["audio"]["output"]["voice"], "quartz");
                respond(
                    &mut http,
                    "201 Created",
                    "Content-Type: application/json\r\n",
                    &live_answer("live_test", SDP),
                )
                .await;
            }
            drop(http);
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(socket, InspectUpgrade(api))
                .await
                .unwrap();
            for id in ["h1", "h1", "h2"] {
                socket
                    .send(Message::text(delegation(api, id).to_string()))
                    .await
                    .unwrap();
            }
            let context: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(
                context,
                match api {
                    VoiceApi::Codex =>
                        json!({"type":"session.context.append","channel":"commentary","content":[{"type":"input_text","text":"Bot is running tests."}]}),
                    VoiceApi::OpenAi =>
                        json!({"type":"session.thinking.append","delegation_id":null,"content":"Bot is running tests."}),
                }
            );
            for id in ["h1", "h2"] {
                let mut full_reply = String::new();
                while full_reply.len() < expected_reply.len() {
                    let reply: Value = serde_json::from_str(
                        socket.next().await.unwrap().unwrap().to_text().unwrap(),
                    )
                    .unwrap();
                    let text = match api {
                        VoiceApi::Codex => {
                            assert_eq!(reply["type"], "delegation.context.append");
                            assert_eq!(reply["delegation_item_id"], id);
                            assert_eq!(reply["channel"], "speakable");
                            reply["content"][0]["text"].as_str().unwrap()
                        }
                        VoiceApi::OpenAi => {
                            assert_eq!(reply["type"], "session.commentary.append");
                            assert_eq!(reply["delegation_id"], id);
                            reply["content"].as_str().unwrap()
                        }
                    };
                    assert!(text.len() <= 500);
                    full_reply.push_str(text);
                }
                assert_eq!(full_reply, expected_reply);
            }
            let close: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(close, json!({"type":"session.close"}));
            if api == VoiceApi::OpenAi {
                for event in [
                    json!({"type":"session.output_transcript.delta","event_id":"last","delta":"Done.","start_ms":1200,"end_ms":1500}),
                    json!({"type":"session.closed"}),
                ] {
                    socket.send(Message::text(event.to_string())).await.unwrap();
                }
            }
            assert!(matches!(
                socket.next().await.unwrap().unwrap(),
                Message::Close(_)
            ));
            accept_hangup(
                &listener,
                match api {
                    VoiceApi::Codex => "post /v1/realtime/calls/rtc_test/hangup ",
                    VoiceApi::OpenAi => "post /api/native/v1/live/sessions/live_test/hangup ",
                },
            )
            .await;
        });
        let mut selected = request(api);
        selected.voice = if api == VoiceApi::Codex {
            "maple"
        } else {
            "quartz"
        }
        .into();
        let mut call = transport.start(selected).await.unwrap();
        assert_eq!(call.answer_sdp, SDP);
        for id in ["h1", "h2"] {
            assert_eq!(
                timeout(Duration::from_secs(2), call.events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                RealtimeVoiceEvent::Handoff {
                    id: id.into(),
                    text: (api == VoiceApi::Codex).then(|| "Fix the actual bug, please.".into()),
                }
            );
        }
        call.commands
            .send(RealtimeVoiceCommand::Context {
                text: "Bot is running tests.".into(),
            })
            .await
            .unwrap();
        for id in ["h1", "h2"] {
            call.commands
                .send(RealtimeVoiceCommand::Reply {
                    handoff_id: id.into(),
                    text: reply_text.clone(),
                })
                .await
                .unwrap();
        }
        call.commands
            .send(RealtimeVoiceCommand::Close)
            .await
            .unwrap();
        let final_events = timeout(Duration::from_secs(2), async {
            let mut events = Vec::new();
            while let Some(event) = call.events.recv().await {
                events.push(event.unwrap());
            }
            events
        })
        .await
        .unwrap();
        if api == VoiceApi::OpenAi {
            assert_eq!(final_events.len(), 2);
            assert!(
                matches!(&final_events[1], RealtimeVoiceEvent::Transcript { text, complete: true, .. } if text == "Done.")
            );
        } else {
            assert!(final_events.is_empty());
        }
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[test]
fn live_captions_preserve_both_speakers_deduplicate_and_finalize_before_delegation() {
    use crate::protocol::ConversationRole::{Assistant, User};
    let mut turns = VoiceTurns::default();
    let entry = |id: &str, role, text: &str, complete| RealtimeVoiceEvent::Transcript {
        id: id.into(),
        role,
        text: text.into(),
        complete,
    };
    let input = json!({"type":"session.input_transcript.delta","event_id":"e1","delta":"Fix it","start_ms":0,"end_ms":600});
    assert_eq!(
        turns.observe(VoiceApi::OpenAi, &input).unwrap(),
        [entry("live-0-1", User, "Fix it", false)]
    );
    assert!(turns.observe(VoiceApi::OpenAi, &input).unwrap().is_empty());
    let output = json!({"type":"session.output_transcript.delta","event_id":"e2","delta":"On it.","start_ms":500,"end_ms":900});
    assert_eq!(
        turns.observe(VoiceApi::OpenAi, &output).unwrap(),
        [entry("live-1-2", Assistant, "On it.", false)]
    );
    assert_eq!(
        turns
            .observe(VoiceApi::OpenAi, &delegation(VoiceApi::OpenAi, "h1"))
            .unwrap(),
        [
            entry("live-0-1", User, "Fix it", true),
            entry("live-1-2", Assistant, "On it.", true),
            RealtimeVoiceEvent::Handoff {
                id: "h1".into(),
                text: None
            },
        ]
    );
    assert!(
        turns
            .observe(VoiceApi::OpenAi, &delegation(VoiceApi::OpenAi, "h1"))
            .unwrap()
            .is_empty()
    );
    // Seconds are cumulative Live billing units, never token counts.
    assert!(
        turns
            .observe(
                VoiceApi::OpenAi,
                &json!({"type":"session.usage.updated","usage":{"seconds":10}})
            )
            .unwrap()
            .is_empty()
    );
    for (start, end) in [(20, 10), (-1, 10)] {
        assert!(turns.observe(VoiceApi::OpenAi, &json!({"type":"session.input_transcript.delta","delta":"bad","start_ms":start,"end_ms":end})).is_err());
    }
}

#[tokio::test]
async fn cancelled_calls_and_closed_consumers_wait_for_final_usage_before_disconnect() {
    for (drop_call, send_close) in [(true, false), (false, false), (false, true)] {
        let (transport, listener) = transport(VoiceApi::OpenAi).await;
        let (closing, close_started) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut http, _) = listener.accept().await.unwrap();
            read_request(&mut http).await;
            respond(
                &mut http,
                "201 Created",
                "Content-Type: application/json\r\n",
                &live_answer("live_test", SDP),
            )
            .await;
            drop(http);
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket =
                tokio_tungstenite::accept_hdr_async(socket, InspectUpgrade(VoiceApi::OpenAi))
                    .await
                    .unwrap();
            socket
                .send(Message::text(
                    delegation(VoiceApi::OpenAi, "h1").to_string(),
                ))
                .await
                .unwrap();
            let close: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(close, json!({"type":"session.close"}));
            closing.send(()).unwrap();
            assert!(
                timeout(Duration::from_millis(200), socket.next())
                    .await
                    .is_err()
            );
            for event in [
                json!({"type":"session.output_transcript.delta","event_id":"last","delta":"Done.","start_ms":1200,"end_ms":1500}),
                json!({"type":"session.closed","usage":{"seconds":15}}),
            ] {
                socket.send(Message::text(event.to_string())).await.unwrap();
            }
            assert!(matches!(
                socket.next().await.unwrap().unwrap(),
                Message::Close(_)
            ));
            accept_hangup(
                &listener,
                "post /api/native/v1/live/sessions/live_test/hangup ",
            )
            .await;
        });
        let mut call = Some(transport.start(request(transport.api)).await.unwrap());
        assert!(matches!(
            timeout(Duration::from_secs(2), call.as_mut().unwrap().events.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            RealtimeVoiceEvent::Handoff { .. }
        ));
        if drop_call {
            drop(call.take());
        } else if send_close {
            call.as_ref()
                .unwrap()
                .commands
                .send(RealtimeVoiceCommand::Close)
                .await
                .unwrap();
        } else {
            call.as_mut().unwrap().events.close();
        }
        timeout(Duration::from_secs(2), close_started)
            .await
            .unwrap()
            .unwrap();
        if send_close {
            call.as_mut().unwrap().events.close();
        }
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn dropping_call_during_sideband_setup_hangs_up_allocated_call() {
    let (transport, listener) = transport(VoiceApi::OpenAi).await;
    let (connecting, connected) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        respond(
            &mut socket,
            "201 Created",
            "Content-Type: application/json\r\n",
            &live_answer("live_cancel", SDP),
        )
        .await;
        drop(socket);
        let (socket, _) = listener.accept().await.unwrap();
        connecting.send(()).unwrap();
        accept_hangup(
            &listener,
            "post /api/native/v1/live/sessions/live_cancel/hangup ",
        )
        .await;
        drop(socket);
    });
    let call = transport.start(request(transport.api)).await.unwrap();
    timeout(Duration::from_secs(2), connected)
        .await
        .unwrap()
        .unwrap();
    drop(call);
    timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn foreign_call_locations_cannot_redirect_credentials() {
    let (transport, listener) = transport(VoiceApi::Codex).await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        respond(
            &mut socket,
            "201 Created",
            "Location: https://attacker.example/v1/realtime/calls/rtc_stolen\r\n",
            SDP,
        )
        .await;
    });
    let result = transport.start(request(transport.api)).await;
    assert!(matches!(result, Err(error) if error.to_string().contains("Location")));
    server.await.unwrap();
}

#[tokio::test]
async fn sideband_event_backpressure_preserves_order_and_terminal_errors() {
    let (transport, listener) = transport(VoiceApi::Codex).await;
    let (sent, sent_signal) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut http, _) = listener.accept().await.unwrap();
        read_request(&mut http).await;
        respond(
            &mut http,
            "201 Created",
            "Location: /v1/realtime/calls/rtc_test\r\n",
            SDP,
        )
        .await;
        drop(http);
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_hdr_async(socket, InspectUpgrade(VoiceApi::Codex))
                .await
                .unwrap();
        for n in 0..17 {
            let event = json!({"type":"turn.done","turn":{"id":format!("i{n}"),"role":"user","transcript":"Fix the actual bug, please."}});
            socket.send(Message::text(event.to_string())).await.unwrap();
        }
        sent.send(()).unwrap();
        drop(socket);
        accept_hangup(&listener, "post /v1/realtime/calls/rtc_test/hangup ").await;
    });

    let mut call = transport.start(request(transport.api)).await.unwrap();
    sent_signal.await.unwrap();
    timeout(Duration::from_secs(2), async {
        while call.events.capacity() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for n in 0..17 {
        assert_eq!(
            timeout(Duration::from_secs(2), call.events.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            RealtimeVoiceEvent::Transcript {
                id: format!("codex-user-{}", n + 1),
                role: crate::protocol::ConversationRole::User,
                text: "Fix the actual bug, please.".into(),
                complete: true,
            }
        );
    }
    let _error = timeout(Duration::from_secs(2), call.events.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    drop(call);
    timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn platform_live_requires_the_provisioned_https_sessions_endpoint() {
    let allowed = "https://platform.example/api/v1/live/sessions";
    for (url, provisioned, expected) in [
        (allowed, Some(allowed), true),
        (allowed, None, false),
        (
            "https://other.example/api/v1/live/sessions",
            Some(allowed),
            false,
        ),
        (
            "https://platform.example/api/v1/models",
            Some(allowed),
            false,
        ),
        (
            "https://platform.example:8443/api/v1/live/sessions",
            Some(allowed),
            false,
        ),
        (
            "http://platform.example/api/v1/live/sessions",
            Some(allowed),
            false,
        ),
    ] {
        assert_eq!(
            configured_platform_live(&Url::parse(url).unwrap(), provisioned),
            expected
        );
    }
}
