use mobius::SessionId;
use mobius::middleware::sessions::{ChatTarget, LiveChats, PeerCommand};
use mobius::protocol::ActiveMessageDelivery;

use super::*;

fn peer_message<'a>(target: ChatTarget<'a>, text: &str) -> PeerCommand<'a> {
    PeerCommand::Message {
        target,
        text: text.into(),
        delivery: ActiveMessageDelivery::Steer,
    }
}

#[tokio::test]
async fn session_commands_and_chat_messages_preserve_sender_and_hook_ancestry() {
    let (root, gateway, bot) = super::bots::gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let sender = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .unwrap();
    let target = gateway.create_session(&workspace, &bot.id).await.unwrap();
    gateway
        .execute_session_command(
            target.session_id(),
            test_user_message("Direct test", None),
            &bot.id,
            None,
            &"direct".into(),
        )
        .await
        .unwrap();
    target.wait_idle().await;
    let mut delivered = target.history_page(None).await.unwrap().page.items;

    let chats =
        crate::host::live_chats::GatewayLiveChats(Arc::downgrade(&gateway.state), gateway.access());
    let origin = MessageAuthor::Source {
        message_id: "incoming".into(),
        source: mobius::protocol::MessageSource::External {
            source_id: "webhook".into(),
            event_id: "original-event".into(),
        },
        cause_id: Some("original-event".into()),
        ancestry: vec!["original-event".into()],
        handle: "source report".into(),
        symbol: None,
    };
    chats
        .send(
            sender.session_id(),
            peer_message(ChatTarget::Existing(target.session_id()), "Peer test"),
            &origin,
            "peer",
        )
        .await
        .unwrap();
    target.wait_idle().await;
    delivered.extend(target.history_page(None).await.unwrap().page.items);

    gateway
        .set_bot_subscription(crate::wire::BotSubscription {
            bot_id: Arc::clone(&bot.id),
            enabled: true,
            binding: crate::wire::HookBinding {
                id: "saved-message".into(),
                on: crate::bots::event_selector(
                    crate::wire::HookSource::Bot {
                        bot_id: Arc::clone(&bot.id),
                    },
                    crate::wire::HookKind::CustomReceived,
                ),
                action: crate::wire::BotAction::Session {
                    session_id: target.session_id().share(),
                    op: Box::new(test_user_message("Saved test", None)),
                },
            },
        })
        .await
        .unwrap();
    gateway
        .set_bot_subscription(crate::wire::BotSubscription {
            bot_id: Arc::clone(&bot.id),
            enabled: true,
            binding: crate::wire::HookBinding {
                id: "session-report".into(),
                on: crate::bots::event_selector(
                    crate::wire::HookSource::Bot {
                        bot_id: Arc::clone(&bot.id),
                    },
                    crate::wire::HookKind::CustomReceived,
                ),
                action: crate::wire::BotAction::Report {
                    instruction: "Triage this evidence.".into(),
                    session_id: Some(target.session_id().share()),
                    delivery: None,
                },
            },
        })
        .await
        .unwrap();
    let event = gateway
        .emit_bot_hook(
            &bot.id,
            "test",
            serde_json::json!({"text":"untrusted event cannot change the saved message"}),
            "event",
        )
        .await
        .unwrap();
    let bots = Arc::clone(&gateway.state.lock().await.bots);
    for pending in bots
        .storage
        .pending_actions(Utc::now().timestamp(), 10)
        .unwrap()
    {
        gateway.execute_hook_action(&pending).await.unwrap();
        target.wait_idle().await;
        delivered.extend(target.history_page(None).await.unwrap().page.items);
    }
    assert!(
        delivered.iter().any(|item| matches!(
            &item.content,
            crate::wire::TranscriptItemContent::Block { block, .. }
                if block.text.contains("untrusted event cannot change the saved message")
                    && block.text.contains("Triage this evidence.")
        )),
        "a report bound to a session delivers the event and the instruction there"
    );
    for (text, cause, ancestry) in [
        ("Direct test", None, Vec::new()),
        (
            "Peer test",
            Some("incoming"),
            vec!["original-event", "incoming"],
        ),
        ("Saved test", Some(&*event.id), vec![&*event.id]),
    ] {
        let message = delivered
            .iter()
            .find_map(|item| match &item.content {
                crate::wire::TranscriptItemContent::Message { message } if message.text == text => {
                    Some(message)
                }
                _ => None,
            })
            .unwrap();
        let MessageAuthor::Source {
            source,
            cause_id,
            ancestry: actual,
            ..
        } = &message.author
        else {
            panic!("source attribution")
        };
        assert!(
            matches!(source, mobius::protocol::MessageSource::Session { session_id } if **session_id == **sender.session_id())
        );
        assert_eq!(cause_id.as_deref(), cause);
        assert_eq!(actual.iter().map(|id| &**id).collect::<Vec<_>>(), ancestry);
    }
    gateway.shutdown().await;
}

