//! Scenario execution and image capture, using the shared snapshot probes.

use super::probes::{
    PROBES, RENDERS, UNDO, capture_strip, clear_probe, click, dismiss_menu, probe_state, probed,
    report, reset_renders, settled, wait,
};
use super::{CLICKS, PACKAGES, content, sidebar};

use crate::ui::Workspace;
use crate::ui::router::PageTab;
use crate::ui::theme::Appearance;

use gpui::{AsyncWindowContext, Bounds, Context, WeakEntity, Window, point, px, size};

use gpui_component::WindowExt as _;
use mobius::SessionId;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;
/// Process-local accessibility override; never changes the OS or saved preferences.
pub(in crate::ui) fn reduce_motion() -> bool {
    std::env::var("MOBIUS_SNAPSHOT_REDUCE_MOTION").is_ok_and(|value| value == "1")
}

/// Types a fixture catalog, reporting one that no longer matches the wire format.
pub(super) fn catalog(
    name: &str,
    fill: impl FnOnce(&mut serde_json::Value, &mut serde_json::Value),
) -> Option<mobius_gateway::wire::ReadyPayload> {
    let mut value = serde_json::json!({
        "gateway_version": "preview", "machine_name": "Local preview", "computer_view": "unavailable",
        "sessions": [], "background_approvals": [], "bots": [], "providers": [], "provider_instances": [],
        "harnesses": [], "max_active_sessions": 1, "revisions": {}, "omitted": [],
        "session_file_limits": mobius::backend::session_files::session_file_limits()
    });
    let mut agents = serde_json::json!({"limits": {"min_model_steps": 1, "default_model_steps": 2042, "model_steps_step": 100,
            "max_system_prompt_bytes": 65536, "min_routine_interval_seconds": 60}, "bot_defaults": null,
            "default_capabilities": null, "models": [], "model_providers": {}, "image_models": [],
            "voice_models": [], "decision_models": [], "dictation": {"choices": [], "resolved": {"on_device": {}}},
            "auto_routing": mobius_gateway::wire::AutoRoutingCatalog::default(),
            "middleware_features": [], "extensions": [], "contributions": []});
    fill(&mut value, &mut agents);
    if let Some(fields) = value.as_object_mut() {
        fields.insert("agent_catalog".into(), agents);
    }
    serde_json::from_value(value)
        .inspect_err(|error| eprintln!("snapshot {name}: {error}"))
        .ok()
}

/// The open chat's checked identity, when a chat is selected.
pub(super) fn session_id(this: &Workspace) -> Option<SessionId> {
    this.client
        .state
        .selected_session_id
        .as_ref()
        .map(SessionId::share)
}

/// Opens the most active chat, or `MOBIUS_SNAPSHOT_SESSION`, falling back to a draft.
pub(super) fn open_chat(this: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let id = std::env::var("MOBIUS_SNAPSHOT_SESSION")
        .ok()
        .and_then(|id| {
            SessionId::new(id)
                .inspect_err(|error| tracing::warn!(%error, "invalid snapshot session ID"))
                .ok()
        })
        .or_else(|| {
            this.client
                .state
                .sessions
                .iter()
                .filter(|session| session.sequence > 20)
                .max_by_key(|session| session.updated_at)
                .map(|session| session.session_id.share())
        });
    match id {
        Some(id) => this.open_page(PageTab::Chat(id), window, cx),
        None => this.new_chat(window, cx),
    }
}

pub(super) fn forced_appearance() -> Option<Appearance> {
    match std::env::var("MOBIUS_SNAPSHOT_APPEARANCE").ok()?.as_str() {
        "light" => Some(Appearance::Light),
        "dark" => Some(Appearance::Dark),
        _ => None,
    }
}

pub(super) fn selected(name: &str, only: Option<&str>) -> bool {
    only.map_or(
        !matches!(
            name,
            "live-history"
                | "live-attachment-carousel"
                | "live-command-stop"
                | "live-composer-dictation"
                | "live-group-endpoint"
                | "live-new-provider-form"
                | "gateway-provider-editor"
        ),
        |only| only.split(',').any(|n| n == name),
    )
}

