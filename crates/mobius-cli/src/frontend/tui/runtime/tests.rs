use super::*;
use mobius::protocol::{
    ActiveMessageDelivery, Event, EventMsg, ModelChangedEvent, SessionConfiguredEvent,
    SessionContext,
};
use mobius_gateway::wire::{SessionReadyPayload, WorkspaceInfo};

#[test]
fn rejected_message_keeps_newer_input_and_recovers_the_failed_draft() {
    use mobius::protocol::SubmissionRejectedEvent;

    let mut state = TuiState::default();
    state.pending_message_drafts.insert(
        "message-1".into(),
        InputDraft {
            text: "original request".into(),
            cursor: "original request".len(),
            pastes: Default::default(),
            attachments: vec![SessionFileReference {
                id: "file-1".into(),
                name: "notes.txt".into(),
                size: 12,
                media_type: "text/plain".into(),
            }],
        },
    );
    state.composer.text = "new draft".into();
    state.composer.cursor = state.composer.text.len();
    state.composer_history.push_back("older request".into());

    settle_message_draft(
        &mut state,
        &Event {
            submission_id: Some("message-1".into()),
            msg: EventMsg::SubmissionRejected(SubmissionRejectedEvent {
                message: "try again".into(),
            }),
        },
    );

    assert_eq!(state.composer.text, "new draft");
    assert!(state.pending_message_drafts.is_empty());
    state.composer_history_up();
    assert_eq!(state.composer.text, "older request");
    state.composer_history_down();
    assert_eq!(state.composer.text, "new draft");
    state.recover_saved_message();
    assert_eq!(state.composer.text, "original request");
    assert_eq!(state.composer.attachments[0].name, "notes.txt");
    state.recover_saved_message();
    assert_eq!(state.composer.text, "new draft");
    assert!(state.composer.attachments.is_empty());
}

#[test]
fn disconnect_keeps_unconfirmed_message_available_without_claiming_it_failed() {
    let mut state = TuiState::default();
    state.pending_message_drafts.insert(
        "message-1".into(),
        InputDraft {
            text: "possibly delivered".into(),
            cursor: 0,
            pastes: Default::default(),
            attachments: Vec::new(),
        },
    );

    state.recover_unconfirmed_messages();

    assert!(state.pending_message_drafts.is_empty());
    assert_eq!(state.composer.text, "possibly delivered");
    assert!(
        state
            .transcript
            .iter()
            .any(|entry| entry.text.contains("delivery unconfirmed"))
    );
}

#[tokio::test]
async fn downloads_publish_only_when_complete_without_overwriting() {
    let directory = tempfile::tempdir().expect("download directory");
    let existing = directory.path().join("report.txt");
    std::fs::write(&existing, b"keep").expect("existing file");
    let pending = |state: &mut TuiState| {
        let (output, staged) = NamedTempFile::new_in(directory.path())
            .expect("staged download")
            .into_parts();
        state.file_download = Some(super::super::PendingFileDownload {
            request_id: "request".into(),
            session_id: mobius::SessionId::new("session").expect("session"),
            file: SessionFileReference {
                id: "file".into(),
                name: "report.txt".into(),
                size: 2,
                media_type: "text/plain".into(),
            },
            directory: directory.path().to_path_buf(),
            output: tokio::fs::File::from_std(output),
            staged,
            preview: Vec::new(),
            preview_truncated: false,
        });
    };
    let entries = || {
        std::fs::read_dir(directory.path())
            .expect("entries")
            .count()
    };

    let mut abandoned = TuiState::default();
    pending(&mut abandoned);
    write_file_chunk(&mut abandoned, b"partial")
        .await
        .expect("valid chunk");
    drop(abandoned);
    assert_eq!(entries(), 1);

    let mut state = TuiState::default();
    pending(&mut state);
    write_file_chunk(&mut state, b"ok")
        .await
        .expect("valid chunk");
    finish_file_download(&mut state).await;
    assert!(state.file_download.is_none());
    assert_eq!(std::fs::read(&existing).expect("existing file"), b"keep");
    assert_eq!(
        std::fs::read(directory.path().join("report-1.txt")).expect("saved file"),
        b"ok"
    );
    assert_eq!(entries(), 2);
}

