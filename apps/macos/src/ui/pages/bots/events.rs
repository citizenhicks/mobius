//! Bots request publication and reply settlement.

use super::{Pending, routine_form};
use crate::ui::Workspace;
use crate::ui::router::PageTab;
use gpui::{Context, Window};
use mobius_gateway::wire::{ClientMessage, ServerMessage};
use std::sync::Arc;

impl Workspace {
    pub(in crate::ui) fn bots_on_message(
        &mut self,
        message: &ServerMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            message,
            ServerMessage::Ready { .. } | ServerMessage::Bots { .. }
        ) {
            self.prune_bot_drafts(cx);
        }
        match message {
            ServerMessage::Bots {
                request_id: Some(id),
                ..
            }
            | ServerMessage::GatewayConfigured { request_id: id, .. }
            | ServerMessage::Accepted { request_id: id } => {
                self.finish_request(id, None, window, cx);
            }
            ServerMessage::Rejected {
                request_id,
                message,
                ..
            } => self.finish_request(request_id, Some(Arc::clone(message)), window, cx),
            ServerMessage::Ready { .. } => {
                if let Some(PageTab::Bot(id)) = self.page_tabs.get(self.active_page) {
                    let id = Arc::clone(id);
                    self.refresh_routines(cx);
                    self.refresh_subscriptions(&id, cx);
                }
            }
            ServerMessage::SubscriptionsChanged { bot_id } if matches!(self.page_tabs.get(self.active_page), Some(PageTab::Bot(id)) if id == bot_id) =>
            {
                self.refresh_subscriptions(bot_id, cx);
            }
            ServerMessage::RoutineCreated { request_id, .. } => {
                self.finish_request(request_id, None, window, cx);
            }
            ServerMessage::ConnectorAuthStarted {
                request_id,
                id,
                auth_url,
                local_callback,
                ..
            } => {
                self.bots.pending.remove(request_id);
                if *local_callback {
                    cx.open_url(auth_url);
                    self.announce(
                        crate::ui::Tone::Info,
                        "Complete sign-in in the browser window.".into(),
                    );
                } else {
                    crate::host::platform::start_oauth_session(id, auth_url);
                }
                cx.notify();
            }
            ServerMessage::Routines { .. } => {
                self.bots.routines_loaded = true;
                cx.notify();
            }
            ServerMessage::RoutineChanged { .. } | ServerMessage::Subscriptions { .. } => {
                cx.notify();
            }
            _ => self.watch_message(message, window, cx),
        }
    }

    fn watch_message(
        &mut self,
        message: &ServerMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match message {
            ServerMessage::WatchPrepared { .. } => self.watch_prepared(message, window, cx),
            ServerMessage::WatchSampleReceived { sample } => {
                if let Some(form) = self
                    .bots
                    .watch_form
                    .as_ref()
                    .and_then(gpui::WeakEntity::upgrade)
                {
                    form.update(cx, |form, cx| {
                        if let Some(s) = &mut form.watch_setup
                            && s.id.as_ref() == sample.setup_id
                        {
                            if sample.matched {
                                s.received_at = Some(sample.received_at);
                            }
                            s.sample = Some(sample.to_owned());
                            cx.notify();
                        }
                    });
                    window.refresh();
                }
            }
            ServerMessage::WatchHistoryResult {
                request_id,
                routine_id,
                connected,
                secret_source,
                events,
                ..
            } => {
                if self.bots.pending.remove(request_id).is_some() {
                    // A secret generated while this watch is open stays copyable.
                    let secret = self
                        .bots
                        .watch_history
                        .take()
                        .filter(|held| held.routine == *routine_id)
                        .and_then(|held| held.secret);
                    self.bots.watch_history = Some(super::bots_ui::WatchHistory {
                        routine: Arc::clone(routine_id),
                        connected: *connected,
                        secret_source: *secret_source,
                        secret,
                    });
                    self.load_saved_rules(routine_id, events, window, cx);
                    window.refresh();
                }
            }
            ServerMessage::WatchSetupStatus {
                request_id,
                setup_id,
                received_at,
            } => {
                if let Some(Pending::WatchStatus(form, tested)) =
                    self.bots.pending.remove(request_id)
                    && let Some(form) = form.upgrade()
                {
                    form.update(cx, |form, cx| {
                        if let Some(setup) = &mut form.watch_setup
                            && setup.id == *setup_id
                        {
                            setup.received_at = received_at.or(setup.received_at);
                            setup.tested |= tested;
                            cx.notify();
                        }
                    });
                    window.refresh();
                }
            }
            ServerMessage::WatchConnected {
                request_id,
                routine_id,
                secret,
                ..
            } => self.watch_connected(request_id, routine_id, secret, window, cx),
            _ => {}
        }
    }

    /// A receiver took its secret: a draft's setup is paired, or a saved watch is connected.
    fn watch_connected(
        &mut self,
        request_id: &Arc<str>,
        routine_id: &Arc<str>,
        secret: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Pending::ConfigureWatch(form, setup_id, preset_id)) =
            self.bots.pending.get(request_id)
        {
            let preset_id = Arc::clone(preset_id);
            if let Some(form) = form.upgrade() {
                form.update(cx, |f, cx| {
                    if let Some(s) = &mut f.watch_setup
                        && s.id == *setup_id
                    {
                        s.secret = Some(Arc::from(secret));
                        s.configured_preset = Some(preset_id);
                        s.configuring = false;
                        s.received_at = None;
                        s.sample = None;
                        s.tested = false;
                        cx.notify();
                    }
                });
                window.refresh();
            }
        } else if matches!(
            self.bots.pending.get(request_id),
            Some(Pending::WatchSecret)
        ) && let Some(history) = &mut self.bots.watch_history
            && history.routine == *routine_id
        {
            history.connected = true;
            if history.secret_source == mobius_gateway::wire::ReceiverSecretSource::Generated {
                history.secret = Some(Arc::from(secret));
            }
            window.refresh();
        }
        self.finish_request(request_id, None, window, cx);
    }

    fn finish_request(
        &mut self,
        id: &str,
        rejection: Option<Arc<str>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.bots.pending.remove(id) else {
            return;
        };
        match pending {
            Pending::Save(scope) => {
                if let Some(draft) = self.bots.drafts.get_mut(&scope) {
                    draft.finish_save(rejection);
                }
            }
            Pending::Create(known) if rejection.is_none() => {
                let created = self.client.state.gateway.as_ref().and_then(|gateway| {
                    gateway
                        .bots
                        .iter()
                        .find(|bot| !known.contains(&bot.id))
                        .map(|bot| Arc::clone(&bot.id))
                });
                if let Some(id) = created {
                    self.open_page(PageTab::Bot(id), window, cx);
                }
            }
            Pending::SaveRoutine(form) => {
                let accepted = rejection.is_none();
                if let Some(form) = form.upgrade() {
                    form.update(cx, |form, _| {
                        form.save = if accepted {
                            routine_form::SaveState::Saved
                        } else {
                            routine_form::SaveState::Editing
                        };
                    });
                    window.refresh();
                }
            }
            Pending::PrepareWatch(..) | Pending::ConfigureWatch(..) => {
                self.bots.abandon(pending, cx);
                window.refresh();
            }
            Pending::Install(source) => {
                if rejection.is_some() {
                    self.install_dialog(&source, window, cx);
                }
            }
            Pending::WatchStatus(..)
            | Pending::WatchSecret
            | Pending::Routine
            | Pending::RunRoutine(_)
            | Pending::Create(_) => {}
        }
        cx.notify();
    }

    /// Sends `message` and remembers what its answer should update.
    pub(in crate::ui) fn track_bots_request(
        &mut self,
        request_id: Arc<str>,
        pending: Pending,
        message: ClientMessage,
        cx: &mut Context<Self>,
    ) -> bool {
        let sent = match self.enqueue(message) {
            Ok(()) => {
                if let Pending::SaveRoutine(form) = &pending
                    && let Some(form) = form.upgrade()
                {
                    form.update(cx, |form, cx| {
                        form.save = routine_form::SaveState::Pending;
                        cx.notify();
                    });
                }
                self.bots.pending.insert(request_id, pending);
                true
            }
            Err(error) => {
                self.bots.abandon(pending, cx);
                self.report(error);
                false
            }
        };
        cx.notify();
        sent
    }
}
