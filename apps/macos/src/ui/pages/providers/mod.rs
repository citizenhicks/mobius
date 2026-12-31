//! Providers (WP5): the setup list, the Add dialog and each setup's editor.

use super::*;
use crate::ui::primitives::{Card, CardDetail, CardGrid, CardMark, symbol_icon_or};
use crate::ui::theme::Accent;
use mobius_gateway::wire::{
    ClientMessage, ProviderAuthKind, ProviderConfig, ProviderEndpointAuth, ProviderInstance,
    ProviderStatus, ProviderTint, ServerMessage,
};
use std::collections::BTreeSet;

mod credential;
mod editor;
mod fields;
use editor::ProviderDraft;

/// What the last credential or sign-in request is doing (ProviderActionState).
#[derive(Clone, Default, PartialEq, Debug)]
enum ProviderAction {
    #[default]
    Idle,
    Sending,
    Saved(String),
    StartingLogin(String),
    DeviceCode {
        label: String,
        url: String,
        code: String,
    },
    LoginFinished(String),
    Failed(Arc<str>),
}

#[derive(Default)]
pub(in crate::ui) struct ProviderSetup {
    generation: u64,
    /// Credential or sign-in request id to the registration sent once it succeeds.
    pending: BTreeMap<Arc<str>, ClientMessage>,
    /// Every request the editor sent, so its rejections show inline.
    requests: BTreeSet<Arc<str>>,
    group_tests: BTreeSet<Arc<str>>,
    action: ProviderAction,
    editor: Option<ProviderDraft>,
}

fn registration_label(message: &ClientMessage) -> String {
    match message {
        ClientMessage::SaveProviderForm { form, .. } => form.label.clone().unwrap_or_default(), // rules-allow: the action and the pending registration each own the label
        _ => String::new(),
    }
}

impl ProviderSetup {
    pub(in crate::ui) fn reset(&mut self) {
        *self = Self {
            generation: self.generation + 1,
            ..Default::default()
        };
    }

    fn apply(&mut self, message: &ServerMessage) -> Option<ClientMessage> {
        match message {
            ServerMessage::ProviderLoginStarted {
                request_id,
                verification_url,
                user_code,
                ..
            } => {
                let label = registration_label(self.pending.get(request_id)?);
                self.action = ProviderAction::DeviceCode {
                    label,
                    url: verification_url.clone(), // rules-allow: the server message is borrowed; the action keeps the URL
                    code: user_code.clone(), // rules-allow: the server message is borrowed; the action keeps the code
                };
            }
            ServerMessage::ProviderCredentialSaved { request_id, .. }
            | ServerMessage::ProviderLoginFinished { request_id, .. } => {
                let registration = self.pending.remove(request_id)?;
                let label = registration_label(&registration);
                self.action = if matches!(message, ServerMessage::ProviderLoginFinished { .. }) {
                    ProviderAction::LoginFinished(label)
                } else {
                    ProviderAction::Saved(label)
                };
                if let ClientMessage::SaveProviderForm { request_id, .. } = &registration {
                    self.requests.insert(Arc::clone(request_id));
                }
                return Some(registration);
            }
            ServerMessage::Rejected {
                request_id,
                message,
                ..
            } if self.requests.remove(request_id) => {
                self.pending.remove(request_id);
                self.action = ProviderAction::Failed(Arc::clone(message));
            }
            _ => {}
        }
        None
    }
}

impl Workspace {
    pub(in crate::ui) fn provider_event(
        &mut self,
        message: &ServerMessage,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(message, ServerMessage::Ready { .. }) && !self.client.link.is_ready() {
            self.provider_setup.reset();
        }
        let handled = match message {
            ServerMessage::ProviderGroupTested { request_id }
            | ServerMessage::Rejected {
                request_id,
                fatal: false,
                ..
            } => self.provider_setup.group_tests.remove(request_id),
            _ => false,
        };
        if handled && let Some(editor) = self.provider_setup.editor.as_mut() {
            editor.test_response(message);
            // The test's detail is a toast; the titlebar and the group's card show its state.
            if let ServerMessage::Rejected { message, .. } = message {
                self.report(message);
            }
        }
        let before = std::mem::discriminant(&self.provider_setup.action);
        let registration = self.provider_setup.apply(message);
        if std::mem::discriminant(&self.provider_setup.action) != before {
            self.announce_provider_action();
        }
        if let Some(registration) = registration {
            self.send(registration, cx);
        }
        handled
    }