#[test]
fn stale_session_opened_does_not_reload_or_settle_new_creation() {
    let mut pending = Some(PendingSessionCreation {
        request_id: "create-new".into(),
        clear: true,
    });
    let stale = ServerMessage::SessionOpened {
        request_id: "create-old".into(),
        payload: session_payload("session-old-response"),
    };

    let session_opened = match &stale {
        ServerMessage::SessionOpened { request_id, .. } => {
            matches_pending_session_creation(request_id, pending.as_ref())
        }
        _ => false,
    };
    let mut session = session_payload("session-current");
    let mut gateway =
        crate::frontend::fixtures::ready(vec![crate::frontend::fixtures::bot("bot-a")]);
    let catalog = UiCatalog::build(&[], Some(std::path::Path::new("/tmp"))).expect("catalog");
    let mut state = TuiState::new(
        &catalog,
        Some("/tmp".into()),
        ModelInfo::default(),
        Arc::default(),
        String::new(),
    );

    assert!(!session_opened);
    assert!(!settle_session_creation(&stale, &mut pending));
    assert!(
        handle_server_message(
            stale,
            &mut gateway,
            &mut session,
            &mut state,
            session_opened,
        )
        .is_none()
    );
    assert_eq!(&*session.session.session_id, "session-current");
    assert_eq!(
        pending.as_ref().map(|request| &*request.request_id),
        Some("create-new")
    );
}

#[test]
fn session_snapshot_restores_command_rows_and_clears_retired_jobs() {
    use crate::frontend::catalog::background_jobs;
    use mobius::backend::sandbox;
    use mobius::protocol::{
        FrontendActionListItem, FrontendListItemState, FrontendSlot, FrontendWidget,
        FrontendWidgetContent,
    };
    use mobius_gateway::wire::SessionWidget;

    let gateway = crate::frontend::fixtures::ready(vec![crate::frontend::fixtures::bot("bot-a")]);
    let mut session = session_payload("first");
    let mut state = TuiState::default();
    let item = Arc::new(FrontendWidget {
        count: Some(1),
        content: Some(FrontendWidgetContent::ActionList {
            title: "Commands".into(),
            actions: vec![],
            items: vec![FrontendActionListItem {
                id: "command-id".into(),
                text: "build".into(),
                outcome: None,
                state: FrontendListItemState::InProgress,
                actions: vec![],
            }],
        }),
        ..FrontendWidget::new(
            sandbox::RUNNING_COMMANDS_WIDGET,
            FrontendSlot::ComposerFooter,
            "commands",
        )
    });
    state.widgets.push(("lookalike".into(), Arc::clone(&item)));
    session.widgets.push(SessionWidget {
        capability: sandbox::MANIFEST.id.into(),
        item,
    });

    sync_session(&mut state, &mut session, &gateway).expect("open");
    let jobs = background_jobs(&state.widgets);
    assert_eq!(jobs.running, 1);
    assert_eq!(jobs.items[0].id.as_ref(), "command-id");

    let replacement = Arc::make_mut(&mut session.widgets[0].item);
    replacement.count = Some(0);
    let Some(FrontendWidgetContent::ActionList { items, .. }) = &mut replacement.content else {
        panic!("command list")
    };
    items[0].state = FrontendListItemState::Completed;
    sync_session(&mut state, &mut session, &gateway).expect("replace");
    let jobs = background_jobs(&state.widgets);
    assert_eq!(jobs.running, 0);
    assert_eq!(jobs.items[0].state, FrontendListItemState::Completed);

    session.widgets.clear();
    sync_session(&mut state, &mut session, &gateway).expect("refresh");
    let jobs = background_jobs(&state.widgets);
    assert_eq!(jobs.running, 0);
    assert!(jobs.items.is_empty());
    assert!(
        state
            .widgets
            .iter()
            .any(|(owner, _)| owner.as_ref() == "lookalike")
    );
}