/// Clicks each disclosure twice and records its changing bounds and painted frames.
#[expect(
    clippy::future_not_send,
    reason = "it drives the window on GPUI's foreground executor, whose context is not Send"
)]
pub(super) async fn capture_clicks(
    name: &str,
    dir: &std::path::Path,
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) {
    let result = match name {
        "live-attachment-carousel" => Some(super::attachments::browse(dir, this, cx).await),
        "live-new-provider-form" => Some(super::dictation::new_provider(dir, this, cx).await),
        "live-group-endpoint" => Some(super::dictation::edit_endpoint(dir, this, cx).await),
        "live-composer-dictation" => Some(super::dictation::exercise(dir, this, cx).await),
        "live-command-stop" => Some(stop_live_command(dir, this, cx).await),
        _ => None,
    };
    if let Some(result) = result {
        assert!(result.is_ok(), "native {name} exercise failed: {result:?}");
        return;
    }
    capture_disclosure(name, dir, this, cx).await;
}

#[expect(
    clippy::future_not_send,
    reason = "records frames on the GPUI foreground executor"
)]
async fn capture_disclosure(
    name: &str,
    dir: &std::path::Path,
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) {
    let control = match name {
        "motion-sidebar" => Some("motion:sidebar-toggle"),
        "motion-session-card" => Some("motion:session-toggle"),
        "motion-files-rail" | "motion-changes-rail" => Some("motion:files-toggle"),
        "motion-folder" | "motion-changes-folder" => Some("motion:folder:src"),
        _ => None,
    };
    let clicks = control.is_some() || CLICKS.into_iter().flatten().any(|clicked| *clicked == name);
    let passes = if matches!(
        name,
        "motion-sidebar" | "motion-files-rail" | "motion-changes-rail"
    ) {
        ["close", "open"]
    } else {
        ["open", "close"]
    };
    // The stable button remains clickable after the watched geometry closes.
    for pass in passes.into_iter().filter(|_| clicks) {
        let bounds = control.map_or_else(probed, |name| {
            PROBES.with(|probes| probes.borrow().get(name).copied())
        });
        let Some(bounds) = bounds else {
            eprintln!("snapshot {name}: missing click probe {control:?}");
            break;
        };
        let position = bounds.origin
            + if control.is_some() {
                point(bounds.size.width / 2., bounds.size.height / 2.)
            } else {
                point(px(40.), px(10.))
            };
        let started = std::time::Instant::now();
        report("click", cx.update(|window, cx| click(position, window, cx)));
        let mut captures = Vec::new();
        // PNG encoding waits until the slide ends; it must not consume its frames.
        for frame in 1..=13 {
            if frame == 13 {
                wait(cx.background_executor(), 200).await;
            }
            let drawn = cx.update(|window, cx| {
                if control.is_some()
                    && let Some(mut probe) = probe_state()
                    && let Some((_, bounds)) = probe.as_mut()
                {
                    *bounds = Bounds::default();
                }
                window.draw(cx).clear(cx);
            });
            report("click frame", drawn);
            eprintln!(
                "probe {name}: {pass} frame {frame} elapsed_ms={} {:?}",
                started.elapsed().as_millis(),
                probed()
            );
            if [1, 12, 13].contains(&frame) || (control.is_some() && [3, 6].contains(&frame)) {
                let path = dir.join(format!("{name}-{pass}-{frame}.png"));
                if let Ok(Ok(image)) = this.update_in(cx, |_, window, _| window.render_to_image()) {
                    captures.push((path, image));
                }
            }
            wait(cx.background_executor(), 16).await;
        }
        for (path, image) in captures {
            if let Err(error) = image.save(&path) {
                eprintln!("snapshot {}: {error}", path.display());
            }
        }
    }
}

