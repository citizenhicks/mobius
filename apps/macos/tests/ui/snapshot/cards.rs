//! The card catalogue: the primitive's variants in one grid, then every real grid in each
//! of its states. The states are fixture records fed through the pages' own card builders;
//! nothing is connected, sent or saved, and the live state comes back after each capture.

use super::Scenario;
use super::config::{custom_setup, provider_fixture, signed_in};
use super::harness::fixture;
use super::probes::{strip_after_capture, undo_after_capture};
use crate::gateway::Link;
use crate::host::platform::CloudStatus;
use crate::ui::navigation::Section;
use crate::ui::primitives::CardSwitch;
use crate::ui::router::{AgentSection, GatewayPage, PageTab};
use crate::ui::{
    Card, CardDetail, CardGrid, CardMark, Page, PageHeader, Workspace, page, pages, palette,
};
use gpui::prelude::*;
use gpui::{App, Context, Pixels, Size, Window, px, size};
use mobius_gateway::wire::{
    ClientStatus, HarnessConfig, ProfileSnapshot, ProviderModelKind, ProviderUsage, RouteTarget,
    SshIdentityRecord,
};
use serde_json::json;
use std::cell::RefCell;
use std::sync::Arc;

/// The live records a state fixture replaces.
struct Live {
    link: Link,
    cloud: CloudStatus,
    clients: Option<(String, Vec<ClientStatus>)>,
    git_credential: Option<(bool, Option<String>)>,
    ssh_identities: Option<Vec<SshIdentityRecord>>,
    profile: Option<ProfileSnapshot>,
}

