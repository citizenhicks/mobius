//! Cloud account sign-in through the providers configured in cloud.json. Swift
//! keeps the bearer in Keychain; a pairing grant joins the ordinary gateway pairing flow.

use super::*;
use crate::host::platform::{
    CloudAction, CloudAge, CloudErrorKind, CloudStage, CloudStatus, cloud_config,
};
use crate::numeric::ToFloat;
use crate::ui::primitives::{
    WaveField, WaveOrigin, chrome_edge, cloud_dial, cloud_dial_scale, wave_field,
};
use crate::ui::theme::CloudTier;
use mobius_gateway::client::Endpoint;

/// Seconds one Cloud Dial wave & sweep loop takes (`SetupArtwork.swift`).
const DIAL_LOOP: f64 = 6.;

/// Apple's subscription management; purchases stay in the iPhone app.
pub(in crate::ui) const SUBSCRIPTIONS: &str = "https://apps.apple.com/account/subscriptions";

/// What sets a plan apart, in words rather than machine specs.
fn plan_summary(plan: &str) -> &'static str {
    if plan == "Cloud Plus" {
        "A faster machine, more storage and 3× the AI usage"
    } else {
        "A private gateway for everyday work"
    }
}

/// A provider's name as its sign-in button reads.
fn provider_name(provider: &str) -> String {
    match provider {
        "apple" => "Apple".into(),
        "github" => "GitHub".into(),
        "google" => "Google".into(),
        other => {
            let mut chars = other.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        }
    }
}

/// A service without an age gate can connect without an Apple age decision.
fn can_connect(status: &CloudStatus, age_gate: Option<u8>) -> bool {
    status.subscribed && (age_gate.is_none() || status.age == Some(CloudAge::Eligible))
}

/// What a Cloud step tells the user as it starts; reading the account is routine.
fn stage_toast(stage: CloudStage) -> Option<&'static str> {
    match stage {
        CloudStage::SigningIn => Some("Complete sign-in in the browser window."),
        // Pairing announces itself (pair_gateway).
        CloudStage::Checking | CloudStage::Connecting => None,
        CloudStage::Provisioning => {
            Some("Preparing your möbius Cloud gateway. A new gateway takes a minute or two.")
        }
    }
}

/// The saved-gateway key for an endpoint, so a grant matches what pairing stores.
/// How the Cloud subscription stands, as the Account card's dot says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Subscription {
    NotSignedIn,
    None,
    Active,
    EndsSoon,
    PaymentIssue,
    Ended,
    Error,
}

/// A plan that ends within this many seconds is about to expire.
const ENDS_SOON: i64 = 7 * 24 * 60 * 60;

impl Subscription {
    /// The state of `status` at `now`, in Unix seconds.
    pub(super) fn of(status: &CloudStatus, now: i64) -> Self {
        let label = status.subscription.as_deref();
        let left = status.access_ends_at.map(|end| end - now);
        if status.error.is_some() {
            Self::Error
        } else if !status.signed_in {
            Self::NotSignedIn
        } else if matches!(label, Some("Expired" | "Revoked")) || left.is_some_and(|left| left <= 0)
        {
            Self::Ended
        } else if !status.subscribed {
            Self::None
        } else if label.is_some_and(|label| label != "Active") {
            Self::PaymentIssue
        } else if left.is_some_and(|left| left <= ENDS_SOON) {
            Self::EndsSoon
        } else {
            Self::Active
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NotSignedIn => "Not signed in",
            Self::None => "No subscription",
            Self::Active => "Subscription active",
            Self::EndsSoon => "Subscription ends soon",
            Self::PaymentIssue => "Payment issue",
            Self::Ended => "Subscription ended",
            Self::Error => "Account error",
        }
    }

    pub(super) fn tone(self, p: &Palette) -> Hsla {
        match self {
            Self::NotSignedIn | Self::None => p.muted,
            Self::Active => p.signal,
            Self::EndsSoon | Self::PaymentIssue => p.warning,
            Self::Ended | Self::Error => p.danger,
        }
    }
}

fn saved_key(endpoint: &str) -> String {
    endpoint
        .parse::<Endpoint>()
        .map_or_else(|_| endpoint.to_owned(), |endpoint| endpoint.to_string())
}

impl Workspace {
    pub(in crate::ui) fn cloud_status(&self) -> &CloudStatus {
        &self.config.cloud
    }