/// Drive both controls on the isolated command_gateway.py chat, then verify its live update.
#[expect(
    clippy::future_not_send,
    reason = "the test drives the GPUI foreground window"
)]
async fn stop_live_command(
    dir: &std::path::Path,
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> gpui::Result<()> {
    use mobius::protocol::{FrontendListItemState, FrontendWidgetContent};
    let session_id = std::env::var("MOBIUS_SNAPSHOT_SESSION")?;
    let state = |workspace: &Workspace, _: &gpui::App| {
        let session = workspace.client.state.session.as_ref()?;
        let record = &session.session;
        if record.session_id.as_str() != session_id {
            return None;
        }
        let row = workspace
            .client
            .state
            .sessions
            .iter()
            .find(|r| r.session_id == record.session_id)?;
        if row.first_user_message.as_deref() != Some("Exercise Stop for macos") {
            return None;
        }
        let activity = row.activity.running_commands;
        let widget = session.widgets.iter().find(|w| {
            w.capability.as_ref() == "sandbox" && w.item.id.as_ref() == "running-commands"
        })?;
        let FrontendWidgetContent::ActionList { items, .. } = widget.item.content.as_ref()?;
        let [row] = items.as_slice() else { return None };
        (row.text == "echo $$ > command.pid; exec /bin/sleep 900").then(|| {
            (
                activity,
                widget.item.count,
                row.state,
                row.actions
                    .first()
                    .map(|a| format!("widget-action:{}", a.id)),
            )
        })
    };
    let Some((1, Some(1), FrontendListItemState::InProgress, Some(stop))) =
        this.read_with(cx, state)?
    else {
        anyhow::bail!("expected one running command in the isolated macOS test chat")
    };
    let footer = "footer:sandbox:running-commands";
    for (probe, phase) in [(footer, "before"), (stop.as_str(), "details")] {
        let bounds = PROBES
            .with(|p| p.borrow().get(probe).copied())
            .ok_or_else(|| anyhow::anyhow!("missing {phase} control"))?;
        this.update_in(cx, |_, window, _| window.render_to_image())??
            .save(dir.join(format!("macos-{phase}.png")))?;
        cx.update(|window, cx| click(bounds.center(), window, cx))?;
        wait(cx.background_executor(), 400).await;
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        if matches!(
            this.read_with(cx, state)?,
            Some((0, Some(0), FrontendListItemState::Interrupted, None))
        ) {
            break;
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Stop did not clear command and catalog activity"
        );
        wait(cx.background_executor(), 100).await;
    }
    PROBES.with(|p| p.borrow_mut().clear());
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })?;
    anyhow::ensure!(
        PROBES.with(|p| !p.borrow().contains_key(footer) && !p.borrow().contains_key(&stop)),
        "running controls still rendered"
    );
    this.update_in(cx, |_, window, _| window.render_to_image())??
        .save(dir.join("macos-stopped.png"))?;
    Ok(())
}

/// Sends `text` from the composer, as the reader would.
fn send_from_window(text: String, this: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext) {
    report(
        "watch send",
        this.update_in(cx, |this, window, cx| {
            this.composer
                .update(cx, |input, cx| input.set_value(text, window, cx));
            this.send_message(window, cx);
        }),
    );
}

