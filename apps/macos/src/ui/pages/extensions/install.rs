//! Add connector dialog (MCP URL or Git URL) and generic auth-spec-driven Connect dialogs.

use super::super::bots::{Pending, dialog_heading};
use super::*;
use super::{DEFAULT_GLYPH, connector_glyph};
use crate::host::platform::CloudCatalogEntry;
use crate::ui::primitives::{Card, CardDetail, CardGrid, live_field};
use mobius_gateway::wire::{ConnectorAuthSpec, ConnectorOauthClientMode, ConnectorSpec};

fn looks_like_git_source(source: &str) -> bool {
    let trimmed = source.trim();
    std::path::Path::new(trimmed)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("git"))
        || trimmed.contains("github.com/")
        || trimmed.contains("gitlab.com/")
        || trimmed.contains("bitbucket.org/")
}

fn slug_from_url(raw: &str) -> String {
    let host = raw
        .split_once("://")
        .map_or(raw, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or("mcp")
        .split(':')
        .next()
        .unwrap_or("mcp")
        .trim_start_matches("mcp.")
        .trim_start_matches("api.");
    let label = host.split('.').next().unwrap_or("mcp");
    let mut slug = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "mcp".to_owned()
    } else {
        slug.chars().take(48).collect()
    }
}

impl Workspace {
    /// Provider-style Add Connector picker: Cloud catalog options (for paid Cloud) + Custom setup at the end.
    pub(in crate::ui) fn add_connector_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.maybe_refresh_cloud_extensions();
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let dialog = dialog.title(heading("Add connector")).w(width::DIALOG);
            let Some(workspace) = view.upgrade() else {
                return dialog;
            };
            let state = workspace.read(cx);
            let ready = state.client.link.is_ready();
            let loading_cloud = !state.config.cloud_loaded && state.cloud_plan_unknown();
            let has_cloud = state.config.cloud.signed_in && state.config.cloud.subscribed;
            let p = state.palette;
            let mut content = div()
                .id("connector-services")
                .max_h(height::DIALOG_LIST_MAX)
                .pt(space::S)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(space::L);
            let mut tiles: Vec<Card> = Vec::new();
            if loading_cloud || (has_cloud && state.config.cloud_extensions.is_empty()) {
                content = content.child(
                    div()
                        .px(space::XXS)
                        .typography(Type::Caption)
                        .text_color(p.muted)
                        .child("Loading möbius Cloud connectors…"),
                );
            } else if has_cloud {
                let available: Vec<Arc<CloudCatalogEntry>> = state
                    .config
                    .cloud_extensions
                    .iter()
                    .filter(|item| !state.catalog_entry_installed(item))
                    .map(Arc::clone)
                    .collect();
                for is_connector in [true, false] {
                    for entry in available
                        .iter()
                        .filter(|item| item.spec.is_some() == is_connector)
                        .map(Arc::clone)
                    {
                        let glyph = connector_glyph(entry.symbol.as_ref());
                        let icon_url = entry
                            .icon_url
                            .as_deref()
                            .map(|url| gpui::SharedUri::from(url.to_owned()));
                        let detail: SharedString = if entry.description.is_empty() {
                            "Add".into()
                        } else {
                            SharedString::from(Arc::clone(&entry.description))
                        };
                        let id = SharedString::from(format!("catalog:{}", entry.id));
                        let name = SharedString::from(Arc::clone(&entry.name));
                        tiles.push(
                            Card::new(id, name, glyph)
                                .icon_url(icon_url)
                                .disabled(!ready)
                                .detail(CardDetail::Subtext(detail))
                                .on_click(window.listener_for(
                                    &workspace,
                                    move |this, _, window, cx| {
                                        window.close_dialog(cx);
                                        this.install_catalog_entry(&entry, cx);
                                    },
                                )),
                        );
                    }
                }
            }
            tiles.push(
                Card::new("custom-connector", "Custom connector", DEFAULT_GLYPH)
                    .disabled(!ready)
                    .detail(CardDetail::Subtext("Remote MCP or Git URL".into()))
                    .on_click(window.listener_for(&workspace, |this, _, window, cx| {
                        window.close_dialog(cx);
                        this.install_dialog("", window, cx);
                    })),
            );
            content = content.child(CardGrid::paired(tiles));
            dialog.child(content)
        });
    }

    /// Add connector dialog: accepts a remote HTTPS MCP URL or an HTTPS Git package URL.
    pub(in crate::ui) fn install_dialog(
        &self,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = live_field(
            source,
            "https://mcp.linear.app/mcp or https://github.com/owner/repo.git",
            window,
            cx,
        );
        let view = cx.entity().downgrade();
        let epoch = self.client.epoch;
        let focus = Entity::clone(&input);
        window.open_dialog(cx, move |dialog, _, cx| {
            let p = *cx.global::<crate::ui::theme::Palette>();
            let ready = view.upgrade().is_some_and(|view| view.read(cx).gateway_dialog_ready(epoch));
            let enabled = ready && !input.read(cx).value().trim().is_empty();
            let (view, input) = (WeakEntity::clone(&view), Entity::clone(&input));
            dialog
                .w(width::DIALOG)
                .child(
                    dialog_body()
                        .child(dialog_heading(
                            "hi.squaresFour",
                            "Add connector",
                            "Remote MCP or Git URL",
                            &p,
                        ))
                        .child(text_field(&input).aria_label("Connector URL"))
                        .child(div().typography(Type::Caption).text_color(p.muted).child(
                            "Enter a remote HTTPS Streamable HTTP MCP endpoint (OAuth 2.1) or an HTTPS Git package URL.",
                        )),
                )
                .map(|dialog| {
                    dialog_actions(dialog, "Add", enabled, move |_, cx| {
                        let source: Arc<str> = input.read(cx).value().trim().into();
                        view.update(cx, |this, cx| {
                            this.submit_gateway_dialog(epoch, cx, |this, cx| {
                                let request_id = crate::gateway::request_id();
                                let message = if looks_like_git_source(&source) {
                                    ClientMessage::InstallExtension {
                                        request_id: Arc::clone(&request_id),
                                        source: source.to_string(),
                                        reference: None,
                                        subdirectory: None,
                                    }
                                } else {
                                    let name = slug_from_url(&source);
                                    ClientMessage::InstallConnector {
                                        request_id: Arc::clone(&request_id),
                                        spec: Box::new(ConnectorSpec {
                                            name,
                                            label: None,
                                            description: source.to_string(),
                                            symbol: None,
                                            icon_url: None,
                                            mcp_url: Some(Arc::clone(&source)),
                                            auth: ConnectorAuthSpec::Oauth2 {
                                                group: None,
                                                client_mode: ConnectorOauthClientMode::Dcr,
                                                client_id: None,
                                                authorization_url: None,
                                                token_url: None,
                                                scopes: Vec::new(),
                                                extra_params: Default::default(),
                                                setup_url: None,
                                                setup_instructions: None,
                                            },
                                            skills: Vec::new(),
                                            trigger: None,
                                            webhook_provision: None,
                                            recipe: None,
                                        }),
                                    }
                                };
                                this.track_bots_request(
                                    request_id,
                                    Pending::Install(source.to_string()),
                                    message,
                                    cx,
                                )
                            })
                        })
                        .unwrap_or(false)
                    })
                })
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |input, cx| input.focus(window, cx));
        });
    }

    /// Generic Connect handler driven purely by `ExtensionRecord.auth` (zero per-connector branching).
    pub(super) fn connect_extension_action(
        &mut self,
        id: &Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(extension) = self.extension(id) else {
            return;
        };
        let force_cloud_callback = matches!(
            &*extension.auth,
            ConnectorAuthSpec::Oauth2 {
                client_mode: ConnectorOauthClientMode::CloudRelay,
                ..
            }
        );
        let remote_redirect_uri = self.remote_oauth_redirect_uri(force_cloud_callback);
        match &*extension.auth {
            ConnectorAuthSpec::None => {}
            ConnectorAuthSpec::Oauth2 {
                client_mode: ConnectorOauthClientMode::Dcr | ConnectorOauthClientMode::CloudRelay,
                ..
            } => {
                let request_id = crate::gateway::request_id();
                self.send(
                    ClientMessage::ConnectExtension {
                        request_id,
                        id: Arc::clone(id),
                        secret: None,
                        client_id: None,
                        client_secret: None,
                        redirect_uri: remote_redirect_uri,
                        webhook_secret: None,
                    },
                    cx,
                );
            }
            ConnectorAuthSpec::Bearer {
                label,
                setup_instructions,
                ..
            } => {
                let title = extension
                    .label
                    .as_ref()
                    .map_or_else(|| Arc::clone(&extension.name), Arc::clone);
                let field_label = label
                    .as_ref()
                    .map_or_else(|| Arc::from("Token"), Arc::clone);
                let note = setup_instructions.as_ref().map(Arc::clone);
                self.connect_bearer_dialog(Arc::clone(id), title, field_label, note, window, cx);
            }
            ConnectorAuthSpec::Oauth2 {
                client_mode: ConnectorOauthClientMode::UserProvided,
                setup_instructions,
                ..
            } => {
                let title = extension
                    .label
                    .as_ref()
                    .map_or_else(|| Arc::clone(&extension.name), Arc::clone);
                let note = setup_instructions.as_ref().map(Arc::clone);
                self.connect_oauth_client_dialog(
                    Arc::clone(id),
                    title,
                    note,
                    remote_redirect_uri,
                    window,
                    cx,
                );
            }
        }
    }

    fn remote_oauth_redirect_uri(&self, force_cloud: bool) -> Option<String> {
        if !force_cloud && !self.on_cloud_gateway() {
            return None;
        }
        let cloud = crate::host::platform::cloud_config()?;
        let base = cloud
            .api
            .as_deref()
            .unwrap_or(&cloud.site)
            .trim_end_matches('/');
        Some(format!("{base}/api/oauth/connectors/callback"))
    }

    fn connect_bearer_dialog(
        &self,
        id: Arc<str>,
        title: Arc<str>,
        field_label: Arc<str>,
        note: Option<Arc<str>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = live_field("", field_label.as_ref(), window, cx);
        let view = cx.entity().downgrade();
        let epoch = self.client.epoch;
        let focus = Entity::clone(&input);
        window.open_dialog(cx, move |dialog, _, cx| {
            let p = *cx.global::<crate::ui::theme::Palette>();
            let ready = view
                .upgrade()
                .is_some_and(|view| view.read(cx).gateway_dialog_ready(epoch));
            let enabled = ready && !input.read(cx).value().trim().is_empty();
            let (view, input, id) = (
                WeakEntity::clone(&view),
                Entity::clone(&input),
                Arc::clone(&id),
            );
            let mut body = dialog_body()
                .child(dialog_heading(
                    "hi.plugsConnected",
                    format!("Connect {title}"),
                    SharedString::from(Arc::clone(&field_label)),
                    &p,
                ))
                .child(text_field(&input).aria_label(SharedString::from(Arc::clone(&field_label))));
            if let Some(note) = note.as_ref() {
                body = body.child(
                    div()
                        .typography(Type::Caption)
                        .text_color(p.muted)
                        .child(SharedString::from(Arc::clone(note))),
                );
            }
            dialog.w(width::DIALOG).child(body).map(|dialog| {
                dialog_actions(dialog, "Connect", enabled, move |_, cx| {
                    let secret = input.read(cx).value().trim().to_owned();
                    view.update(cx, |this, cx| {
                        this.submit_gateway_dialog(epoch, cx, |this, cx| {
                            let request_id = crate::gateway::request_id();
                            this.send(
                                ClientMessage::ConnectExtension {
                                    request_id,
                                    id: Arc::clone(&id),
                                    secret: Some(secret),
                                    client_id: None,
                                    client_secret: None,
                                    redirect_uri: None,
                                    webhook_secret: None,
                                },
                                cx,
                            );
                            true
                        })
                    })
                    .unwrap_or(false)
                })
            })
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |input, cx| input.focus(window, cx));
        });
    }

    fn connect_oauth_client_dialog(
        &self,
        id: Arc<str>,
        title: Arc<str>,
        note: Option<Arc<str>>,
        redirect_uri: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client_id_input = live_field(
            "",
            "OAuth Client ID (leave blank to reuse saved)",
            window,
            cx,
        );
        let client_secret_input = live_field("", "OAuth Client Secret (optional)", window, cx);
        let view = cx.entity().downgrade();
        let epoch = self.client.epoch;
        let focus = Entity::clone(&client_id_input);
        let redirect_uri: Option<Arc<str>> = redirect_uri.map(Into::into);
        window.open_dialog(cx, move |dialog, _, cx| {
            let p = *cx.global::<crate::ui::theme::Palette>();
            let ready = view
                .upgrade()
                .is_some_and(|view| view.read(cx).gateway_dialog_ready(epoch));
            let (view, cid, csec, id) = (
                WeakEntity::clone(&view),
                Entity::clone(&client_id_input),
                Entity::clone(&client_secret_input),
                Arc::clone(&id),
            );
            let redirect = redirect_uri.as_ref().map(Arc::clone);
            let mut body = dialog_body()
                .child(dialog_heading(
                    "hi.plugsConnected",
                    format!("Connect {title}"),
                    "OAuth client",
                    &p,
                ))
                .child(text_field(&cid).aria_label("OAuth Client ID"))
                .child(text_field(&csec).aria_label("OAuth Client Secret"));
            if let Some(note) = note.as_ref() {
                body = body.child(
                    div()
                        .typography(Type::Caption)
                        .text_color(p.muted)
                        .child(SharedString::from(Arc::clone(note))),
                );
            }
            dialog.w(width::DIALOG).child(body).map(|dialog| {
                dialog_actions(dialog, "Sign in", ready, move |_, cx| {
                    let client_id = {
                        let v = cid.read(cx).value();
                        let t = v.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    };
                    let client_secret = {
                        let v = csec.read(cx).value();
                        let t = v.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    };
                    view.update(cx, |this, cx| {
                        this.submit_gateway_dialog(epoch, cx, |this, cx| {
                            let request_id = crate::gateway::request_id();
                            this.send(
                                ClientMessage::ConnectExtension {
                                    request_id,
                                    id: Arc::clone(&id),
                                    secret: None,
                                    client_id,
                                    client_secret,
                                    redirect_uri: redirect.as_deref().map(str::to_owned),
                                    webhook_secret: None,
                                },
                                cx,
                            );
                            true
                        })
                    })
                    .unwrap_or(false)
                })
            })
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |input, cx| input.focus(window, cx));
        });
    }
}