    /// The connected gateway is the one möbius Cloud paired.
    pub(in crate::ui) fn on_cloud_gateway(&self) -> bool {
        self.config.cloud.gateway_endpoint.as_deref().is_some_and(|endpoint| {
            matches!(self.current_gateway(), GatewayRef::Saved(current) if current == saved_key(endpoint))
        })
    }

    pub(in crate::ui) fn cloud(&self, action: CloudAction) {
        // Snapshot runs show fixture state and never reach the Cloud service.
        if cfg!(feature = "snapshot") && std::env::var_os("MOBIUS_SNAPSHOT").is_some() {
            return;
        }
        self.native.cloud(action);
    }

    /// Progress and failures arrive as toasts, so the page never shifts under the pointer.
    pub(in crate::ui) fn set_cloud_status(&mut self, status: CloudStatus) {
        self.config.cloud_loaded = true;
        let previous = std::mem::replace(&mut self.config.cloud, status);
        let status = &self.config.cloud;
        let started = status.stage.filter(|stage| previous.stage != Some(*stage));
        let failed = status
            .error
            .as_ref()
            .filter(|error| previous.error.as_ref() != Some(*error));
        let failure = failed.map(|error| match status.error_kind {
            Some(CloudErrorKind::Session) => format!("Signed out of möbius Cloud: {error}"),
            _ => error.to_owned(),
        });
        if let Some(message) = started.and_then(stage_toast) {
            self.announce(Tone::Info, message.to_owned());
        }
        if let Some(failure) = failure {
            self.report(failure);
        }
        if !self.config.cloud.signed_in || !self.config.cloud.subscribed {
            self.config.cloud_extensions.clear();
        } else {
            self.maybe_refresh_cloud_extensions();
        }
    }

    pub(in crate::ui) fn pair_cloud_gateway(
        &mut self,
        endpoint: &str,
        code: String,
        cx: &mut Context<Self>,
    ) {
        self.pair_gateway(saved_key(endpoint), code, cx);
    }

    pub(in crate::ui) fn forget_cloud_gateway(&mut self, endpoint: &str, cx: &mut Context<Self>) {
        self.forget_saved_gateway(&saved_key(endpoint), cx);
    }

    pub(super) fn cloud_section(&self, window: &Window, cx: &Context<Self>) -> Section {
        let status = &self.config.cloud;
        // Until the account is read, rows the size of a signed-in account stand in.
        let loading = !self.config.cloud_loaded
            || (status.stage == Some(CloudStage::Checking)
                && status.name.is_none()
                && status.email.is_none()
                && !status.subscribed);
        let tier = if status.signed_in && status.subscribed {
            CloudTier::from_plan_name(status.plan.as_deref())
        } else {
            CloudTier::Cloud
        };
        let hero = self.cloud_hero(tier, status, loading, window, cx);
        let mut section = Section::new("möbius Cloud").child(hero);
        if loading {
            section = section.child(cloud_loading_rows());
        } else if status.signed_in {
            section = section.child(self.cloud_account_rows(status, cx));
        } else {
            section = section.child(self.cloud_offer_rows());
        }
        section
    }