    /// Credential progress and results arrive as toasts; a device code stays on the page
    /// because it is needed there.
    fn announce_provider_action(&mut self) {
        let (tone, message) = match &self.provider_setup.action {
            ProviderAction::Idle | ProviderAction::DeviceCode { .. } => return,
            ProviderAction::Sending => {
                (Tone::Info, "Sending the credential to the gateway…".into())
            }
            ProviderAction::Saved(label) => (
                Tone::Success,
                format!("{label} is configured on the gateway."),
            ),
            ProviderAction::StartingLogin(label) => {
                (Tone::Info, format!("Starting {label} sign-in…"))
            }
            ProviderAction::LoginFinished(label) => {
                (Tone::Success, format!("{label} is ready on the gateway."))
            }
            ProviderAction::Failed(message) => (Tone::Error, message.to_string()),
        };
        self.announce(tone, message);
    }

    /// Opens a new setup's page once the gateway lists it.
    pub(in crate::ui) fn provider_registered(
        &mut self,
        request_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.provider_setup.requests.remove(request_id);
        let Some(editor) = self.provider_setup.editor.as_mut() else {
            return;
        };
        let Some(live) = self.client.state.gateway.as_ref().and_then(|gateway| {
            gateway
                .provider_instances
                .iter()
                .find(|record| record.selection.instance == editor.selection.instance)
        }) else {
            return;
        };
        if editor
            .saving
            .as_ref()
            .is_some_and(|(id, _)| id.as_ref() == request_id)
            && let Some((_, submitted)) = editor.saving.take()
            && editor.form(cx, |g| g.dirty(cx)).as_ref() == Ok(&submitted)
        {
            editor.reload(live, submitted.config, window, cx);
        }
        if editor.is_new {
            editor.is_new = false;
            let id = editor.selection.instance.clone(); // rules-allow: tabs own their ID while the editor remains open
            self.open_page(PageTab::Provider(id), window, cx);
        }
    }

    pub(in crate::ui) fn provider_record(&self, id: &str) -> Option<&ProviderInstance> {
        self.client.state.gateway.as_ref().and_then(|gateway| {
            gateway
                .provider_instances
                .iter()
                .find(|provider| provider.selection.instance == id)
        })
    }

    /// Opens setup `id`'s first model group with model row `expand` open and, optionally,
    /// one more local model; nothing is sent to the gateway.
    #[cfg(feature = "snapshot")]
    pub(in crate::ui) fn snapshot_model_rows(
        &mut self,
        id: &str,
        expand: Option<usize>,
        extra: Option<(&str, &str)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.render_provider(id, window, cx);
        if let Some(editor) = &mut self.provider_setup.editor
            && let Some(group) = editor.groups.first_mut()
        {
            let part = ProviderPart::Models(group.schema.kind);
            if let Some((id, _)) = extra {
                group.add(id, window, cx);
            }
            if let Some(index) = expand
                && let Some(model) = group.models.get_mut(index)
            {
                model.open = true;
            }
            self.open_page(PageTab::ProviderPart(id.to_owned(), part), window, cx);
        }
    }

    fn provider_definition(&self, service: &str) -> Option<&ProviderStatus> {
        self.client.state.gateway.as_ref().and_then(|gateway| {
            gateway
                .providers
                .iter()
                .find(|provider| provider.provider == service)
        })
    }

    fn provider_usage_error(&self, id: &str) -> Option<&str> {
        self.client
            .state
            .profile
            .as_ref()?
            .provider_usage
            .iter()
            .find(|usage| usage.provider == id)?
            .error
            .as_deref()
    }

    pub(in crate::ui) fn providers_grid_actions(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let ready = self.client.link.is_ready();
        vec![
            toolbar_button("add-provider-toolbar", "Add provider", "hi.plus", cx)
                .disabled(!ready)
                .on_click(cx.listener(|_, _, window, cx| Self::add_provider_dialog(window, cx)))
                .into_any_element(),
        ]
    }