thread_local! {
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

/// Keeps the live connection, account and gateway records until the capture is taken.
fn stash(this: &mut Workspace) {
    let cloud = this.cloud_status().clone(); // rules-allow: the live account comes back after the capture
    let state = &mut this.client.state;
    let live = Live {
        link: this.client.link.clone(), // rules-allow: the live connection comes back after the capture
        cloud,
        clients: state.clients.take(),
        git_credential: state.git_credential.take(),
        ssh_identities: state.ssh_identities.take(),
        profile: state.profile.take(),
    };
    LIVE.with(|stash| {
        stash.borrow_mut().get_or_insert(live);
    });
    undo_after_capture(|this| {
        if let Some(live) = LIVE.with(|stash| stash.borrow_mut().take()) {
            this.client.link = live.link;
            this.set_cloud_status(live.cloud);
            let state = &mut this.client.state;
            state.clients = live.clients;
            state.git_credential = live.git_credential;
            state.ssh_identities = live.ssh_identities;
            state.profile = live.profile;
        }
    });
}

/// The Settings grid with the account as `cloud` and the connection as `link`.
fn settings(
    this: &mut Workspace,
    cloud: CloudStatus,
    link: Link,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    stash(this);
    this.set_cloud_status(cloud);
    this.client.link = link;
    this.select_section(Section::Settings, window, cx);
}

/// A subscribed account whose plan stops renewing and ends `days` from now.
fn ending(days: i64) -> CloudStatus {
    CloudStatus {
        access_ends_at: Some(chrono::Utc::now().timestamp() + days * 24 * 60 * 60),
        ..signed_in(true)
    }
}

/// A saved provider setup's page, its groups untested.
fn provider(this: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) -> bool {
    fixture(this);
    provider_fixture(this);
    let Some(id) = custom_setup(this) else {
        return false;
    };
    this.render_provider(&id, window, cx);
    this.open_page(PageTab::Provider(id), window, cx);
    true
}

const BOT: &str = "fixture-mobius";
/// A window tall enough for a Bot page down to its last capability card.
const TALL: Size<Pixels> = size(px(1600.), px(1350.));

/// The harness fixture with eight capabilities, each with its gateway symbol but one:
/// Tools and Messages required, Memory on, Web search off with a setting, and Voice on
/// while Web search lacks what it needs.
fn capabilities(this: &mut Workspace) {
    fixture(this);
    let Some(gateway) = &mut this.client.state.gateway else {
        return;
    };
    let catalog = &mut gateway.agent_catalog;
    let feature = |id: &str, label: &str, symbol: &str, required: bool| {
        json!({"id": id, "label": label, "symbol": symbol, "required": required,
            "description": format!("The {label} capability."), "settings": []})
    };
    let features = json!([
        feature("tools", "Tools", "repair", true),
        feature("messages", "Messages", "message_square_text", true),
        feature("artifacts", "Artifacts", "file_download", false),
        feature("intelligent_ui", "Intelligent UI", "dashboard_square_02", false),
        feature("memory", "Memory", "brain", false),
        {"id": "web", "label": "Web search", "symbol": "search", "required": false,
            "description": "Search the web and read what it finds.",
            "settings": [{"id": "results", "label": "Results", "composer": false,
                "description": "How many results one search reads.",
                "type": "integer", "min": 1, "max": 20, "step": 1}]},
        {"id": "voice", "label": "Voice", "symbol": "microphone", "required": false,
            "description": "Talk with this Bot.", "settings": [],
            "requires": [{"middleware": "web", "setting": "mode", "value": "full",
                "reason": "Needs Web search set to Full."}]},
        // No symbol: the generic glyph.
        {"id": "plugin", "label": "Plugin", "required": false, "settings": [],
            "description": "A capability this app has no glyph for."},
    ]);
    match serde_json::from_value(features) {
        Ok(features) => catalog.middleware_features = features,
        Err(error) => eprintln!("snapshot capabilities: {error}"),
    }
    if let Some(defaults) = &mut catalog.bot_defaults {
        defaults.config.middleware.set_enabled("voice", true);
    }
    for bot in &mut gateway.bots {
        if let HarnessConfig::Mobius(config) = &mut Arc::make_mut(&mut bot.config).config {
            Arc::make_mut(config).middleware.set_enabled("voice", true);
        }
    }
    this.snapshot_reset_draft(&pages::bots::AgentScope::Defaults);
    this.snapshot_reset_draft(&pages::bots::AgentScope::Bot(BOT.into()));
}

/// The Gateway page of a ready fixture gateway holding `devices`, a GitHub credential
/// when `github`, and `identities`; `None` leaves a record loading.
fn gateway(
    this: &mut Workspace,
    devices: Option<usize>,
    github: Option<bool>,
    identities: Option<usize>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    stash(this);
    fixture(this);
    this.client.link = Link::Ready;
    let state = &mut this.client.state;
    state.clients = devices.map(|count| {
        let clients = (0..count).map(|index| ClientStatus {
            client_id: format!("device-{index}"),
            label: format!("Device {index}"),
            connections: 1,
        });
        ("device-0".into(), clients.collect())
    });
    state.git_credential = github.map(|found| (found, found.then(|| "ada".into())));
    state.ssh_identities = identities.map(|count| {
        let identities = (0..count).map(|index| SshIdentityRecord {
            label: format!("id_ed25519_{index}"),
            algorithm: "ED25519".into(),
            fingerprint: format!("SHA256:fixture{index}"),
        });
        identities.collect()
    });
    let page = GatewayPage::Machine(this.current_gateway());
    this.open_page(PageTab::Gateway(page), window, cx);
    // The page's refresh has no gateway to ask; its failure is not part of the picture.
    this.shell.notices.clear();
}

pub(super) const SCENARIOS: &[Scenario] = &[
    ("card-variants", |this, window, cx| {
        this.select_section(Section::Settings, window, cx);
        this.config.card_variants = true;
        undo_after_capture(|this| this.config.card_variants = false);
    }),
    ("settings-signed-out-connecting", |this, window, cx| {
        let link = Link::Connecting("This Mac".into());
        settings(this, CloudStatus::default(), link, window, cx);
    }),
    ("settings-active-ready", |this, window, cx| {
        settings(this, signed_in(true), Link::Ready, window, cx);
    }),
    ("settings-ending-soon-ready", |this, window, cx| {
        settings(this, ending(3), Link::Ready, window, cx);
    }),
    ("settings-expired-not-connected", |this, window, cx| {
        let cloud = CloudStatus {
            subscribed: false,
            subscription: Some("Expired".into()),
            ..signed_in(true)
        };
        let link = Link::Failed("Connection failed.".into());
        settings(this, cloud, link, window, cx);
    }),
    ("provider", |this, window, cx| {
        provider(this, window, cx);
    }),
    ("provider-testing", |this, window, cx| {
        if provider(this, window, cx) {
            this.snapshot_group_testing(ProviderModelKind::Language);
        }
    }),
    ("provider-tested", |this, window, cx| {
        if provider(this, window, cx) {
            this.snapshot_group_tested(ProviderModelKind::Language, None);
            this.snapshot_group_tested(ProviderModelKind::Dictation, Some("Got 404."));
        }
    }),
    ("bot", |this, window, cx| {
        capabilities(this);
        window.resize(TALL);
        this.open_page(PageTab::Bot(BOT.into()), window, cx);
    }),
    ("bot-unsaved", |this, window, cx| {
        capabilities(this);
        window.resize(TALL);
        this.open_page(PageTab::Bot(BOT.into()), window, cx);
        let scope = pages::bots::AgentScope::Bot(BOT.into());
        this.snapshot_edit_draft(&scope, window, cx);
    }),
    ("bot-capability", |this, window, cx| {
        capabilities(this);
        let page = PageTab::Capability {
            bot: Some(BOT.into()),
            feature: "web".into(),
        };
        this.open_page(page, window, cx);
    }),
    ("defaults", |this, window, cx| {
        capabilities(this);
        this.open_page(PageTab::Defaults, window, cx);
    }),
    ("defaults-zoom", |this, window, cx| {
        capabilities(this);
        this.open_page(PageTab::Defaults, window, cx);
        strip_after_capture(|this, window, cx| {
            this.open_page(PageTab::AgentDefaults(AgentSection::Model), window, cx);
        });
    }),
    ("mobius-no-providers", |this, window, cx| {
        fixture(this);
        this.select_section(Section::Mobius, window, cx);
    }),
    ("mobius-providers", |this, window, cx| {
        fixture(this);
        provider_fixture(this);
        this.select_section(Section::Mobius, window, cx);
    }),
    ("mobius-usage-error", |this, window, cx| {
        stash(this);
        fixture(this);
        provider_fixture(this);
        this.client.state.profile = Some(ProfileSnapshot {
            user_name: None,
            daily_usage: Vec::new(),
            provider_usage: Arc::from([ProviderUsage {
                provider: "kimi".into(),
                limits: None,
                error: Some("Usage is unavailable.".into()),
            }]),
            run_stats: Default::default(),
        });
        this.select_section(Section::Mobius, window, cx);
    }),
    ("gateway-loading", |this, window, cx| {
        gateway(this, None, None, None, window, cx);
    }),
    ("gateway-none", |this, window, cx| {
        gateway(this, Some(0), Some(false), Some(0), window, cx);
    }),
    ("gateway-some", |this, window, cx| {
        gateway(this, Some(3), Some(true), Some(2), window, cx);
        if let Some(gateway) = &mut this.client.state.gateway {
            let targets = &mut gateway.agent_catalog.auto_routing.targets;
            targets.insert(RouteTarget::Bot);
        }
    }),
];

pub(in crate::ui) fn variants(cx: &App) -> Page {
    let p = palette(cx);
    let card = |id: &'static str, title: &'static str, glyph: &'static str| {
        Card::new(id, title, glyph).on_click(|_, _, _| {})
    };
    let subtext = |text: &'static str| CardDetail::Subtext(text.into());
    let switch = |on: bool| CardSwitch::new(on, |_, _, _| {});
    let grid = CardGrid::new()
        .card(card("plain", "Plain", "hi.paintBoard"))
        .card(card("accent", "Accent", "hi.plus").accent())
        .card(card("subtext", "Subtext", "hi.info").detail(subtext("v0.17.22")))
        .card(
            card("dot", "Dot and subtext", "hi.cellTower")
                .detail(subtext("This Mac"))
                .status(CardMark::Dot(p.signal), "Ready"),
        )
        .card(
            card("warning", "Warning", "hi.shield02").status(CardMark::Warning, "Unsaved changes"),
        )
        .card(
            card("spinner", "Spinner and subtext", "hi.aiScan")
                .detail(subtext("3 models"))
                .status(CardMark::Running, "Testing"),
        )
        .card(
            card("passed", "Check and subtext", "hi.squareTerminal")
                .detail(subtext("1 model"))
                .status(CardMark::Passed, "Test passed"),
        )
        .card(card("on", "Switch on", "hi.bell").detail(CardDetail::Switch(switch(true))))
        .card(card("off", "Switch off", "hi.clock").detail(CardDetail::Switch(switch(false))))
        .card(
            card("locked", "Switch locked", "hi.slidersHorizontal")
                .detail(CardDetail::Switch(switch(true).locked(true))),
        )
        .card(
            card("mark-switch", "Warning and switch", "hi.mic01")
                .detail(CardDetail::Switch(switch(true)))
                .status(CardMark::Warning, "Needs Web search set to Full."),
        )
        .card(
            card("disabled", "Disabled", "hi.slidersHorizontal")
                .detail(subtext("Not supported"))
                .status(CardMark::Failed, "Test failed")
                .disabled(true),
        )
        .card(card(
            "title-two",
            "A title that wraps onto two lines",
            "hi.userFocus",
        ))
        .card(card(
            "title-cut",
            "A title so long that it still has to be cut short after its second line ends",
            "hi.text",
        ))
        .card(
            card("subtext-two", "Subtext wraps", "hi.hardDrives")
                .detail(subtext("A subtext that needs a second line to finish"))
                .status(CardMark::Dot(p.warning), "Reconnecting"),
        )
        .card(
            card("subtext-cut", "Subtext cut", "hi.gitBranch").detail(subtext(
                "A subtext that runs on well past two full lines of the card and so is cut short",
            )),
        );
    page(
        "card-variants",
        PageHeader::new("Cards").subtitle("Every variant of the card"),
    )
    .child(grid)
    .child(CardGrid::new().loading(3))
}