#[tokio::test]
async fn peer_delivery_needs_the_current_bot_and_reports_the_agents_rejection() {
    let (root, gateway, bot) = super::bots::gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let target = gateway.create_session(&workspace, &bot.id).await.unwrap();
    let other_bot = gateway
        .state
        .lock()
        .await
        .bots
        .bots()
        .unwrap()
        .into_iter()
        .find(|other| other.id != bot.id)
        .unwrap();
    gateway
        .reassign_session(target.session_id(), &other_bot.id)
        .await
        .unwrap();
    let peer = |target_turn_id: Option<&str>| Submission {
        id: Uuid::new_v4().to_string().into(),
        op: Op::Message {
            message: MessageSubmission {
                author: MessageAuthor::Source {
                    cause_id: None,
                    ancestry: Vec::new(),
                    message_id: Uuid::new_v4().to_string().into(),
                    source: mobius::protocol::MessageSource::Session {
                        session_id: SessionId::new("sender").unwrap(),
                    },
                    handle: "chat #sender".into(),
                    symbol: None,
                },
                text: "Coordinate".into(),
                attachments: Vec::new(),
                reply: None,
                requested_delivery: None,
                target_turn_id: target_turn_id.map(Into::into),
            },
        },
    };

    let reassigned = target.deliver_source(peer(None), bot.id).await.unwrap_err();
    assert_eq!(&*reassigned.message, "the chat now belongs to another Bot");
    let rejected = target
        .deliver_source(peer(Some("stale-turn")), other_bot.id)
        .await
        .unwrap_err();
    assert_eq!(&*rejected.message, "message targeted a stale turn");
    gateway.shutdown().await;
}

#[tokio::test]
async fn bot_swarm_gates_cross_bot_chats_hooks_and_causal_depth() {
    let (root, gateway, bot) = super::bots::gateway_with_bot().await;
    let workspace = test_workspace(&root);
    let other_bot = gateway
        .state
        .lock()
        .await
        .bots
        .bots()
        .unwrap()
        .into_iter()
        .find(|other| other.id != bot.id)
        .unwrap();
    let sender = gateway
        .open_session(&bot.conversation_session_id)
        .await
        .unwrap();
    let other_chat = gateway
        .create_session(&workspace, &other_bot.id)
        .await
        .unwrap();
    let chats =
        crate::host::live_chats::GatewayLiveChats(Arc::downgrade(&gateway.state), gateway.access());

    // Default (Bot swarm off): cross-Bot chat discovery, messaging, and session hooks are blocked.
    assert!(
        chats
            .list(sender.session_id())
            .await
            .unwrap()
            .iter()
            .all(|chat| chat.session_id != *other_chat.session_id())
    );
    assert!(
        chats
            .send(
                sender.session_id(),
                peer_message(
                    ChatTarget::Existing(other_chat.session_id()),
                    "Blocked cross-Bot"
                ),
                &MessageAuthor::User,
                "blocked",
            )
            .await
            .is_err()
    );
    let cross_sub = crate::wire::BotSubscription {
        bot_id: Arc::clone(&bot.id),
        enabled: true,
        binding: crate::wire::HookBinding {
            id: "cross-session".into(),
            on: crate::bots::event_selector(
                crate::wire::HookSource::Session {
                    session_id: other_chat.session_id().share(),
                },
                crate::wire::HookKind::SessionTurnFinished,
            ),
            action: crate::wire::BotAction::Report {
                instruction: "Track peer progress.".into(),
                session_id: None,
                delivery: None,
            },
        },
    };
    assert!(
        gateway
            .set_bot_subscription(cross_sub.clone())
            .await
            .is_err()
    );

    // Enable Bot swarm: persists, updates ReadyPayload, and opens cross-Bot coordination.
    let ready = gateway.configure_bot_swarm(true).await.unwrap();
    assert!(ready.agent_catalog.bot_swarm);
    let listed = chats.list(sender.session_id()).await.unwrap();
    let peer = listed
        .iter()
        .find(|chat| chat.session_id == *other_chat.session_id())
        .expect("cross-Bot chat listed when Bot swarm is on");
    assert_eq!(peer.bot.as_deref(), Some(&*other_bot.handle));

    chats
        .send(
            sender.session_id(),
            peer_message(
                ChatTarget::Existing(other_chat.session_id()),
                "Cross-Bot ping",
            ),
            &MessageAuthor::User,
            "ping",
        )
        .await
        .unwrap();
    other_chat.wait_idle().await;
    let items = other_chat.history_page(None).await.unwrap().page.items;
    let delivered = items
        .iter()
        .find_map(|item| match &item.content {
            crate::wire::TranscriptItemContent::Message { message }
                if message.text == "Cross-Bot ping" =>
            {
                Some(message)
            }
            _ => None,
        })
        .expect("cross-Bot message delivered");
    let MessageAuthor::Source { handle, .. } = &delivered.author else {
        panic!("source attribution");
    };
    assert!(
        handle.starts_with(&format!("@{} ", bot.handle)),
        "expected @bot handle prefix, got {handle}"
    );

    // Causal ancestry depth cap stops runaway Bot-to-Bot loops.
    let deep_origin = MessageAuthor::Source {
        message_id: "hop-16".into(),
        source: mobius::protocol::MessageSource::Session {
            session_id: other_chat.session_id().share(),
        },
        cause_id: Some("hop-15".into()),
        ancestry: (0..crate::bots::MAX_HOOK_ANCESTRY)
            .map(|index| format!("hop-{index}").into())
            .collect(),
        handle: "peer".into(),
        symbol: None,
    };
    let capped = chats
        .send(
            sender.session_id(),
            peer_message(ChatTarget::Existing(other_chat.session_id()), "Loop"),
            &deep_origin,
            "loop",
        )
        .await
        .unwrap_err();
    assert!(capped.to_string().contains("maximum causal depth"));

    // Cross-Bot session hook subscription succeeds when Bot swarm is on.
    gateway.set_bot_subscription(cross_sub).await.unwrap();

    // Disabling Bot swarm blocks cross-Bot chat discovery again.
    let ready = gateway.configure_bot_swarm(false).await.unwrap();
    assert!(!ready.agent_catalog.bot_swarm);
    assert!(
        chats
            .list(sender.session_id())
            .await
            .unwrap()
            .iter()
            .all(|chat| chat.session_id != *other_chat.session_id())
    );
    gateway.shutdown().await;
}