    pub(in crate::ui) fn render_providers(&self, cx: &Context<Self>) -> Page {
        let mut body = page(
            "providers",
            PageHeader::new("Providers").subtitle(
                "Model services this gateway can reach · One setup per account or endpoint",
            ),
        );
        let instances = self
            .client
            .state
            .gateway
            .as_ref()
            .map_or(&[][..], |gateway| gateway.provider_instances.as_slice());
        if instances.is_empty() {
            let add = button("add-provider-page", "Add provider")
                .primary()
                .disabled(!self.client.link.is_ready())
                .on_click(cx.listener(|_, _, window, cx| Self::add_provider_dialog(window, cx)));
            return body.child(
                EmptyState::new("hi.plugsConnected", "No provider yet")
                    .detail("Add a subscription or API provider so bots have models to use.")
                    .action(add),
            );
        }
        let mut grid = CardGrid::new();
        for record in instances {
            grid = grid.card(self.configured_provider_card(record, cx));
        }
        body = body.child(Section::new("Configured").child(grid));
        body
    }

    fn configured_provider_card(&self, record: &ProviderInstance, cx: &Context<Self>) -> Card {
        let id = &record.selection.instance;
        let definition = self.provider_definition(&record.selection.provider);
        let service = definition.map_or(record.selection.provider.as_str(), |d| d.label.as_str());
        let glyph = symbol_icon_or(definition.map(|d| &d.symbol), "hi.hardDrives");
        let card = self
            .page_card(
                PageTab::Provider(id.clone()), // rules-allow: the page tab owns the id
                SharedString::from(record.label.as_str()),
                glyph,
                cx,
            )
            .glyph_color(Accent::from(record.tint).color())
            .detail(CardDetail::Subtext(SharedString::from(service)));
        if self.provider_usage_error(id).is_some() {
            card.status(CardMark::Warning, "Needs attention")
        } else if !record.configured {
            card.status(CardMark::Warning, "Needs credential")
        } else {
            card.status(CardMark::Passed, "Configured")
        }
    }

    /// An existing setup, its editor built from the live record on first sight.
    pub(in crate::ui) fn render_provider(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        let current = self
            .provider_setup
            .editor
            .as_ref()
            .is_some_and(|editor| !editor.is_new && editor.selection.instance == id);
        if !current && !self.open_provider_editor(id, window, cx) {
            return self.provider_unavailable();
        }
        self.provider_editor(cx)
    }

    /// Starts editing the saved setup `id` from its live record, if the gateway has it.
    fn open_provider_editor(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(record) = self.provider_record(id) else {
            return false;
        };
        let Some(definition) = self.provider_definition(&record.selection.provider) else {
            return false;
        };
        let editor = ProviderDraft::new(record, definition.clone(), false, window, cx); // rules-allow: editor retains the gateway definition
        self.provider_setup.action = ProviderAction::Idle;
        self.provider_setup.editor = Some(editor);
        true
    }

