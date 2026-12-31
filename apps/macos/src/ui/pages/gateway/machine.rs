//! One gateway machine: its connection, pairing codes and the explicit Connect action.

use super::*;
use crate::ui::primitives::CardSwitch;

impl Workspace {
    pub(super) fn machine_page(&self, gateway: &GatewayRef, cx: &Context<Self>) -> Page {
        let active = self.is_current(gateway);
        let endpoint = match gateway {
            GatewayRef::Local => self.local_endpoint(),
            GatewayRef::Saved(endpoint) => Some(endpoint.as_str()),
        };
        let subtitle = if active {
            self.gateway_summary()
        } else {
            format!("{} · Not connected", self.gateway_display_name(gateway))
        };
        let mut body = page(
            SharedString::from(format!("gateway:{}", gateway.label())),
            PageHeader::new("Gateway").subtitle(subtitle),
        );
        let ready = active && self.client.link.is_ready();
        body = body
            .child(Section::new("Connection").child(self.connection_group(endpoint, active, cx)));
        if ready {
            // Another device reaches the local gateway over its tunnel, not loopback.
            let address = match gateway {
                GatewayRef::Local => crate::gateway::local::public_endpoint()
                    .map(Cow::Owned)
                    .or_else(|| endpoint.map(Cow::Borrowed)),
                GatewayRef::Saved(endpoint) => Some(Cow::Borrowed(endpoint.as_str())),
            };
            body = body
                .child(self.gateway_cards(cx))
                .child(self.pairing_section(address.as_deref(), cx));
        }
        body
    }

    /// The connected gateway's own pages, one card each with what it holds now; a record
    /// still loading shows the running mark instead.
    pub(in crate::ui::pages) fn gateway_cards(&self, cx: &Context<Self>) -> CardGrid {
        let state = &self.client.state;
        let card = |title: &'static str, glyph: &'static str, page: GatewayPage| {
            self.page_card(PageTab::Gateway(page), title, glyph, cx)
        };
        let loaded = |card: Card, subtext: Option<String>| match subtext {
            Some(subtext) => card.detail(CardDetail::Subtext(subtext.into())),
            None => card.status(CardMark::Running, "Checking this host"),
        };
        let auto = state.gateway.as_ref().map(|gateway| {
            if gateway.agent_catalog.auto_routing.targets.is_empty() {
                "Off"
            } else {
                "Auto"
            }
        });
        let dictation = state.gateway.as_ref().map(|gateway| {
            let dictation = &gateway.agent_catalog.dictation;
            dictation
                .choices
                .iter()
                .find(|choice| choice.target == dictation.selection)
                .map_or_default(mobius_gateway::wire::DictationChoice::display)
        });
        let devices = state
            .clients
            .as_ref()
            .map(|(_, clients)| match clients.len() {
                0 => "None paired".into(),
                count => format!("{count} paired"),
            });
        let github = state.git_credential.as_ref().map(|(found, _)| {
            if *found {
                "1 credential"
            } else {
                "No credential"
            }
            .to_owned()
        });
        let identities = state
            .ssh_identities
            .as_ref()
            .map(|identities| match identities.len() {
                0 => "No identities".into(),
                count => counted(count, "identity", "identities"),
            });
        let routing = card("Auto routing", "hi.split", GatewayPage::Routing);
        let bot_swarm = match state
            .gateway
            .as_ref()
            .map(|gateway| gateway.agent_catalog.bot_swarm)
        {
            Some(enabled) => Card::new("gateway:bot-swarm", "Bot swarm", "hi.user-group-02")
                .detail(CardDetail::Switch(CardSwitch::new(
                    enabled,
                    cx.listener(|this, on: &bool, _, cx| {
                        this.send(
                            ClientMessage::ConfigureBotSwarm {
                                request_id: crate::gateway::request_id(),
                                enabled: *on,
                            },
                            cx,
                        );
                    }),
                ))),
            None => Card::new("gateway:bot-swarm", "Bot swarm", "hi.user-group-02")
                .status(CardMark::Running, "Checking this host"),
        };
        CardGrid::new()
            .card(loaded(routing, auto.map(str::to_owned)))
            .card(loaded(
                card("Dictation", "hi.mic01", GatewayPage::Dictation),
                dictation,
            ))
            .card(bot_swarm)
            .card(loaded(
                card("Paired devices", "hi.smartPhone01", GatewayPage::Devices),
                devices,
            ))
            .card(loaded(
                card("GitHub", "hi.github", GatewayPage::GitHub),
                github,
            ))
            .card(loaded(
                card("SSH identities", "hi.fingerprint", GatewayPage::Ssh),
                identities,
            ))
    }