#[tokio::test]
async fn remote_file_write_plan_and_settlement_preserve_edits_on_failure_and_clean_up_on_success() {
    // 1. Unchanged remote file drops temp dir cleanly.
    let dir = tempfile::tempdir().expect("tempdir");
    let local_path = dir.path().join("notes.md");
    std::fs::write(&local_path, b"original").expect("write");
    let plan = prepare_remote_write(
        RemoteFileBacking {
            temp_dir: dir,
            local_path: local_path.clone(),
            original_bytes: b"original".to_vec(),
            write_path: Some("docs/notes.md".into()),
            display_path: "docs/notes.md".into(),
        },
        false,
    )
    .await;
    assert!(matches!(plan, RemoteWritePlan::Unchanged { notice: None }));
    assert!(!local_path.exists());

    // 2. Modified remote workspace file prepares UTF-8 write payload, and Accepted cleans up.
    let dir = tempfile::tempdir().expect("tempdir");
    let local_path = dir.path().join("notes.md");
    std::fs::write(&local_path, b"updated body").expect("write");
    let plan = prepare_remote_write(
        RemoteFileBacking {
            temp_dir: dir,
            local_path,
            original_bytes: b"original".to_vec(),
            write_path: Some("docs/notes.md".into()),
            display_path: "docs/notes.md".into(),
        },
        false,
    )
    .await;
    let RemoteWritePlan::Write {
        path,
        content,
        display_path,
        local_path: staged_path,
        temp_dir,
    } = plan
    else {
        panic!("expected write plan");
    };
    assert_eq!(path, "docs/notes.md");
    assert_eq!(content, "updated body");

    let mut state = TuiState {
        remote_file_save: Some(PendingRemoteFileSave {
            request_id: "save-1".into(),
            display_path,
            local_path: staged_path.clone(),
            temp_dir,
        }),
        ..Default::default()
    };
    assert!(settle_remote_file_save(
        &ServerMessage::Accepted {
            request_id: "save-1".into(),
        },
        &mut state
    ));
    assert!(state.remote_file_save.is_none());
    assert_eq!(
        state.reader.status_text(),
        Some("Saved docs/notes.md to remote workspace")
    );
    assert!(!staged_path.exists());

    // 3. Rejected save preserves the edited local copy on disk and reports its path.
    let dir = tempfile::tempdir().expect("tempdir");
    let preserved = dir.path().join("notes.md");
    std::fs::write(&preserved, b"keep my edits").expect("write");
    state.remote_file_save = Some(PendingRemoteFileSave {
        request_id: "save-2".into(),
        display_path: "docs/notes.md".into(),
        local_path: preserved.clone(),
        temp_dir: dir,
    });
    assert!(settle_remote_file_save(
        &ServerMessage::Rejected {
            request_id: "save-2".into(),
            code: "busy".into(),
            message: "session is busy".into(),
            fatal: false,
        },
        &mut state
    ));
    assert!(preserved.exists());
    assert_eq!(std::fs::read(&preserved).expect("read"), b"keep my edits");
    let status = state.reader.status_text().expect("rejection status");
    assert!(status.contains("session is busy"));
    assert!(status.contains(&preserved.display().to_string()));
    std::fs::remove_dir_all(preserved.parent().expect("parent")).expect("cleanup");

    // 4. Read-only remote file (outside workspace) preserves edits locally and reports path.
    let dir = tempfile::tempdir().expect("tempdir");
    let ro_path = dir.path().join("hosts");
    std::fs::write(&ro_path, b"edited hosts").expect("write");
    let plan = prepare_remote_write(
        RemoteFileBacking {
            temp_dir: dir,
            local_path: ro_path.clone(),
            original_bytes: b"orig hosts".to_vec(),
            write_path: None,
            display_path: "/etc/hosts".into(),
        },
        false,
    )
    .await;
    assert!(matches!(plan, RemoteWritePlan::KeptLocal(msg) if msg.contains("outside workspace")));
    assert!(ro_path.exists());
    std::fs::remove_dir_all(ro_path.parent().expect("parent")).expect("cleanup");
}