    /// Machined Cloud Dial hero tinted with the active tier (`Cloud` blue or `Cloud Plus` gold).
    fn cloud_hero(
        &self,
        tier: CloudTier,
        status: &CloudStatus,
        loading: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let tier_palette = p.tier(tier);
        let t = if motion::is_animating(window, cx) {
            window.request_animation_frame();
            Some((motion::seconds(motion::now()).rem_euclid(DIAL_LOOP) / DIAL_LOOP).to_f32())
        } else {
            None
        };
        let dial_w = px(360.);
        let dial_h = px(120.);
        let dial_scale = cloud_dial_scale(dial_w, dial_h);
        let dial = cloud_dial(tier, &p, t, dial_w, dial_h);
        let caption = if loading {
            "Checking your möbius Cloud account…".to_owned()
        } else if status.signed_in && status.subscribed {
            format!(
                "möbius {} · {}",
                tier.name(),
                plan_summary(status.plan.as_deref().unwrap_or_else(|| tier.name()))
            )
        } else if status.signed_in {
            "Subscribe in the möbius app on iPhone to start your private gateway.".to_owned()
        } else {
            "Your private gateway, provisioned, secured and maintained by möbius.".to_owned()
        };
        crate::ui::backdrop::surface(div().relative(), p.card, cx)
            .flex()
            .flex_col()
            .items_center()
            .gap(space::S)
            .p(inset::CARD)
            .border_1()
            .border_color(p.separator)
            .overflow_hidden()
            .child(div().absolute().inset_0().bg(tier_palette.backdrop_wash))
            .child(wave_field(WaveField {
                center: WaveOrigin::CenteredX(
                    f32::from(inset::CARD) + f32::from(dial_h) * 0.5 - 3. * dial_scale,
                ),
                scale: dial_scale,
                color: tier_palette.accent,
                time: t,
                moat: true,
                glow_radius: Some(115.),
                fade_edges: false,
            }))
            .child(dial)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S)
                    .child(
                        div()
                            .relative()
                            .size(glyph::INLINE)
                            .child(
                                div().absolute().inset_0().child(
                                    icon("MobiusLogoRibbon", &p)
                                        .text_color(tier_palette.accent)
                                        .size_full(),
                                ),
                            )
                            .child(
                                div().absolute().inset_0().child(
                                    icon("MobiusLogoFold", &p).text_color(p.ink).size_full(),
                                ),
                            ),
                    )
                    .child(heading("möbius Cloud")),
            )
            .child(
                div()
                    .typography(Type::Caption)
                    .text_color(p.muted)
                    .text_center()
                    .child(caption),
            )
            .child(chrome_edge(radius::TILE, &p))
            .into_any_element()
    }

    /// Sign out, or Pair with a code then one sign-in button per configured provider.
    pub(super) fn account_actions(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let status = &self.config.cloud;
        let pair = toolbar_button("pair-cloud", "Pair with a code", "hi.link", cx)
            .on_click(cx.listener(|this, _, window, cx| this.pair_gateway_dialog(window, cx)))
            .into_any_element();
        if status.signed_in {
            let sign_out = toolbar_button("cloud-sign-out", "Sign out", "hi.lockOpen", cx)
                .on_click(cx.listener(|this, _, _, _| this.cloud(CloudAction::SignOut)))
                .into_any_element();
            let mut actions = vec![sign_out];
            // Cloud could not revoke the sign-in; this Mac can still forget it.
            if status.sign_out_failed {
                let local = toolbar_button(
                    "cloud-sign-out-local",
                    "Sign out on this Mac",
                    "hi.laptopMinimal",
                    cx,
                )
                .on_click(cx.listener(|this, _, _, _| this.cloud(CloudAction::SignOutLocal)))
                .into_any_element();
                actions.push(local);
            }
            actions.push(pair);
            actions
        } else {
            let mut actions = vec![pair];
            for (index, provider) in
                (0u8..).zip(cloud_config().map_or(&[][..], |cloud| &cloud.providers))
            {
                let id = ElementId::Name(format!("cloud-sign-in-{provider}").into());
                let button = if provider == "apple" {
                    apple_toolbar_button(id, cx)
                } else {
                    let label = format!("Sign in with {}", provider_name(provider));
                    toolbar_button(id, label, "hi.userFocus", cx)
                };
                let action = CloudAction::SignIn(index);
                actions.push(
                    button
                        .disabled(status.stage.is_some())
                        .on_click(cx.listener(move |this, _, _, _| this.cloud(action)))
                        .into_any_element(),
                );
            }
            actions
        }
    }

    fn cloud_offer_rows(&self) -> Group {
        Group::new()
            .footer(match cloud_config().and_then(|cloud| cloud.age_gate) {
                Some(age) => format!("For adults aged {age} and over: after you sign in, Apple asks whether to share your age range. Cloud AI uses OpenRouter and OpenAI for hosted chat, images, dictation and Live voice. Bots are AI agents and can make mistakes."),
                None => "Cloud AI uses OpenRouter and OpenAI for hosted chat, images, dictation and Live voice. Bots are AI agents and can make mistakes.".to_owned(),
            })
            .child(
                Row::new("cloud", "Learn more about möbius Cloud")
                    .leading(Leading::glyph("hi.cloudServer"))
                    .subtitle("Subscribe in the möbius app on iPhone, then sign in here.")
                    .external()
                    .on_click(|_, _, cx| {
                        if let Some(site) = super::settings::site() {
                            cx.open_url(site);
                        }
                    }),
            )
            .child(
                Row::new("cloud-plans", "Plans")
                    .subtitle("Cloud for everyday work, or Cloud Plus for a faster machine, more storage and 3× the AI usage."),
            )
            .child(
                Row::new("cloud-account", "Account")
                    .subtitle(if cloud_config().is_some() {
                        "Sign in to connect this Mac."
                    } else {
                        "möbius Cloud isn’t configured for this build."
                    })
                    .status(
                        self.palette.muted,
                        if self.config.cloud.stage.is_some() {
                            "Signing in…"
                        } else {
                            "Signed out"
                        },
                    ),
            )
    }

    fn cloud_account_rows(&self, status: &CloudStatus, cx: &Context<Self>) -> Group {
        let signed_in = status.provider.as_deref().map_or_else(
            || "Signed in".to_owned(),
            |provider| format!("Signed in with {}", provider_name(provider)),
        );
        let (title, subtitle) = match (status.name.as_deref(), status.email.as_deref()) {
            (Some(name), Some(email)) => (name, email),
            (None, Some(email)) => (email, signed_in.as_str()),
            (Some(name), None) => (name, signed_in.as_str()),
            (None, None) => ("Cloud Account", signed_in.as_str()),
        };
        let group = Group::new()
            .child(
                Row::new("cloud-account", title)
                    .leading(Leading::glyph("hi.cloudServer"))
                    .subtitle(subtitle),
            )
            .children(self.cloud_age_row(status, cx))
            .child(self.cloud_plan_row(status));
        // Apply the configured age gate while keeping the subscription requirement.
        if can_connect(status, cloud_config().and_then(|cloud| cloud.age_gate)) {
            group.child(self.cloud_gateway_row(status, cx))
        } else {
            group
        }
    }

    /// The plan and its state; while subscribed, the row opens its App Store management.
    fn cloud_plan_row(&self, status: &CloudStatus) -> Row {
        let row = Row::new("cloud-plan", "Plan");
        if !status.subscribed {
            let subtitle = if let Some(gate) = cloud_config()
                .and_then(|cloud| cloud.age_gate)
                .filter(|_| status.age == Some(CloudAge::Underage))
            {
                format!("Subscriptions require age {gate} or over.")
            } else {
                "Subscribe in the möbius app on iPhone.".to_owned()
            };
            return row
                .subtitle(subtitle)
                .status(self.palette.muted, "No subscription");
        }
        let plan = status.plan.as_deref().unwrap_or("Cloud");
        let tier = CloudTier::from_plan_name(status.plan.as_deref());
        let active = status.subscription.as_deref().is_none_or(|s| s == "Active");
        let tone = if active {
            self.palette.tier(tier).accent
        } else {
            self.palette.warning
        };
        row.subtitle(format!(
            "{}. Manage it in the App Store.",
            plan_summary(plan)
        ))
        .status(
            tone,
            format!(
                "{plan} · {}",
                status.subscription.as_deref().unwrap_or("Active")
            ),
        )
        .external()
        .on_click(|_, _, cx| cx.open_url(SUBSCRIPTIONS))
    }

    /// Cloud's age decision. Apple's sheet appears after sign-in while none is recorded;
    /// a decline or failure keeps the sign-in and offers another try.
    fn cloud_age_row(&self, status: &CloudStatus, cx: &Context<Self>) -> Option<Row> {
        let p = self.palette;
        let gate = cloud_config()?.age_gate?;
        let age = status.age?;
        let (subtitle, tone, label) = match age {
            CloudAge::Eligible => (
                "Recorded on your möbius Cloud account.".to_owned(),
                p.signal,
                format!("{gate}+"),
            ),
            CloudAge::Underage => (
                format!(
                    "möbius Cloud requires age {gate} or over. The age range shared by your Apple Account is under {gate}."
                ),
                p.danger,
                format!("Under {gate}"),
            ),
            CloudAge::Checking => (
                "Apple asks whether to share your age range with möbius.".to_owned(),
                p.muted,
                "Checking".to_owned(),
            ),
            CloudAge::Declined => (
                format!(
                    "You chose not to share your age range. möbius Cloud requires age {gate} or over."
                ),
                p.warning,
                "Not shared".to_owned(),
            ),
            CloudAge::Failed => (
                "Your age range couldn’t be confirmed.".to_owned(),
                p.warning,
                "Not confirmed".to_owned(),
            ),
        };
        let row = Row::new("cloud-age", "Age range")
            .subtitle(subtitle)
            .status(tone, label);
        let retry = match age {
            CloudAge::Declined => "Share age range",
            CloudAge::Failed => "Retry",
            _ => return Some(row),
        };
        Some(
            row.control(
                settings_button("cloud-age-retry", retry)
                    .disabled(status.stage.is_some())
                    .on_click(cx.listener(|this, _, _, _| this.cloud(CloudAction::ConfirmAge))),
            ),
        )
    }

    fn cloud_gateway_row(&self, status: &CloudStatus, cx: &Context<Self>) -> Row {
        let p = self.palette;
        let (subtitle, tone, label) = match status.gateway.as_deref() {
            Some("ready") => ("Ready to pair with this Mac.", p.signal, "Ready"),
            Some("waiting") => (
                "möbius is provisioning your gateway.",
                p.warning,
                "Preparing",
            ),
            Some("expired") => (
                "An active Cloud subscription is required.",
                p.danger,
                "Paused",
            ),
            Some(_) => (
                "möbius Cloud could not provision your gateway.",
                p.danger,
                "Error",
            ),
            None => ("Checking your gateway.", p.muted, "Checking"),
        };
        let paired = status.gateway_endpoint.as_deref().map(saved_key);
        let connected = self.on_cloud_gateway();
        let saved = paired
            .as_ref()
            .is_some_and(|endpoint| self.saved_gateways().any(|saved| saved == endpoint));
        let (subtitle, tone, label) = match status.stage {
            Some(CloudStage::Provisioning) => (subtitle, p.warning, "Preparing"),
            Some(CloudStage::Connecting) => (subtitle, p.warning, "Connecting"),
            _ if connected => (
                "This Mac is connected to your gateway.",
                p.signal,
                "Connected",
            ),
            _ if saved => ("Paired with this Mac.", p.signal, "Paired"),
            _ => (subtitle, tone, label),
        };
        let row = Row::new("cloud-gateway", "Cloud gateway")
            .subtitle(subtitle)
            .status(tone, label);
        if connected {
            return row;
        }
        row.control(
            settings_button("cloud-connect", "Connect")
                .primary()
                .disabled(status.stage.is_some() || status.gateway.as_deref() == Some("expired"))
                .on_click(cx.listener(|this, _, _, _| this.cloud(CloudAction::Connect))),
        )
    }
}