/// Logs every chat list item's painted position each frame for `MOBIUS_SNAPSHOT_WATCH_MS`,
/// and keeps every `MOBIUS_SNAPSHOT_WATCH_EVERY`th frame as a PNG, so a live turn's motion
/// can be checked for jumps. `MOBIUS_SNAPSHOT_WATCH_SEND` sends that text from this window.
#[expect(
    clippy::future_not_send,
    reason = "it drives the window on GPUI's foreground executor, whose context is not Send"
)]
async fn watch_live(
    name: &str,
    dir: &std::path::Path,
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) {
    if name != "live-watch" {
        return;
    }
    let env = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let (total, every) = (
        env("MOBIUS_SNAPSHOT_WATCH_MS", 60_000),
        env("MOBIUS_SNAPSHOT_WATCH_EVERY", 0),
    );
    let scroll_at = std::env::var("MOBIUS_SNAPSHOT_WATCH_SCROLL_AT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    let scroll_for = env("MOBIUS_SNAPSHOT_WATCH_SCROLL_MS", 4_000);
    #[expect(
        clippy::cast_precision_loss,
        reason = "a wheel step of a few dozen points"
    )]
    let scroll_step = env("MOBIUS_SNAPSHOT_WATCH_SCROLL_STEP", 60) as f32;
    // A message sent from this window, as the reader would, at `..._SEND_AT` ms.
    let mut send = std::env::var("MOBIUS_SNAPSHOT_WATCH_SEND")
        .ok()
        .map(|text| (env("MOBIUS_SNAPSHOT_WATCH_SEND_AT", 3_000), text));
    let started = std::time::Instant::now();
    let mut frame = 0_u64;
    let mut last = String::new();
    while started.elapsed().as_millis() < u128::from(total) {
        PROBES.with(|probes| probes.borrow_mut().retain(|id, _| !id.starts_with("item:")));
        let began = std::time::Instant::now();
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // A scripted wheel toward the top, for watching earlier history page in.
        let scrolling = scroll_at.is_some_and(|at| elapsed >= at && elapsed < at + scroll_for);
        if let Some((_, text)) = send.take_if(|(at, _)| elapsed >= *at) {
            send_from_window(text, this, cx);
        }
        report(
            "watch draw",
            cx.update(|window, cx| {
                if scrolling {
                    let size = window.viewport_size();
                    window.dispatch_event(
                        gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                            position: point(size.width * 0.6, size.height / 2.),
                            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(scroll_step))),
                            modifiers: gpui::Modifiers::default(),
                            touch_phase: gpui::TouchPhase::Moved,
                            ..Default::default()
                        }),
                        cx,
                    );
                }
                window.refresh();
                window.draw(cx).clear(cx);
            }),
        );
        let cost = began.elapsed().as_micros();
        let rows = PROBES.with(|probes| {
            let mut rows: Vec<_> = probes
                .borrow()
                .iter()
                .filter(|(id, _)| id.starts_with("item:"))
                .map(|(id, bounds)| {
                    (
                        f32::from(bounds.top()),
                        f32::from(bounds.size.height),
                        id.clone(),
                    )
                }) // rules-allow: the log line owns its ids
                .collect();
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.iter()
                .map(|(top, height, id)| format!("{id}={top:.1}+{height:.1}"))
                .collect::<Vec<_>>()
                .join(" ")
        });
        if rows != last {
            eprintln!(
                "watch {frame} {} {cost} {rows}",
                started.elapsed().as_millis()
            );
            last = rows;
        }
        if every > 0
            && frame.is_multiple_of(every)
            && let Ok(Ok(image)) = this.update_in(cx, |_, window, _| window.render_to_image())
            && let Err(error) = image.save(dir.join(format!("watch-{frame:05}.png")))
        {
            eprintln!("snapshot watch: {error}");
        }
        frame += 1;
        wait(cx.background_executor(), 8).await;
    }
    eprintln!("watch done {frame} frames");
}

#[expect(
    clippy::future_not_send,
    reason = "it inspects the window on GPUI's foreground executor"
)]
async fn wait_until_settled(name: &str, this: &WeakEntity<Workspace>, cx: &AsyncWindowContext) {
    for _ in 0..100 {
        wait(cx.background_executor(), 100).await;
        if !super::selection::PENDING.get()
            && this
                .read_with(cx, |this, cx| {
                    settled(this, cx) && (name != "live-history" || !this.history_pending())
                })
                .unwrap_or(true)
        {
            break;
        }
    }
    let history_settled = name != "live-history"
        || this
            .read_with(cx, |this, _| !this.history_pending())
            .unwrap_or(true);
    assert!(
        !super::selection::PENDING.get() && !sidebar::title_scroll_pending() && history_settled,
        "snapshot {name} timed out"
    );
}