fn session_record_fixture(
    session_id: &str,
    kind: SessionKind,
    title: Option<&str>,
    first_user_message: Option<&str>,
) -> SessionRecord {
    SessionRecord {
        kind,
        session_id: mobius::SessionId::new(session_id).expect("session"),
        session_context: SessionContext {
            owner_id: "bot-a".into(),
            ..SessionContext::default()
        },
        parent_session_id: None,
        parent_sequence: None,
        sequence: 0,
        first_user_message: first_user_message.map(str::to_owned),
        execution_stats: Default::default(),
        title: title.map(str::to_owned),
        pinned: false,
        activity: Default::default(),
        created_at: 0,
        updated_at: 0,
    }
}

#[test]
fn tab_title_follows_session_lifecycle_and_bot_conversations() {
    let mut gateway =
        crate::frontend::fixtures::ready(vec![crate::frontend::fixtures::bot("bot-a")]);
    let mut session = session_payload("chat-1");
    let mut state = TuiState::default();

    // 1. Fresh empty chat defaults to "New chat".
    sync_session(&mut state, &mut session, &gateway).expect("open empty chat");
    assert_eq!(state.tab_title(), "New chat");

    // 2. Submitting a first message immediately shows a compact preview before the gateway echoes it.
    state.note_submitted_first_message(
        "Help me redesign the terminal tab title to show only the session name",
    );
    sync_session_title(&mut state, &session, &gateway);
    assert!(state.tab_title().ends_with('…'));
    assert!(state.tab_title().starts_with("Help me redesign"));

    // 3. Optimistic Apple Intelligence title displays while RenameSession is in flight.
    state.pending_ai_title = Some("Tab Title Redesign".into());
    sync_session_title(&mut state, &session, &gateway);
    assert_eq!(state.tab_title(), "Tab Title Redesign");

    // 4. Durable gateway title (from Apple Intelligence or /rename) wins and clears pending_ai_title.
    gateway.sessions.push(session_record_fixture(
        "chat-1",
        SessionKind::Chat,
        Some("Custom Session Name"),
        Some("Help me redesign the terminal tab title"),
    ));
    sync_session_title(&mut state, &session, &gateway);
    assert_eq!(state.tab_title(), "Custom Session Name");
    assert!(state.pending_ai_title.is_none());

    // 5. Persistent Bot conversation shows the Bot's name and is never eligible for auto-titling.
    let bot_session_id = gateway.bots[0].conversation_session_id.to_string();
    let bot_session = session_payload(&bot_session_id);
    let mut bot_state = TuiState::default();
    sync_session_title(&mut bot_state, &bot_session, &gateway);
    assert_eq!(bot_state.tab_title(), "bot-a");
    assert!(!can_auto_title_session(&bot_session, &gateway));
}

