//! Connectors: tile-card overview (installed + paid Cloud catalog) and generic auth-driven detail page.

mod install;

use super::bots::extension_metadata;
use super::*;
use crate::host::platform::CloudCatalogEntry;
use crate::ui::primitives::{Card, CardDetail, CardGrid, CardMark, symbol_icon_or};
use mobius_gateway::wire::{
    ConnectorAuthSpec, ConnectorAuthState, ExtensionHookRecord, ExtensionKind, ExtensionRecord,
};

const UNINSTALL_COPY: &str = "The gateway will remove this connector and its stored credentials without changing saved chat selections. Per-workspace .mobius/extensions data is retained.";
const DEFAULT_GLYPH: &str = "hi.squaresFour";

/// A label above machine text worth reading character by character.
fn mono_field(label: &'static str, value: impl Into<SharedString>, muted: Hsla) -> StackedField {
    StackedField::new(label).control(
        div()
            .typography(Type::Mono)
            .text_color(muted)
            .child(value.into()),
    )
}

fn display_title(extension: &ExtensionRecord) -> Arc<str> {
    extension
        .label
        .as_ref()
        .map_or_else(|| Arc::clone(&extension.name), Arc::clone)
}

fn connector_glyph(symbol: Option<&mobius::protocol::FrontendSymbol>) -> &'static str {
    symbol_icon_or(symbol, DEFAULT_GLYPH)
}

impl Workspace {
    pub(in crate::ui) fn set_cloud_extensions(&mut self, extensions: Vec<CloudCatalogEntry>) {
        self.config.cloud_extensions = extensions.into_iter().map(Arc::new).collect();
    }

    pub(in crate::ui) fn maybe_refresh_cloud_extensions(&self) {
        if self.config.cloud.signed_in
            && self.config.cloud.subscribed
            && self.config.cloud_extensions.is_empty()
        {
            self.native
                .cloud(crate::host::platform::CloudAction::RefreshExtensions);
        }
    }

    pub(in crate::ui) fn complete_connector_oauth(
        &mut self,
        connector_id: String,
        state: String,
        code: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(err) = error.filter(|e| !e.is_empty()) {
            self.report(format!("Sign-in did not complete: {err}"));
            return;
        }
        let Some(code) = code.filter(|c| !c.is_empty()) else {
            return;
        };
        let request_id = crate::gateway::request_id();
        self.send(
            ClientMessage::CompleteExtensionAuth {
                request_id,
                id: connector_id.into(),
                state,
                code: Some(code),
                access_token: None,
                refresh_token: None,
                expires_in_seconds: None,
            },
            cx,
        );
    }

    pub(super) fn extensions_grid_actions(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let ready = self.client.link.is_ready();
        vec![
            toolbar_button("add-connector-toolbar", "Add connector", "hi.plus", cx)
                .disabled(!ready)
                .on_click(
                    cx.listener(|this, _, window, cx| this.install_extension_dialog(window, cx)),
                )
                .into_any_element(),
        ]
    }