impl Workspace {
    pub(in crate::ui) fn start_snapshots(window: &Window, cx: &Context<Self>) {
        let Some(dir) = std::env::var_os("MOBIUS_SNAPSHOT").map(PathBuf::from) else {
            return;
        };
        let only = std::env::var("MOBIUS_SNAPSHOT_ONLY").ok();
        cx.spawn_in(window, async move |this, cx| {
            for _ in 0..200 {
                wait(cx.background_executor(), 100).await;
                let ready = this.read_with(cx, |this, _| {
                    this.client.link.is_ready() && this.client.state.gateway.is_some()
                });
                if ready.unwrap_or(true) {
                    break;
                }
            }
            if let Err(error) = std::fs::create_dir_all(&dir) {
                eprintln!("snapshot {}: {error}", dir.display());
            }
            let viewport = this
                .update_in(cx, |this, window, cx| {
                    if let Some(appearance) = forced_appearance() {
                        this.appearance = appearance;
                        this.refresh_appearance(cx);
                    }
                    window.viewport_size()
                })
                .unwrap_or(size(px(1600.), px(1000.)));
            let scenarios = PACKAGES.into_iter().flatten();
            for (name, step) in scenarios.filter(|(name, _)| selected(name, only.as_deref())) {
                // Menu close callbacks may update Workspace themselves.
                let dismissed = cx.update(|window, cx| {
                    dismiss_menu(window, cx);
                    window.close_all_dialogs(cx);
                    cx.stop_active_drag(window);
                });
                report("dismiss", dismissed);
                let stepped = this.update_in(cx, |this, window, cx| {
                    let undos = UNDO.with(|list| list.take());
                    if !undos.is_empty() {
                        for undo in undos {
                            undo(this);
                        }
                        // An undone colour change needs the palette rebuilt.
                        this.refresh_appearance(cx);
                    }
                    window.resize(viewport);
                    this.sidebar_resize.update(cx, |state, _| state.clear());
                    this.content_resize.update(cx, |state, _| state.clear());
                    this.navigation_visible = true;
                    step(this, window, cx);
                });
                report(name, stepped);
                wait_until_settled(name, &this, cx).await;
                wait(cx.background_executor(), 800).await;
                // Draw explicitly: a locked or sleeping display delivers no frames.
                report("draw", cx.update(|window, cx| window.draw(cx).clear(cx)));
                let settle = if name.starts_with("connectors-") { 1200 } else { 300 };
                wait(cx.background_executor(), settle).await;
                report("draw", cx.update(|window, cx| window.draw(cx).clear(cx)));
                let verified = this.update_in(cx, |this, _, cx| content::verify_content_action(name, this, cx));
                report(name, verified);
                let path = dir.join(format!("{name}.png"));
                let saved = this.update_in(cx, |_, window, _| {
                    window.render_to_image().map(|image| image.save(&path))
                });
                eprintln!("snapshot {name}: {:?}", saved.map(|r| r.map(|r| r.is_ok())));
                if let Some(hold) = std::env::var("MOBIUS_SNAPSHOT_HOLD_MS")
                    .ok()
                    .and_then(|ms| ms.parse().ok())
                {
                    wait(cx.background_executor(), hold).await;
                }
                if let Some(bounds) = probed() {
                    eprintln!("probe {name}: before {bounds:?}");
                }
                capture_clicks(name, &dir, &this, cx).await;
                capture_strip(name, &dir, &this, cx).await;
                clear_probe();
                watch_live(name, &dir, &this, cx).await;
                if name.starts_with("perf") {
                    reset_renders();
                    // Drive 30 frames a second, as the display link would for a visible window.
                    let mut drawing = Duration::ZERO;
                    for _ in 0..300 {
                        wait(cx.background_executor(), 33).await;
                        let started = std::time::Instant::now();
                        report("draw", cx.update(|window, cx| window.draw(cx).clear(cx)));
                        drawing += started.elapsed();
                    }
                    eprintln!("perf {name}: mean draw {:?}", drawing / 300);
                    let [workspace, transcript, catalog] =
                        RENDERS.each_ref().map(|count| count.load(Ordering::Relaxed));
                    eprintln!(
                        "perf {name}: 10s renders workspace={workspace} transcript={transcript} catalog={catalog}"
                    );
                }
            }
            report("quit", cx.update(|_, cx| cx.quit()));
        })
        .detach();
    }
}