#[test]
fn auto_title_triggers_once_after_live_first_turn_and_handles_rejection_silently() {
    use mobius::protocol::{
        MessageDelivery, MessageEvent, ModelStepContentPhase, TurnCompleteEvent,
    };
    use mobius_gateway::wire::{
        RecordedEvent, SessionSlot, TranscriptItem, TranscriptItemContent, TranscriptItemState,
        TranscriptOp,
    };

    let mut gateway =
        crate::frontend::fixtures::ready(vec![crate::frontend::fixtures::bot("bot-a")]);
    gateway.sessions.push(session_record_fixture(
        "chat-1",
        SessionKind::Chat,
        None,
        None,
    ));
    let mut session = session_payload("chat-1");
    let mut state = TuiState::default();
    sync_session(&mut state, &mut session, &gateway).expect("open");

    // Live user turn + streamed final answer + TurnComplete (!idle).
    let user_item = Arc::new(TranscriptItem {
        id: "message:sub-1".into(),
        turn_id: Some("turn-1".into()),
        recorded_at_ms: 1,
        state: TranscriptItemState::Complete,
        terminal: false,
        starts_turn: true,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Message {
            message: MessageEvent {
                author: MessageAuthor::User,
                text: "Fix SQLite checkpoint startup crash".into(),
                delivery: MessageDelivery::Turn,
                attachments: Vec::new(),
                reply: None,
                message_target: None,
            },
        },
    });
    let answer_item = Arc::new(TranscriptItem {
        id: "assistant:step-1:final".into(),
        turn_id: Some("turn-1".into()),
        recorded_at_ms: 2,
        state: TranscriptItemState::Streaming,
        terminal: true,
        starts_turn: false,
        resumed: false,
        inherited: false,
        target: None,
        content: TranscriptItemContent::Assistant {
            phase: ModelStepContentPhase::FinalAnswer,
            text: "Found an out-of-bounds slice ".into(),
            annotations: Vec::new(),
        },
    });
    handle_server_message(
        ServerMessage::AgentEvent {
            session_id: session.session.session_id.share(),
            record: RecordedEvent {
                sequence: 1,
                recorded_at_ms: 1,
                event: Event {
                    submission_id: Some("sub-1".into()),
                    msg: EventMsg::TurnComplete(TurnCompleteEvent {
                        idle: false,
                        turn_id: "turn-1".into(),
                    }),
                },
                stream_metrics: Vec::new(),
                preview: None,
            },
            transcript: vec![
                TranscriptOp::Item { item: user_item },
                TranscriptOp::Item { item: answer_item },
                TranscriptOp::AppendText {
                    id: "assistant:step-1:final".into(),
                    text: "in the checkpoint loader.".into(),
                },
            ],
            run_stats: None,
        },
        &mut gateway,
        &mut session,
        &mut state,
        false,
    );
    assert_eq!(state.tab_title(), "Fix SQLite checkpoint startup crash");
    assert!(state.pending_title_trigger);
    let (prompt, reply) = auto_title_input(&state, &session, &gateway).expect("eligible");
    assert_eq!(prompt, "Fix SQLite checkpoint startup crash");
    assert_eq!(
        reply,
        "Found an out-of-bounds slice in the checkpoint loader."
    );

    // Silent rejection of automatic RenameSession leaves transcript clean and restores preview.
    let transcript_before = state.transcript.len();
    state.auto_rename_request_id = Some("auto-rename-1".into());
    state.pending_ai_title = Some("SQLite Startup Crash Fix".into());
    sync_session_title(&mut state, &session, &gateway);
    assert_eq!(state.tab_title(), "SQLite Startup Crash Fix");

    handle_server_message(
        ServerMessage::Rejected {
            request_id: "auto-rename-1".into(),
            code: "busy".into(),
            message: "session busy".into(),
            fatal: false,
        },
        &mut gateway,
        &mut session,
        &mut state,
        false,
    );
    assert_eq!(state.transcript.len(), transcript_before);
    assert!(state.auto_rename_request_id.is_none());
    assert!(state.pending_ai_title.is_none());
    assert_eq!(state.tab_title(), "Fix SQLite checkpoint startup crash");

    // SessionsChanged from gateway updates tab_title live (e.g. /rename or Apple client rename).
    handle_server_message(
        ServerMessage::SessionsChanged {
            sessions: vec![SessionSlot::Changed(Box::new(session_record_fixture(
                "chat-1",
                SessionKind::Chat,
                Some("SQLite Startup Crash Fix"),
                Some("Fix SQLite checkpoint startup crash"),
            )))],
            revision: "rev-2".into(),
        },
        &mut gateway,
        &mut session,
        &mut state,
        false,
    );
    assert_eq!(state.tab_title(), "SQLite Startup Crash Fix");
    assert!(auto_title_input(&state, &session, &gateway).is_none());
}

fn session_payload(session_id: &str) -> SessionReadyPayload {
    SessionReadyPayload {
        active_turn_ids: Vec::new(),
        pending_approvals: Vec::new(),
        latest_sequence: 0,
        attached_folders: Vec::new(),
        workspace: Some(WorkspaceInfo {
            id: "workspace".into(),
            path: "/tmp".into(),
        }),
        git: None,
        session: Arc::new(SessionConfiguredEvent {
            session_id: mobius::SessionId::new(session_id).expect("session"),
            context: Arc::new(SessionContext {
                owner_id: "bot-a".into(),
                ..SessionContext::default()
            }),
            model: ModelChangedEvent {
                route: Arc::default(),
                model: Arc::default(),
                reasoning_effort: None,
                model_context_window: None,
            },
        }),
        contributions: Vec::new(),
        widgets: Vec::new(),
        context_limit_tokens: None,
        token_usage: None,
        active_message_delivery: ActiveMessageDelivery::Steer,
        run_stats: Arc::default(),
        pinned_messages: Default::default(),
        memory: None,
    }
}