    /// A setup that is not on the gateway yet.
    pub(in crate::ui) fn render_provider_draft(
        &mut self,
        service: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Page {
        let current = self
            .provider_setup
            .editor
            .as_ref()
            .is_some_and(|editor| editor.is_new && editor.definition.provider == service);
        if !current {
            let definition = self.provider_definition(service).cloned(); // rules-allow: the editor keeps its own snapshot of the provider
            let Some(definition) = definition else {
                return self.provider_unavailable();
            };
            let record = new_record(&definition);
            self.provider_setup.action = ProviderAction::Idle;
            self.provider_setup.editor =
                Some(ProviderDraft::new(&record, definition, true, window, cx));
        }
        self.provider_editor(cx)
    }

    fn provider_unavailable(&self) -> Page {
        let empty = if self.client.state.gateway.is_none() {
            EmptyState::new("hi.plugsConnected", "Loading provider").loading()
        } else {
            EmptyState::new("hi.plugsConnected", "Provider unavailable")
                .detail("It is no longer configured on this gateway.")
        };
        page("provider", PageHeader::new("Provider")).child(empty)
    }

    pub(in crate::ui) fn add_provider_dialog(window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let dialog = dialog.title(heading("Add provider")).w(width::DIALOG);
            let Some(workspace) = view.upgrade() else {
                return dialog;
            };
            let Some(gateway) = &workspace.read(cx).client.state.gateway else {
                return dialog;
            };
            let mut content = div()
                .id("provider-services")
                .max_h(height::DIALOG_LIST_MAX)
                .pt(space::S)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(space::L);
            for (auth, title) in [
                (ProviderAuthKind::DeviceCode, "Subscription providers"),
                (ProviderAuthKind::ApiKey, "API providers"),
            ] {
                let tiles = gateway
                    .providers
                    .iter()
                    .filter(|d| d.auth == auth)
                    .map(|definition| {
                        let service = SharedString::from(definition.provider.as_str());
                        Card::new(
                            SharedString::clone(&service),
                            definition.label.as_str(),
                            symbol_icon_or(Some(&definition.symbol), "hi.hardDrives"),
                        )
                        .detail(CardDetail::Subtext(definition.description.as_str().into()))
                        .on_click(window.listener_for(
                            &workspace,
                            move |this, _, window, cx| {
                                window.close_dialog(cx);
                                this.open_page(
                                    PageTab::ProviderDraft(service.to_string()),
                                    window,
                                    cx,
                                );
                            },
                        ))
                    });
                content = content.child(Section::new(title).child(CardGrid::paired(tiles)));
            }
            dialog.child(content)
        });
    }

    /// Sends the credential first when a key was entered, then the registration.
    fn save_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.provider_setup.editor else {
            return;
        };
        let registration = match editor.registration(cx) {
            Ok(Some(registration)) => registration,
            Ok(None) => return,
            Err(error) => {
                self.report(error);
                cx.notify();
                return;
            }
        };
        let key = editor.api_key.read(cx).value().trim().to_owned();
        let ClientMessage::SaveProviderForm { request_id, form } = &registration else {
            return;
        };
        editor.saving = Some((Arc::clone(request_id), form.clone())); // rules-allow: remember the submitted form so a late ACK preserves newer edits
        let config = &form.config;
        if key.is_empty() || editor.definition.auth == ProviderAuthKind::DeviceCode {
            self.provider_setup.requests.insert(Arc::clone(request_id));
            self.send(registration, cx);
            return;
        }
        let id = crate::gateway::request_id();
        let instance = config.instance.clone(); // rules-allow: the credential request and the pending registration each own it
        let provider = config.provider.clone(); // rules-allow: the credential request and the pending registration each own it
        let base_url = config
            .base_url
            .as_ref()
            .map(mobius::backend::model::provider::BaseUrl::share);
        let message = ClientMessage::SetProviderCredential {
            request_id: Arc::clone(&id),
            instance,
            provider,
            base_url,
            api_key: key,
            expires_at: None,
        };
        editor
            .api_key
            .update(cx, |input, cx| input.set_value("", window, cx));
        let setup = &mut self.provider_setup;
        setup.pending.insert(Arc::clone(&id), registration);
        setup.requests.insert(id);
        setup.action = ProviderAction::Sending;
        self.announce_provider_action();
        self.send(message, cx);
    }

    fn start_provider_login(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.provider_setup.editor else {
            return;
        };
        let registration = match editor.registration(cx) {
            Ok(Some(registration)) => registration,
            Ok(None) => return,
            Err(error) => {
                self.report(error);
                cx.notify();
                return;
            }
        };
        let id = crate::gateway::request_id();
        let provider = editor.definition.provider.clone(); // rules-allow: the editor keeps its definition
        let label = editor.definition.label.clone(); // rules-allow: the editor keeps its definition
        let setup = &mut self.provider_setup;
        setup.action = ProviderAction::StartingLogin(label);
        setup.pending.insert(Arc::clone(&id), registration);
        setup.requests.insert(Arc::clone(&id));
        self.announce_provider_action();
        self.send(
            ClientMessage::StartProviderLogin {
                request_id: id,
                provider,
            },
            cx,
        );
    }

    fn remove_provider_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.provider_setup.editor else {
            return;
        };
        let id = editor.selection.instance.clone(); // rules-allow: the 'static confirm callback owns the id
        self.confirm_destructive(
            format!(
                "Remove {}?",
                self.provider_record(&id).map_or(id.as_str(), |r| &r.label)
            ),
            "This removes the provider setup from the gateway. This cannot be undone.",
            "Remove provider",
            window,
            cx,
            move |this, window, cx| {
                this.send(
                    ClientMessage::RemoveProvider {
                        request_id: crate::gateway::request_id(),
                        instance: id.clone(), // rules-allow: the confirm callback can run again and keeps its id
                    },
                    cx,
                );
                this.open_page(PageTab::Providers, window, cx);
            },
        );
    }
}

