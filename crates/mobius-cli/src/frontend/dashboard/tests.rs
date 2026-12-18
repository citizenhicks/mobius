use mobius::protocol::{
    FrontendActionListItem, FrontendListItemState, FrontendSlot, FrontendTone, FrontendWidget,
    FrontendWidgetContent, Op,
};
use std::sync::Arc;

use mobius_gateway::wire::ServerMessage;
use ratatui::widgets::ListState;

use super::runtime::{handle_frame, insert_overlay_input, prepare_overlay_operation};
use super::state::{CapabilityOverlay, DashboardFocus, RowMove};

#[test]
fn refreshed_bot_rows_keep_the_selected_id_until_it_disappears() {
    use crate::frontend::fixtures::bot;

    let mut state = dashboard_state();
    state.focus = DashboardFocus::Bots;
    let refresh = |state: &mut super::state::DashboardState, ids: &[&str]| {
        handle_frame(
            state,
            ServerMessage::Bots {
                request_id: None,
                bots: ids.iter().map(|id| bot(id)).collect(),
            },
        )
        .unwrap();
    };
    refresh(&mut state, &["a", "b"]);
    state.move_selection(RowMove::By(1));
    refresh(&mut state, &["b", "a"]);
    assert_eq!(state.bots.id.as_deref(), Some("b"));
    assert_eq!(state.bots.list.selected(), Some(0));
    refresh(&mut state, &["a"]);
    assert_eq!(state.bots.id.as_deref(), Some("a"));
    refresh(&mut state, &[]);
    assert_eq!(state.bots.id, None);
    assert_eq!(state.bots.list.selected(), None);
}

#[test]
fn superseded_profile_rejection_does_not_set_dashboard_error() {
    let mut state = dashboard_state();

    handle_frame(
        &mut state,
        ServerMessage::Rejected {
            request_id: "profile-1".into(),
            code: "profile_superseded".into(),
            message: "profile request superseded".into(),
            fatal: false,
        },
    )
    .expect("benign superseded profile rejection");

    assert_eq!(state.error, None);
}

#[test]
fn capability_input_paste_stops_at_the_protocol_capability_limit() {
    let key: (Arc<str>, Arc<str>) = ("capability-a".into(), "view".into());
    let mut overlay = CapabilityOverlay {
        title: "Chat capabilities · session-1".into(),
        session_id: Some(mobius::SessionId::new("session-1").expect("session")),
        slots: vec![FrontendSlot::Navigation],
        widgets: vec![(Arc::clone(&key.0), Arc::new(widget(blocks("Initial"))))],
        widget_list: ListState::default(),
        open: Some(key),
        option_list: ListState::default(),
        action_index: 0,
        input: None,
    };
    assert!(prepare_overlay_operation(&mut overlay, capability_op("edit", Some(""))).is_none());

    insert_overlay_input(
        &mut overlay,
        &"x".repeat(mobius::protocol::MAX_CAPABILITY_INPUT_BYTES + 1),
    );

    assert_eq!(
        overlay.input.expect("action input").text.len(),
        mobius::protocol::MAX_CAPABILITY_INPUT_BYTES
    );
}

fn dashboard_state() -> super::state::DashboardState {
    super::state::DashboardState {
        endpoint: String::new(),
        gateway: crate::frontend::fixtures::ready(Vec::new()),
        clients: Vec::new(),
        current_client_id: None,
        devices: Default::default(),
        chats: Default::default(),
        bots: Default::default(),
        focus: DashboardFocus::Devices,
        pending_unpair: None,
        profile: None,
        pending_open: None,
        overlay: None,
        error: None,
    }
}

fn blocks(text: &str) -> FrontendWidgetContent {
    FrontendWidgetContent::ActionList {
        title: "View".into(),
        items: vec![FrontendActionListItem {
            outcome: None,
            id: "view".into(),
            text: text.into(),
            state: FrontendListItemState::Plain,
            actions: Vec::new(),
        }],
        actions: Vec::new(),
    }
}

fn capability_op(command: &str, input: Option<&str>) -> Op {
    Op::CapabilityCommand {
        capability: "capability-a".into(),
        command: command.into(),
        arguments: "note-1".into(),
        input: input.map(str::to_owned),
        target: None,
    }
}

fn widget(content: FrontendWidgetContent) -> FrontendWidget {
    FrontendWidget {
        id: "view".into(),
        count: None,
        priority: mobius::protocol::FrontendPriority::Primary,
        slot: FrontendSlot::Navigation,
        text: "Capability view".into(),
        tone: FrontendTone::Neutral,
        symbol: None,
        icon_only: false,
        progress: None,
        content: Some(content),
        action: None,
    }
}

#[test]
fn dashboard_adapts_to_small_screens_by_showing_focused_pane_with_header_and_footer() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut state = dashboard_state();
    state.gateway = crate::frontend::fixtures::ready(vec![crate::frontend::fixtures::bot("alpha")]);
    state.focus = DashboardFocus::Bots;

    let mut terminal = Terminal::new(TestBackend::new(50, 10)).expect("terminal");
    terminal
        .draw(|frame| super::view::render(frame, &mut state))
        .expect("draw small dashboard");
    let screen = terminal.backend().to_string();
    assert!(
        screen.contains("MÖBIUS GATEWAY"),
        "header missing:\n{screen}"
    );
    assert!(screen.contains("Bots"), "focused pane missing:\n{screen}");
    assert!(
        screen.contains("alpha"),
        "focused bot row missing:\n{screen}"
    );
    assert!(
        screen.contains("tab devices") && screen.contains("enter open"),
        "footer missing:\n{screen}"
    );
}