    fn connection_group(&self, endpoint: Option<&str>, active: bool, cx: &Context<Self>) -> Group {
        let p = self.palette;
        let mut group = Group::new();
        if active {
            let indicator = self.connection_indicator();
            let color = indicator.tone.color(&p);
            let status = Row::new("gateway-status", "Status").control(status_label(
                color,
                indicator.label,
                cx,
            ));
            let subtitle = indicator
                .detail
                .or_else(|| (!self.client.link.is_ready()).then(|| self.link_label()));
            group = group.child(match subtitle {
                Some(subtitle) => status.subtitle(subtitle),
                None => status,
            });
        }
        if let Some(endpoint) = endpoint {
            group = group
                .child(
                    Row::new("gateway-endpoint", "Endpoint")
                        .mono(endpoint.to_owned())
                        .control(copy_button("copy-endpoint", "Copy endpoint", endpoint, cx)),
                )
                .child(Row::new("gateway-transport", "Transport").value(transport(endpoint)));
        }
        if let Some(ready) = self.client.state.gateway.as_ref().filter(|_| active) {
            group = group
                .child(Row::new("gateway-version", "Version").mono(&ready.gateway_version))
                .child(
                    Row::new("gateway-wire", "Wire")
                        .mono(format!("wire-{}", mobius_gateway::wire::WIRE)),
                )
                .child(Row::new("gateway-bots", "Bots").value(ready.bots.len().to_string()))
                .child(
                    Row::new("gateway-chats", "Chats")
                        .value(self.client.state.sessions.len().to_string()),
                )
                .child(
                    Row::new("gateway-limit", "Active chat limit")
                        .value(ready.max_active_sessions.to_string()),
                );
        }
        group
    }

    fn pairing_section(&self, endpoint: Option<&str>, cx: &Context<Self>) -> Section {
        let mut group = Group::new()
            .footer("Enter the address and a fresh code on the other device to pair it.");
        if let Some(endpoint) = endpoint {
            group = group.child(
                Row::new("pair-address", "Address")
                    .mono(endpoint.to_owned())
                    .control(copy_button("copy-address", "Copy address", endpoint, cx)),
            );
        }
        let now = chrono::Utc::now().timestamp();
        match self
            .client
            .state
            .pairing_code
            .as_ref()
            .filter(|(_, expires)| *expires > now)
        {
            Some((code, expires)) => {
                let minutes = (*expires - now + 59) / 60;
                group = group.child(
                    Row::new("pair-code", "Code")
                        .subtitle(format!("Expires in {minutes} min"))
                        .mono(code.to_owned())
                        .control(copy_button("copy-pairing-code", "Copy code", code, cx)),
                );
            }
            // The page's one next step: creating the code the other device will enter.
            None => {
                group = group.child(
                    Row::new("pair-code", "Code")
                        .subtitle("Valid for a few minutes once created.")
                        .control(
                            settings_button("create-pairing-code", "New code")
                                .primary()
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.create_pairing_code(cx)),
                                ),
                        ),
                );
            }
        }
        Section::new("Pair another device").child(group)
    }

    /// Redraws every 30 seconds while a pairing code is valid, so its expiry stays current.
    pub(super) fn tick_pairing_code(&mut self, cx: &Context<Self>) {
        self.config.pairing_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(30))
                    .await;
                let valid = this.update(cx, |this, cx| {
                    cx.notify();
                    this.pairing_code_valid()
                });
                if !valid.unwrap_or(false) {
                    break;
                }
            }
        }));
    }
}

fn copy_text(text: &str) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let text = text.to_owned();
    move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())) // rules-allow: every clipboard write takes its own String
}

pub(super) fn copy_button(id: &'static str, label: &'static str, text: &str, cx: &App) -> Button {
    inline_button(id, label, "hi.copy", cx).on_click(copy_text(text))
}