/// The account's rows while it loads (SettingsLoadingRows "Loading Cloud account").
fn cloud_loading_rows() -> Group {
    Group::new()
        .child(
            Row::new("cloud-account", "Cloud Account")
                .leading(Leading::glyph("hi.cloudServer"))
                .subtitle("Signed in")
                .placeholder(),
        )
        .child(
            Row::new("cloud-age", "Age range")
                .subtitle("Recorded on your möbius Cloud account.")
                .placeholder(),
        )
        .child(
            Row::new("cloud-plan", "Plan")
                .subtitle("A private gateway for everyday work. Manage it in the App Store.")
                .placeholder(),
        )
        .child(
            Row::new("cloud-gateway", "Cloud gateway")
                .subtitle("Ready to pair with this Mac.")
                .placeholder(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_ending_within_seven_days_is_ending_soon_and_a_past_one_has_ended() {
        let ending = |left: i64| {
            let status = CloudStatus {
                signed_in: true,
                subscribed: true,
                subscription: Some("Active".into()),
                access_ends_at: Some(1_000_000 + left),
                ..CloudStatus::default()
            };
            Subscription::of(&status, 1_000_000)
        };
        assert_eq!(ending(ENDS_SOON + 1), Subscription::Active);
        assert_eq!(ending(ENDS_SOON), Subscription::EndsSoon);
        assert_eq!(ending(1), Subscription::EndsSoon);
        assert_eq!(ending(0), Subscription::Ended);
    }

    #[test]
    fn connect_visibility_follows_the_services_age_gate_and_subscription() {
        let mut status = CloudStatus {
            subscribed: true,
            ..CloudStatus::default()
        };
        assert!(
            can_connect(&status, None),
            "an ungated service must offer Connect"
        );
        assert!(
            !can_connect(&status, Some(18)),
            "a gated service requires an age decision"
        );
        status.age = Some(CloudAge::Eligible);
        assert!(
            can_connect(&status, Some(18)),
            "an eligible subscriber can connect"
        );
        status.subscribed = false;
        assert!(
            !can_connect(&status, None),
            "a subscription is still required without an age gate"
        );
    }
}