/// A fresh setup of `definition` with its default model and endpoint.
fn new_record(definition: &ProviderStatus) -> ProviderInstance {
    let model = definition.default_model();
    ProviderInstance {
        model_groups: definition.model_groups.clone(), // rules-allow: a new setup owns its editable copy of the gateway definition
        label: definition.label.clone(), // rules-allow: the new setup owns its copy of the provider defaults
        tint: ProviderTint::default(),
        configured: false,
        credential_hint: None,
        selection: ProviderConfig {
            instance: uuid::Uuid::new_v4().to_string(),
            provider: definition.provider.clone(), // rules-allow: the new setup owns its copy of the provider defaults
            model: model.map_or_else(String::new, |model| model.id.clone()), // rules-allow: the new setup owns its copy of the provider defaults
            base_url: Some(definition.default_base_url.clone()), // rules-allow: the new setup owns its copy of the provider defaults
            endpoint_auth: ProviderEndpointAuth::ProviderDefault,
            reasoning_effort: model.and_then(|model| model.default_reasoning.clone()), // rules-allow: the new setup owns its copy of the provider defaults
            web_search: Default::default(),
            service_tier: None,
            tool_discovery: None,
        },
        models: Vec::new(),
        operator_managed: false,
        tool_discovery: model.map_or(definition.tool_discovery, |model| model.tool_discovery),
    }
}

impl Workspace {
    /// The Providers list (WP5): Add provider, then each setup.
    /// Add provider, then each provider setup.
    pub(in crate::ui) fn provider_rows(&self, cx: &Context<Self>) -> Vec<SidebarRow> {
        let mut rows = vec![
            SidebarRow::new("add-provider", "Add provider")
                .leading(Leading::glyph("hi.plus"))
                .disabled(!self.client.link.is_ready())
                .on_click(cx.listener(|_, _, window, cx| Self::add_provider_dialog(window, cx))),
        ];
        let Some(gateway) = &self.client.state.gateway else {
            return rows;
        };
        for record in &gateway.provider_instances {
            let id = &record.selection.instance;
            let definition = self.provider_definition(&record.selection.provider);
            let service =
                definition.map_or(record.selection.provider.as_str(), |d| d.label.as_str());
            let page = PageTab::Provider(id.clone()); // rules-allow: the page tab owns the id
            let children = self.submenu_rows(&page, cx);
            let mut row = self
                .page_row(
                    format!("provider:{id}"),
                    record.label.as_str(),
                    Leading::Gutter,
                    page,
                    cx,
                )
                .meta(service);
            if self.provider_usage_error(id).is_some() {
                row = row.status(icon("hi.warning", &palette(cx)).size(glyph::MARK));
            } else if !record.configured {
                row = row.status(icon("hi.key", &palette(cx)).size(glyph::MARK));
            }
            rows.push(row);
            rows.extend(children);
        }
        if let Some(editor) = self
            .provider_setup
            .editor
            .as_ref()
            .filter(|editor| editor.is_new)
            && let Some(parent) = self.provider_grid(&editor.selection.instance)
            && self.submenu_open(&parent)
        {
            let children = self.submenu_rows(&parent, cx);
            rows.push(self.page_row(
                "draft-provider",
                editor.definition.label.as_str(),
                Leading::Gutter,
                parent,
                cx,
            ));
            rows.extend(children);
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::{ProviderAction, ProviderSetup};
    use mobius_gateway::wire::{ClientMessage, ServerMessage};

    #[test]
    fn provider_registration_requires_its_own_credential_confirmation() {
        let mut setup = ProviderSetup::default();
        setup.pending.insert(
            "expected".into(),
            ClientMessage::ListSessions {
                request_id: "registration".into(),
            },
        );
        let confirmation = |id: &str| ServerMessage::ProviderCredentialSaved {
            request_id: id.into(),
            instance: "provider".into(),
            provider: "provider".into(),
        };
        assert!(setup.apply(&confirmation("unrelated")).is_none());
        assert!(setup.apply(&confirmation("expected")).is_some());
        assert!(setup.apply(&confirmation("expected")).is_none());
        assert_eq!(setup.action, ProviderAction::Saved(String::new()));
    }
}