    /// The Connectors landing: tile cards for installed connectors and paid Cloud catalog entries.
    pub(in crate::ui) fn render_extensions(&self, cx: &Context<Self>) -> Page {
        let ready = self.client.link.is_ready();
        let mut body = page(
            "extensions",
            PageHeader::new("Connectors")
                .subtitle("Connect remote MCP services, skills, and plugins to this gateway."),
        );

        let mut installed: Vec<&ExtensionRecord> = self
            .client
            .state
            .gateway
            .as_ref()
            .map_or_default(|gateway| gateway.agent_catalog.extensions.iter().collect());
        installed.sort_by_key(|ext| display_title(ext).to_lowercase());
        if !installed.is_empty() {
            let mut installed_grid = CardGrid::new();
            for extension in installed {
                installed_grid = installed_grid.card(self.installed_connector_card(extension, cx));
            }
            body = body.child(Section::new("Installed").child(installed_grid));
        }

        // Paid Cloud catalog: only shown when signed in with an active subscription.
        let mut has_available = false;
        if self.config.cloud.signed_in && self.config.cloud.subscribed {
            let available: Vec<Arc<CloudCatalogEntry>> = self
                .config
                .cloud_extensions
                .iter()
                .filter(|item| !self.catalog_entry_installed(item))
                .map(Arc::clone)
                .collect();
            if !available.is_empty() {
                has_available = true;
                let mut catalog_grid = CardGrid::new();
                for item in available {
                    let glyph = connector_glyph(item.symbol.as_ref());
                    let icon_url = item
                        .icon_url
                        .as_deref()
                        .map(|url| gpui::SharedUri::from(url.to_owned()));
                    let entry = Arc::clone(&item);
                    let card = Card::new(
                        SharedString::from(format!("catalog:{}", item.id)),
                        SharedString::from(Arc::clone(&item.name)),
                        glyph,
                    )
                    .icon_url(icon_url)
                    .disabled(!ready)
                    .detail(CardDetail::Subtext("Add".into()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.install_catalog_entry(&entry, cx);
                    }));
                    catalog_grid = catalog_grid.card(card);
                }
                body = body.child(Section::new("Available").child(catalog_grid));
            }
        }
        if !has_available
            && self
                .client
                .state
                .gateway
                .as_ref()
                .is_none_or(|g| g.agent_catalog.extensions.is_empty())
        {
            body = body.child(
                EmptyState::new(DEFAULT_GLYPH, "No connectors installed").detail(
                    "Use the + button in the header to add a remote MCP endpoint or Git package.",
                ),
            );
        }
        body
    }

    fn catalog_entry_installed(&self, item: &CloudCatalogEntry) -> bool {
        let Some(gateway) = &self.client.state.gateway else {
            return false;
        };
        gateway.agent_catalog.extensions.iter().any(|record| {
            if let Some(spec) = item.spec.as_ref() {
                record.kind == ExtensionKind::Connector && *record.name == *spec.name
            } else if let Some(source) = item.source.as_ref() {
                *record.source == *source.url
                    && record.reference.as_deref() == source.reference.as_deref()
                    && record.subdirectory.as_deref() == source.subdirectory.as_deref()
            } else {
                false
            }
        })
    }

    fn install_catalog_entry(&mut self, item: &CloudCatalogEntry, cx: &mut Context<Self>) {
        let request_id = crate::gateway::request_id();
        if let Some(spec) = item.spec.as_ref() {
            let Ok(encoded) = serde_json::to_string(spec) else {
                return;
            };
            let Ok(owned) = serde_json::from_str::<mobius_gateway::wire::ConnectorSpec>(&encoded)
            else {
                return;
            };
            self.send(
                ClientMessage::InstallConnector {
                    request_id,
                    spec: Box::new(owned),
                },
                cx,
            );
            self.announce(Tone::Info, format!("Adding {}…", item.name));
        } else if let Some(source) = item.source.as_ref() {
            self.send(
                ClientMessage::InstallExtension {
                    request_id,
                    source: String::from(source.url.as_str()),
                    reference: source.reference.as_deref().map(str::to_owned),
                    subdirectory: source.subdirectory.as_deref().map(str::to_owned),
                },
                cx,
            );
            self.announce(Tone::Info, format!("Installing {}…", item.name));
        }
    }

    fn installed_connector_card(&self, extension: &ExtensionRecord, cx: &Context<Self>) -> Card {
        let title = display_title(extension);
        let glyph = connector_glyph(extension.symbol.as_deref());
        let icon_url = extension
            .icon_url
            .as_deref()
            .map(|url| gpui::SharedUri::from(url.to_owned()));
        let card = self
            .page_card(
                PageTab::Extension(extension.id.to_string()),
                SharedString::from(Arc::clone(&title)),
                glyph,
                cx,
            )
            .icon_url(icon_url);
        match extension.auth_state {
            ConnectorAuthState::Connected => {
                let sub = if extension.tools.is_empty() {
                    "Connected".to_owned()
                } else {
                    format!("{} tools", extension.tools.len())
                };
                card.status(CardMark::Passed, "Connected")
                    .detail(CardDetail::Subtext(sub.into()))
            }
            ConnectorAuthState::Disconnected => card
                .status(CardMark::Warning, "Needs sign-in")
                .detail(CardDetail::Subtext("Sign in".into())),
            ConnectorAuthState::NotRequired => {
                let sub = match extension.kind {
                    ExtensionKind::Plugin => "Plugin",
                    ExtensionKind::Skill => "Skill",
                    ExtensionKind::Connector => "Ready",
                };
                let card = if !extension.hooks.is_empty() && !extension.hooks_trusted {
                    card.status(CardMark::Warning, "Hooks disabled")
                } else {
                    card.status(CardMark::Passed, sub)
                };
                card.detail(CardDetail::Subtext(sub.into()))
            }
        }
    }

    pub(in crate::ui) fn render_extension(&self, id: &str, _cx: &Context<Self>) -> Page {
        let Some(extension) = self.extension(id) else {
            return page("extension", PageHeader::new("Connector unavailable")).child(
                EmptyState::new(DEFAULT_GLYPH, "Connector unavailable")
                    .detail("It is no longer installed on this gateway."),
            );
        };
        let p = self.palette;
        let title = display_title(extension);
        let mut body = page(
            SharedString::from(format!("extension:{id}")),
            PageHeader::new(title).subtitle(extension_metadata(extension)),
        );
        if !extension.description.is_empty() {
            body = body.child(
                Section::new("Description").child(Group::new().child(Row::new(
                    "extension-description",
                    Arc::clone(&extension.description),
                ))),
            );
        }

        if extension.kind == ExtensionKind::Connector || extension.mcp_url.is_some() {
            body = body.child(self.connection_section(extension));
        }

        if !extension.tools.is_empty() {
            body = body.child(Section::new("Tools").child(Group::new().children(
                extension.tools.iter().enumerate().map(|(index, tool)| {
                    Row::new(("tool", index), Arc::clone(&tool.name))
                        .subtitle(Arc::clone(&tool.description))
                        .value(if tool.read_only { "Read" } else { "Write" })
                }),
            )));
        }

        if extension.kind != ExtensionKind::Connector {
            body = body.child(Section::new("Package").child(self.package_group(extension)));
        }
        if !extension.skills.is_empty() {
            body = body.child(Section::new("Skills").child(Group::new().children(
                extension.skills.iter().enumerate().map(|(index, skill)| {
                    Row::new(("skill", index), skill.as_str()).leading(Leading::glyph("hi.sparkle"))
                }),
            )));
        }
        if !extension.hooks.is_empty() {
            let needs_trust = !extension.hooks_trusted;
            let footer = if needs_trust {
                "These shell commands run on the gateway when their matching events fire. They stay disabled until you trust them. Trust applies only to the digest above, so an update disables them again."
            } else {
                "Trusted for the digest above. An update to a different snapshot disables them until you trust it."
            };
            let mut section = Section::new("Executable hooks");
            for (index, hook) in extension.hooks.iter().enumerate() {
                section = section.child(hook_group(index, hook, p.muted));
            }
            body = body.child(
                section.child(
                    div()
                        .px(space::XXS)
                        .typography(Type::Caption)
                        .text_color(if needs_trust { p.warning_text } else { p.muted })
                        .child(footer),
                ),
            );
        }
        body
    }

    fn package_group(&self, extension: &ExtensionRecord) -> Group {
        let muted = self.palette.muted;
        let kind = extension_metadata(extension);
        let mut group = Group::new().child(
            Row::new("package-kind", "Kind")
                .value(kind.split(" · ").next().unwrap_or_default().to_owned()),
        );
        let optional = [
            ("Version", extension.version.as_ref()),
            ("Source", Some(&extension.source)),
            ("Ref", extension.reference.as_ref()),
            ("Path", extension.subdirectory.as_ref()),
        ];
        for (label, value) in optional {
            if let Some(value) = value {
                group = group.child(Row::new(label, label).value(Arc::clone(value)));
            }
        }
        group
            .child(mono_field(
                "Revision",
                Arc::clone(&extension.resolved_revision),
                muted,
            ))
            .child(mono_field("Digest", Arc::clone(&extension.digest), muted))
    }

    pub(in crate::ui) fn extension(&self, id: &str) -> Option<&ExtensionRecord> {
        self.client
            .state
            .gateway
            .as_ref()?
            .agent_catalog
            .extensions
            .iter()
            .find(|extension| *extension.id == *id)
    }

    /// The extension the Extensions landing shows, falling back to the first by name.
    #[cfg(feature = "snapshot")]
    pub(in crate::ui) fn preferred_extension_id(&self) -> Option<String> {
        if let Some(extension) = self
            .last_details()
            .and_then(|d| d.extension.as_deref())
            .and_then(|id| self.extension(id))
        {
            return Some(extension.id.to_string());
        }
        self.client.state.gateway.as_ref().and_then(|gateway| {
            gateway
                .agent_catalog
                .extensions
                .iter()
                .min_by_key(|extension| display_title(extension).to_lowercase())
                .map(|extension| extension.id.to_string())
        })
    }

    /// Remove…, Refresh/Update, Connect/Disconnect, then Trust/Untrust hooks.
    pub(super) fn extension_actions(&self, id: &str, cx: &Context<Self>) -> Vec<AnyElement> {
        let Some(extension) = self.extension(id) else {
            return Vec::new();
        };
        let ready = self.client.link.is_ready();
        let (uninstall, update) = (Arc::clone(&extension.id), Arc::clone(&extension.id));
        let name = display_title(extension);
        let refresh_label = if extension.kind == ExtensionKind::Connector {
            "Refresh tools"
        } else {
            "Update"
        };
        let mut actions = vec![
            toolbar_button("extension-uninstall", "Remove…", "hi.trash", cx)
                .disabled(!ready)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.uninstall_extension(&uninstall, &name, window, cx);
                }))
                .into_any_element(),
            toolbar_button("extension-update", refresh_label, "hi.refresh03", cx)
                .disabled(!ready)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let request_id = crate::gateway::request_id();
                    let message = ClientMessage::UpdateExtension {
                        request_id,
                        id: Arc::clone(&update),
                    };
                    this.send(message, cx);
                }))
                .into_any_element(),
        ];

        if !matches!(*extension.auth, ConnectorAuthSpec::None) {
            let conn_id = Arc::clone(&extension.id);
            match extension.auth_state {
                ConnectorAuthState::Disconnected => {
                    actions.push(
                        toolbar_button("extension-connect", "Connect", "hi.plugsConnected", cx)
                            .when(ready, |button| button.text_color(self.palette.accent))
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.connect_extension_action(&conn_id, window, cx);
                            }))
                            .into_any_element(),
                    );
                }
                ConnectorAuthState::Connected => {
                    actions.push(
                        toolbar_button("extension-disconnect", "Disconnect", "hi.x", cx)
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let request_id = crate::gateway::request_id();
                                this.send(
                                    ClientMessage::DisconnectExtension {
                                        request_id,
                                        id: Arc::clone(&conn_id),
                                    },
                                    cx,
                                );
                            }))
                            .into_any_element(),
                    );
                }
                ConnectorAuthState::NotRequired => {}
            }
        }

        if !extension.hooks.is_empty() {
            let trust = !extension.hooks_trusted;
            let (id, digest) = (Arc::clone(&extension.id), Arc::clone(&extension.digest));
            let (label, glyph) = if trust {
                ("Trust hooks", "hi.shieldCheck")
            } else {
                ("Untrust hooks", "hi.shieldOff")
            };
            actions.push(
                toolbar_button("extension-trust", label, glyph, cx)
                    .when(trust && ready, |button| {
                        button.text_color(self.palette.accent)
                    })
                    .disabled(!ready)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let request_id = crate::gateway::request_id();
                        let (id, expected_digest) = (Arc::clone(&id), Arc::clone(&digest));
                        let message = ClientMessage::TrustExtensionHooks {
                            request_id,
                            id,
                            expected_digest,
                            trusted: trust,
                        };
                        this.send(message, cx);
                    }))
                    .into_any_element(),
            );
        }
        actions
    }

    fn uninstall_extension(
        &self,
        id: &Arc<str>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Arc::clone(id);
        self.confirm_destructive(
            format!("Remove {name}?"),
            UNINSTALL_COPY,
            "Remove",
            window,
            cx,
            move |this, window, cx| {
                let request_id = crate::gateway::request_id();
                let message = ClientMessage::UninstallExtension {
                    request_id,
                    id: Arc::clone(&id),
                };
                this.send(message, cx);
                this.open_page(PageTab::Extensions, window, cx);
            },
        );
    }
    fn connection_section(&self, extension: &ExtensionRecord) -> Section {
        let p = self.palette;
        let mut group = Group::new().child(Row::new("conn-status", "Status").value(
            match extension.auth_state {
                ConnectorAuthState::Connected => "Connected",
                ConnectorAuthState::Disconnected => "Not connected",
                ConnectorAuthState::NotRequired => "Ready",
            },
        ));
        if let Some(mcp_url) = extension.mcp_url.as_ref() {
            group = group.child(mono_field("MCP endpoint", Arc::clone(mcp_url), p.muted));
        }
        if let Some(webhook_path) = extension.webhook_path.as_ref() {
            let status = if extension.webhook_connected {
                "Active (shared across Bots)"
            } else {
                "Pending connection"
            };
            group = group
                .child(Row::new("conn-webhook-state", "Webhook").value(status))
                .child(mono_field(
                    "Webhook path",
                    Arc::clone(webhook_path),
                    p.muted,
                ));
        }
        if let Some(recipe) = extension.recipe.as_ref() {
            group = group.child(
                Row::new("conn-recipe", "Automation recipe").value(Arc::clone(&recipe.label)),
            );
        }
        let setup_url = match &*extension.auth {
            ConnectorAuthSpec::Oauth2 { setup_url, .. }
            | ConnectorAuthSpec::Bearer { setup_url, .. } => setup_url.as_ref().map(Arc::clone),
            ConnectorAuthSpec::None => None,
        };
        if let Some(url) = setup_url {
            let open_url = Arc::clone(&url);
            group = group.child(
                Row::new("conn-setup-url", "Provider setup").control(
                    settings_button("conn-open-setup", "Open setup…")
                        .on_click(move |_, _, cx| cx.open_url(&open_url)),
                ),
            );
        }
        let mut section = Section::new("Connection").child(group);
        let setup_note = match &*extension.auth {
            ConnectorAuthSpec::Oauth2 {
                setup_instructions, ..
            }
            | ConnectorAuthSpec::Bearer {
                setup_instructions, ..
            } => setup_instructions.as_deref(),
            ConnectorAuthSpec::None => None,
        };
        if let Some(note) = setup_note {
            section = section.child(
                div()
                    .px(space::XXS)
                    .typography(Type::Caption)
                    .text_color(p.muted)
                    .child(note.to_owned()),
            );
        }
        section
    }
}

/// One hook's event, matcher, timeout and command; values are quoted and escaped because
/// they come from a cloned repository.
fn hook_group(index: usize, hook: &ExtensionHookRecord, muted: Hsla) -> Group {
    let matcher = hook
        .matcher
        .as_ref()
        .map_or_else(|| "Any".to_owned(), |matcher| format!("{matcher:?}"));
    Group::new()
        .child(Row::new(("hook-event", index), "Event").mono(format!("{:?}", hook.event)))
        .child(Row::new(("hook-matcher", index), "Matcher").mono(matcher))
        .child(
            Row::new(("hook-timeout", index), "Timeout").mono(format!("{}s", hook.timeout_seconds)),
        )
        .child(mono_field("Command", format!("{:?}", hook.command), muted))
}
