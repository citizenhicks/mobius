//! Window-scoped observation, X11 input, and AT-SPI2 accessibility on the gateway's private display.

mod keymap;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor, IoSlice};
use std::os::fd::AsFd as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::ImageEncoder as _;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use serde::Deserialize;
use serde_json::{Value, json};
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::image::{BitsPerPixel, ColorComponent, Image};
use x11rb::protocol::Event;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::damage::{ConnectionExt as _, Damage, ReportLevel};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
    ConfigureWindowAux, ConnectionExt as _, EventMask, GrabMode, GrabStatus, InputFocus,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, MapState, Pixmap, StackMode,
    VisualClass, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use self::keymap::{KeyStroke, Keymap, SHIFT, SpareKeyBinding, keysym, unicode_keysym};
use super::desktop_semantics::{Bounds, frame_digest};
use super::linux_a11y::{LinuxA11y, TargetQuery};
use crate::computer_runtime::config;
use crate::{Error, Result};
use mobius::SessionId;

const X11_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CACHED_SHOTS: usize = 8;

// DefaultStream polls indefinitely, including inside reply(), check(), and flush().
struct BoundedStream {
    inner: DefaultStream,
    deadline: Mutex<Instant>,
    failed: AtomicBool,
}

impl BoundedStream {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self
            .deadline
            .lock()
            .map_err(|_poisoned| io::Error::other("X11 desktop deadline is poisoned"))?
            .saturating_duration_since(Instant::now());
        if self.failed.load(Ordering::Relaxed) || remaining.is_zero() {
            self.failed.store(true, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 desktop timed out",
            ));
        }
        Ok(remaining)
    }
}

impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::POLLIN;
        }
        if mode.writable() {
            flags |= PollFlags::POLLOUT;
        }
        let mut fds = [PollFd::new(self.inner.as_fd(), flags)];
        loop {
            let timeout = PollTimeout::try_from(self.remaining()?).map_err(io::Error::other)?;
            match poll(&mut fds, timeout) {
                Ok(0) | Err(Errno::EINTR) => {}
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read(&self, bytes: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.remaining()?;
        self.inner.read(bytes, fds)
    }

    fn write(&self, bytes: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.remaining()?;
        self.inner.write(bytes, fds)
    }

    fn write_vectored(
        &self,
        bytes: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.remaining()?;
        self.inner.write_vectored(bytes, fds)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Windows,
    ScreenshotWindow {
        #[serde(rename = "windowId")]
        window: Window,
    },
    Screenshot {
        #[serde(rename = "afterAction", default)]
        after_action: bool,
    },
    Click {
        #[serde(rename = "screenshotId")]
        screenshot: String,
        x: f64,
        y: f64,
        button: Button,
        clicks: u8,
    },
    Move {
        #[serde(rename = "screenshotId")]
        screenshot: String,
        x: f64,
        y: f64,
    },
    Drag {
        #[serde(rename = "screenshotId")]
        screenshot: String,
        x: f64,
        y: f64,
        #[serde(rename = "toX")]
        to_x: f64,
        #[serde(rename = "toY")]
        to_y: f64,
    },
    Scroll {
        #[serde(rename = "screenshotId")]
        screenshot: String,
        x: f64,
        y: f64,
        #[serde(rename = "deltaX")]
        delta_x: f64,
        #[serde(rename = "deltaY")]
        delta_y: f64,
    },
    TypeWindowText {
        #[serde(rename = "windowId")]
        window: Window,
        text: String,
    },
    PressWindowKey {
        #[serde(rename = "windowId")]
        window: Window,
        key: String,
        modifiers: Vec<String>,
    },
    Inspect {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        query: Option<String>,
        #[serde(default)]
        changes: bool,
    },
    Press {
        #[serde(rename = "elementId")]
        element_id: String,
    },
    SetValue {
        #[serde(rename = "elementId")]
        element_id: String,
        text: String,
    },
    ClickElement {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        query: String,
        role: Option<String>,
        near: Option<String>,
        #[serde(rename = "timeoutMs")]
        timeout_ms: Option<u64>,
        #[serde(default)]
        visual: bool,
    },
    Fill {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        field: String,
        text: String,
        #[serde(default)]
        submit: bool,
        #[serde(rename = "timeoutMs")]
        timeout_ms: Option<u64>,
    },
    WaitFor {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        text: Option<String>,
        gone: Option<String>,
        role: Option<String>,
        #[serde(rename = "timeoutMs")]
        timeout_ms: Option<u64>,
    },
    SetToggle {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        label: String,
        on: bool,
        near: Option<String>,
        #[serde(rename = "timeoutMs")]
        timeout_ms: Option<u64>,
    },
    Locate {
        #[serde(rename = "windowId")]
        window: Option<Window>,
        pid: Option<u32>,
        query: String,
        role: Option<String>,
        near: Option<String>,
        #[serde(default)]
        visual: bool,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Button {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

#[derive(Clone, Copy)]
struct Screenshot {
    window: Window,
    geometry: Geometry,
    width: u32,
    height: u32,
    captured: Instant,
}

struct FrameDigestEntry {
    digest: [u8; 32],
    width: u32,
    height: u32,
}

pub(super) struct Control<'a> {
    pub(super) held: &'a AtomicBool,
    pub(super) cancelled: &'a AtomicBool,
}

impl Control<'_> {
    fn check(&self) -> Result<()> {
        if self.held.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire) {
            return Err(failure(
                "desktop execution was cancelled or taken over by the user",
            ));
        }
        Ok(())
    }
}

pub(super) struct Desktop {
    connection: RustConnection<BoundedStream>,
    root: Window,
    clients: Atom,
    title: Atom,
    utf8: Atom,
    pid: Atom,
    at_spi_bus: Atom,
    damage_available: bool,
    damages: HashMap<Window, Damage>,
    damaged: HashSet<Window>,
    known: HashSet<Window>,
    redirected: HashSet<Window>,
    screenshots: HashMap<String, Screenshot>,
    frame_hashes: HashMap<Window, FrameDigestEntry>,
    keymap: Option<Keymap>,
    a11y: LinuxA11y,
    session: Option<SessionId>,
    last_action: Option<Window>,
    input_submitted: Cell<bool>,
}

impl Desktop {
    pub(super) fn connect(display: &str, authentication: &[u8]) -> Result<Self> {
        let number = display
            .strip_prefix(':')
            .filter(|value| !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()))
            .ok_or_else(|| failure("invalid private display"))?;
        let cookie = parse_auth_cookie(authentication)?;
        let socket = std::os::unix::net::UnixStream::connect(format!("/tmp/.X11-unix/X{number}"))?;
        let (stream, _) = DefaultStream::from_unix_stream(socket).map_err(xerror)?;
        let stream = BoundedStream {
            inner: stream,
            deadline: Mutex::new(Instant::now() + X11_TIMEOUT),
            failed: AtomicBool::new(false),
        };
        let connection = RustConnection::connect_to_stream_with_auth_info(
            stream,
            0,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            cookie,
        )
        .map_err(xerror)?;
        connection
            .composite_query_version(0, 4)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        connection
            .xtest_get_version(2, 2)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        let damage_available = connection
            .damage_query_version(1, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        let root = connection
            .setup()
            .roots
            .first()
            .ok_or_else(|| failure("private display has no screen"))?
            .root;
        let clients = atom(&connection, b"_NET_CLIENT_LIST")?;
        let title = atom(&connection, b"_NET_WM_NAME")?;
        let utf8 = atom(&connection, b"UTF8_STRING")?;
        let pid = atom(&connection, b"_NET_WM_PID")?;
        let at_spi_bus = atom(&connection, b"AT_SPI_BUS")?;
        Ok(Self {
            connection,
            root,
            clients,
            title,
            utf8,
            pid,
            at_spi_bus,
            damage_available,
            damages: HashMap::new(),
            damaged: HashSet::new(),
            known: HashSet::new(),
            redirected: HashSet::new(),
            screenshots: HashMap::new(),
            frame_hashes: HashMap::new(),
            keymap: None,
            a11y: LinuxA11y::new(),
            session: None,
            last_action: None,
            input_submitted: Cell::new(false),
        })
    }

    pub(super) fn begin(&mut self, session: &SessionId) {
        if self.session.as_ref() != Some(session) {
            self.session = Some(session.share());
            self.invalidate();
        }
        self.last_action = None;
    }

    pub(super) fn invalidate(&mut self) {
        self.screenshots.clear();
        self.frame_hashes.clear();
        self.known.clear();
        self.damaged.clear();
        self.a11y.invalidate();
        self.last_action = None;
    }

    pub(super) fn timed_out(&self) -> bool {
        self.connection.stream().failed.load(Ordering::Relaxed)
    }

    pub(super) fn input_submitted(&self) -> bool {
        self.input_submitted.get()
    }

    pub(super) fn request(
        &mut self,
        session: &SessionId,
        begin: bool,
        value: Value,
        control: &Control<'_>,
    ) -> Result<Value> {
        if self.timed_out() {
            return Err(failure("X11 desktop timed out"));
        }
        self.input_submitted.set(false);
        *self
            .connection
            .stream()
            .deadline
            .lock()
            .map_err(|_poisoned| failure("X11 desktop deadline is poisoned"))? =
            Instant::now() + X11_TIMEOUT;
        if begin {
            self.begin(session);
        }
        let request = serde_json::from_value(value).map_err(|error| {
            self.last_action = None;
            Error::Invalid(format!(
                "unsupported or invalid Linux desktop action: {error}"
            ))
        })?;
        self.perform(request, control)
    }

    fn perform(&mut self, request: Request, control: &Control<'_>) -> Result<Value> {
        if !matches!(
            request,
            Request::Windows
                | Request::ScreenshotWindow { .. }
                | Request::Screenshot { .. }
                | Request::Inspect { .. }
                | Request::WaitFor { .. }
                | Request::Locate { .. }
        ) {
            self.last_action = None;
        }
        control.check()?;
        self.events()?;
        match request {
            Request::Windows => self.windows(),
            Request::ScreenshotWindow { window } => self.capture(window, false, control),
            Request::Screenshot { after_action: true } => {
                let window = self
                    .last_action
                    .ok_or_else(|| failure("no window action to observe"))?;
                self.settle_after_action(window, control)?;
                self.capture(window, true, control)
            }
            Request::Screenshot {
                after_action: false,
            } => Err(failure("Linux capture requires a selected window")),
            Request::TypeWindowText { window, text } => self.type_text(window, &text, control),
            Request::PressWindowKey {
                window,
                key,
                modifiers,
            } => self.press_key(window, &key, &modifiers, control),
            Request::Inspect { .. }
            | Request::Press { .. }
            | Request::SetValue { .. }
            | Request::ClickElement { .. }
            | Request::Fill { .. }
            | Request::WaitFor { .. }
            | Request::SetToggle { .. }
            | Request::Locate { .. } => self.perform_semantic(request, control),
            request => self.pointer(request, control),
        }
    }

    fn events(&mut self) -> Result<()> {
        while let Some(event) = self.connection.poll_for_event().map_err(xerror)? {
            match event {
                Event::DestroyNotify(event) => self.forget_window(event.window),
                Event::UnmapNotify(event) => self.clear_window_observations(event.window),
                Event::ConfigureNotify(event) => {
                    self.screenshots
                        .retain(|_, shot| shot.window != event.window);
                    self.frame_hashes.remove(&event.window);
                }
                Event::MappingNotify(_) => {
                    self.keymap = None;
                }
                Event::DamageNotify(event) => {
                    self.damaged.insert(event.drawable);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn forget_window(&mut self, window: Window) {
        self.known.remove(&window);
        self.redirected.remove(&window);
        self.damaged.remove(&window);
        if let Some(damage) = self.damages.remove(&window) {
            drop(self.connection.damage_destroy(damage));
        }
        self.clear_window_observations(window);
    }

    fn clear_window_observations(&mut self, window: Window) {
        self.screenshots.retain(|_, shot| shot.window != window);
        self.frame_hashes.remove(&window);
        if self.last_action == Some(window) {
            self.last_action = None;
        }
    }

    fn ensure_damage(&mut self, window: Window) {
        if !self.damage_available || self.damages.contains_key(&window) {
            return;
        }
        let Ok(damage) = self.connection.generate_id() else {
            return;
        };
        if self
            .connection
            .damage_create(damage, window, ReportLevel::NON_EMPTY)
            .ok()
            .and_then(|cookie| cookie.check().ok())
            .is_some()
        {
            self.damages.insert(window, damage);
        }
    }

    fn clear_damage(&mut self, window: Window) {
        self.damaged.remove(&window);
        if let Some(&damage) = self.damages.get(&window) {
            drop(
                self.connection
                    .damage_subtract(damage, x11rb::NONE, x11rb::NONE),
            );
            drop(self.connection.flush());
        }
    }

    fn settle_after_action(&mut self, window: Window, control: &Control<'_>) -> Result<()> {
        let timing = config::desktop_runtime();
        if !self.damage_available || !self.damages.contains_key(&window) {
            return Ok(());
        }
        let started = Instant::now();
        let first_deadline = started + Duration::from_millis(timing.settle_first_event_ms);
        let max_deadline = started + Duration::from_millis(timing.settle_max_ms);
        let quiet = Duration::from_millis(timing.settle_quiet_ms);
        let mut last_change: Option<Instant> = None;
        loop {
            control.check()?;
            self.events()?;
            let now = Instant::now();
            if self.damaged.remove(&window) {
                self.clear_damage(window);
                last_change = Some(now);
            }
            if let Some(seen) = last_change {
                if now.saturating_duration_since(seen) >= quiet || now >= max_deadline {
                    return Ok(());
                }
            } else if now >= first_deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    fn windows(&mut self) -> Result<Value> {
        let reply = self
            .connection
            .get_property(false, self.root, self.clients, AtomEnum::WINDOW, 0, 128)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        let candidates = reply.value32().into_iter().flatten().collect::<Vec<_>>();
        self.known.clear();
        let mut pending = Vec::with_capacity(candidates.len());
        for window in candidates {
            let Ok((geometry, _)) = self.geometry_with_visual(window) else {
                continue;
            };
            self.connection
                .change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )
                .map_err(xerror)?
                .check()
                .map_err(xerror)?;
            self.known.insert(window);
            let title_cookie = self
                .connection
                .get_property(false, window, self.title, self.utf8, 0, 256)
                .map_err(xerror)?;
            let pid_cookie = self
                .connection
                .get_property(false, window, self.pid, AtomEnum::CARDINAL, 0, 1)
                .map_err(xerror)?;
            pending.push((window, geometry, title_cookie, pid_cookie));
        }
        let mut result = Vec::with_capacity(pending.len());
        for (window, geometry, title_cookie, pid_cookie) in pending {
            let title = title_cookie.reply().map_err(xerror)?;
            let pid = pid_cookie.reply().map_err(xerror)?;
            result.push(json!({
                "windowId": window,
                "title": String::from_utf8_lossy(&title.value),
                "pid": pid.value32().and_then(|mut values| values.next()),
                "width": geometry.width,
                "height": geometry.height
            }));
        }
        Ok(Value::Array(result))
    }

    fn geometry_with_visual(&self, window: Window) -> Result<(Geometry, u32)> {
        if window == self.root || window == 0 {
            return Err(failure("choose a window from desktop.windows()"));
        }
        let attrs_cookie = self
            .connection
            .get_window_attributes(window)
            .map_err(xerror)?;
        let geom_cookie = self.connection.get_geometry(window).map_err(xerror)?;
        let pos_cookie = self
            .connection
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(xerror)?;
        let attributes = attrs_cookie.reply().map_err(xerror)?;
        if attributes.map_state != MapState::VIEWABLE
            || attributes.class != WindowClass::INPUT_OUTPUT
        {
            return Err(failure("the selected window is not visible"));
        }
        let dimensions = geom_cookie.reply().map_err(xerror)?;
        let position = pos_cookie.reply().map_err(xerror)?;
        if dimensions.width == 0
            || dimensions.height == 0
            || dimensions.width > 8192
            || dimensions.height > 8192
            || u32::from(dimensions.width) * u32::from(dimensions.height) > 20_000_000
        {
            return Err(failure("the selected window exceeds capture limits"));
        }
        Ok((
            Geometry {
                x: position.dst_x,
                y: position.dst_y,
                width: dimensions.width,
                height: dimensions.height,
            },
            attributes.visual,
        ))
    }

    fn selected(&self, window: Window) -> Result<Geometry> {
        if !self.known.contains(&window) {
            return Err(failure("choose a current window from desktop.windows()"));
        }
        Ok(self.geometry_with_visual(window)?.0)
    }

    fn selected_with_visual(&self, window: Window) -> Result<(Geometry, u32)> {
        if !self.known.contains(&window) {
            return Err(failure("choose a current window from desktop.windows()"));
        }
        self.geometry_with_visual(window)
    }

    #[expect(
        clippy::set_contains_or_insert,
        reason = "a window is recorded as redirected only after the redirect succeeds"
    )]
    fn capture(
        &mut self,
        window: Window,
        after_action: bool,
        control: &Control<'_>,
    ) -> Result<Value> {
        let (geometry, visual_id) = self.selected_with_visual(window)?;
        self.ensure_damage(window);
        if !self.redirected.contains(&window) {
            self.connection
                .composite_redirect_window(window, Redirect::AUTOMATIC)
                .map_err(xerror)?
                .check()
                .map_err(xerror)?;
            self.redirected.insert(window);
        }
        let pixmap = self.connection.generate_id().map_err(xerror)?;
        self.connection
            .composite_name_window_pixmap(window, pixmap)
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        let pixels = self.pixels(pixmap, visual_id, geometry);
        let released = self
            .connection
            .free_pixmap(pixmap)
            .map_err(xerror)?
            .check()
            .map_err(xerror);
        let pixels = pixels?;
        released?;
        control.check()?;
        if self.selected(window)? != geometry {
            return Err(failure("window changed during capture; capture again"));
        }
        let digest = frame_digest(pixels.as_raw());
        let id = uuid::Uuid::new_v4().to_string();
        if self.screenshots.len() >= MAX_CACHED_SHOTS {
            self.screenshots.clear();
        }
        if self.frame_hashes.len() >= MAX_CACHED_SHOTS {
            self.frame_hashes.clear();
        }
        if after_action
            && let Some(prev) = self.frame_hashes.get(&window)
            && prev.digest == digest
        {
            let shot = Screenshot {
                window,
                geometry,
                width: prev.width,
                height: prev.height,
                captured: Instant::now(),
            };
            let reply = json!({
                "screenshotId": id,
                "windowId": window,
                "width": shot.width,
                "height": shot.height,
                "unchanged": true
            });
            self.screenshots.insert(id, shot);
            return Ok(reply);
        }
        let max_side = config::desktop_runtime().screenshot_max_side;
        let rgb = resize_fast(pixels, max_side);
        let png = encode_fast_png(&rgb)?;
        let shot = Screenshot {
            window,
            geometry,
            width: rgb.width(),
            height: rgb.height(),
            captured: Instant::now(),
        };
        let reply = json!({
            "screenshotId": id,
            "windowId": window,
            "width": shot.width,
            "height": shot.height,
            "coordinates": "Use image pixels from this screenshot; input focuses the selected window.",
            "png": base64::engine::general_purpose::STANDARD.encode(png)
        });
        self.frame_hashes.insert(
            window,
            FrameDigestEntry {
                digest,
                width: shot.width,
                height: shot.height,
            },
        );
        self.screenshots.insert(id, shot);
        Ok(reply)
    }

    fn pixels(
        &self,
        pixmap: Pixmap,
        visual_id: u32,
        geometry: Geometry,
    ) -> Result<image::RgbImage> {
        let visual = self
            .connection
            .setup()
            .roots
            .first()
            .ok_or_else(|| failure("private display has no screen"))?
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|candidate| {
                candidate.visual_id == visual_id && candidate.class == VisualClass::TRUE_COLOR
            })
            .ok_or_else(|| failure("window requires a true-color visual"))?;
        let (pixels, _) = Image::get(
            &self.connection,
            pixmap,
            0,
            0,
            geometry.width,
            geometry.height,
        )
        .map_err(xerror)?;
        unpack_true_color_pixels(
            &pixels,
            geometry.width,
            geometry.height,
            visual.red_mask,
            visual.green_mask,
            visual.blue_mask,
        )
    }

    fn observed(&self, id: &str) -> Result<Screenshot> {
        let shot = self
            .screenshots
            .get(id)
            .copied()
            .ok_or_else(|| failure("screenshot is stale; capture the window again"))?;
        if shot.captured.elapsed() >= Duration::from_secs(60)
            || self.selected(shot.window)? != shot.geometry
        {
            return Err(failure(
                "window changed or screenshot expired; capture again",
            ));
        }
        Ok(shot)
    }

    fn focus(&self, window: Window, geometry: Geometry, control: &Control<'_>) -> Result<()> {
        control.check()?;
        if self.selected(window)? != geometry {
            return Err(failure("window changed before input"));
        }
        let mut frame = window;
        for _ in 0..32 {
            let tree = self
                .connection
                .query_tree(frame)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?;
            if tree.parent == self.root {
                break;
            }
            if tree.parent == 0 {
                return Err(failure("window left the private display"));
            }
            frame = tree.parent;
        }
        self.connection
            .configure_window(
                frame,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        self.connection
            .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        Ok(())
    }

    fn motion(&self, shot: Screenshot, point: (i16, i16), control: &Control<'_>) -> Result<()> {
        control.check()?;
        if self.selected(shot.window)? != shot.geometry {
            return Err(failure("window changed during input"));
        }
        let (x, y) = self.root_point(shot, point)?;
        if !self.uncovered(shot.window, x, y)? {
            return Err(failure("another window covers this point; capture again"));
        }
        self.input_submitted.set(true);
        self.connection
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, CURRENT_TIME, self.root, x, y, 0)
            .map_err(xerror)?
            .check()
            .map_err(xerror)
    }

    fn root_point(&self, shot: Screenshot, point: (i16, i16)) -> Result<(i16, i16)> {
        let x = i16::try_from(i32::from(shot.geometry.x) + i32::from(point.0)).map_err(xerror)?;
        let y = i16::try_from(i32::from(shot.geometry.y) + i32::from(point.1)).map_err(xerror)?;
        let screen = self
            .connection
            .setup()
            .roots
            .first()
            .ok_or_else(|| failure("private display has no screen"))?;
        if !u16::try_from(x).is_ok_and(|x| x < screen.width_in_pixels)
            || !u16::try_from(y).is_ok_and(|y| y < screen.height_in_pixels)
        {
            return Err(failure(
                "this point is outside the visible desktop; move the window and capture again",
            ));
        }
        Ok((x, y))
    }

    fn uncovered(&self, window: Window, x: i16, y: i16) -> Result<bool> {
        let mut current = self.root;
        for _ in 0..32 {
            if current == window {
                return Ok(true);
            }
            let child = self
                .connection
                .translate_coordinates(self.root, current, x, y)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?
                .child;
            if child == 0 {
                break;
            }
            current = child;
        }
        Ok(false)
    }

    fn settle(&self, shot: Screenshot, point: (i16, i16), control: &Control<'_>) -> Result<()> {
        let (x, y) = self.root_point(shot, point)?;
        let deadline = Instant::now() + Duration::from_millis(250);
        while !self.uncovered(shot.window, x, y)? && Instant::now() < deadline {
            control.check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn input(&self, kind: u8, code: u8) -> Result<()> {
        self.input_submitted.set(true);
        self.connection
            .xtest_fake_input(kind, code, CURRENT_TIME, self.root, 0, 0, 0)
            .map_err(xerror)?
            .check()
            .map_err(xerror)
    }

    fn queue_input(&self, kind: u8, code: u8) -> Result<()> {
        self.input_submitted.set(true);
        let _cookie = self
            .connection
            .xtest_fake_input(kind, code, CURRENT_TIME, self.root, 0, 0, 0)
            .map_err(xerror)?;
        Ok(())
    }

    fn sync_server(&self) -> Result<()> {
        self.connection.flush().map_err(xerror)?;
        let _focus = self
            .connection
            .get_input_focus()
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        Ok(())
    }

    fn with_server<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        self.connection
            .grab_server()
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        let _release = ReleaseServer(&self.connection);
        action()
    }

    fn button(
        &self,
        shot: Screenshot,
        point: (i16, i16),
        button: u8,
        control: &Control<'_>,
    ) -> Result<()> {
        self.with_server(|| {
            self.pointer_ready(shot.window)?;
            self.motion(shot, point, control)?;
            self.queue_input(BUTTON_PRESS_EVENT, button)?;
            self.queue_input(BUTTON_RELEASE_EVENT, button)?;
            self.sync_server()
        })
    }

    fn scroll_batched(
        &self,
        shot: Screenshot,
        point: (i16, i16),
        horizontal: i32,
        vertical: i32,
        control: &Control<'_>,
    ) -> Result<()> {
        if horizontal == 0 && vertical == 0 {
            return Ok(());
        }
        self.with_server(|| {
            self.pointer_ready(shot.window)?;
            self.motion(shot, point, control)?;
            for (steps, positive, negative) in [(horizontal, 7, 6), (vertical, 5, 4)] {
                let button = if steps > 0 { positive } else { negative };
                for _ in 0..steps.unsigned_abs() {
                    self.queue_input(BUTTON_PRESS_EVENT, button)?;
                    self.queue_input(BUTTON_RELEASE_EVENT, button)?;
                }
            }
            self.sync_server()
        })
    }

    fn require_released_input(&self, message: &str) -> Result<()> {
        let mask = self
            .connection
            .query_pointer(self.root)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .mask;
        if u16::from(mask) != 0 {
            return Err(failure(message));
        }
        Ok(())
    }

    fn pointer_ready(&self, window: Window) -> Result<()> {
        self.require_released_input("release mouse buttons and keyboard modifiers before input")?;
        let status = self
            .connection
            .grab_pointer(
                false,
                window,
                EventMask::NO_EVENT,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                CURRENT_TIME,
            )
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .status;
        if status != GrabStatus::SUCCESS {
            return Err(failure(
                "another application has grabbed the pointer; finish its interaction first",
            ));
        }
        self.connection
            .ungrab_pointer(CURRENT_TIME)
            .map_err(xerror)?
            .check()
            .map_err(xerror)
    }

    fn pointer(&mut self, request: Request, control: &Control<'_>) -> Result<Value> {
        let (id, x, y) = match &request {
            Request::Click {
                screenshot, x, y, ..
            }
            | Request::Move { screenshot, x, y }
            | Request::Drag {
                screenshot, x, y, ..
            }
            | Request::Scroll {
                screenshot, x, y, ..
            } => (screenshot, *x, *y),
            _ => return Err(failure("unsupported Linux desktop action")),
        };
        let shot = self.observed(id)?;
        let point = shot.point(x, y)?;
        let destination = match &request {
            Request::Drag { to_x, to_y, .. } => Some(shot.point(*to_x, *to_y)?),
            _ => None,
        };
        let scroll = match &request {
            Request::Scroll {
                delta_x, delta_y, ..
            } => Some((scroll_steps(*delta_x)?, scroll_steps(*delta_y)?)),
            _ => None,
        };
        if matches!(&request, Request::Click { clicks, .. } if !(1..=2).contains(clicks)) {
            return Err(failure("click count must be one or two"));
        }
        self.focus(shot.window, shot.geometry, control)?;
        self.settle(shot, point, control)?;
        self.ensure_damage(shot.window);
        self.clear_damage(shot.window);
        self.screenshots.clear();
        self.a11y.clear_elements();
        match request {
            Request::Click { button, clicks, .. } => {
                let button = match button {
                    Button::Left => 1,
                    Button::Right => 3,
                };
                for _ in 0..clicks {
                    self.button(shot, point, button, control)?;
                }
            }
            Request::Drag { .. } => self.drag(
                shot,
                point,
                destination.ok_or_else(|| failure("missing drag destination"))?,
                control,
            )?,
            Request::Scroll { .. } => {
                let (horizontal, vertical) =
                    scroll.ok_or_else(|| failure("missing scroll delta"))?;
                self.scroll_batched(shot, point, horizontal, vertical, control)?;
            }
            Request::Move { .. } => self.with_server(|| {
                self.pointer_ready(shot.window)?;
                self.motion(shot, point, control)
            })?,
            _ => return Err(failure("not a pointer request")),
        }
        self.last_action = Some(shot.window);
        Ok(json!(true))
    }

    fn drag(
        &self,
        shot: Screenshot,
        from: (i16, i16),
        to: (i16, i16),
        control: &Control<'_>,
    ) -> Result<()> {
        self.with_server(|| {
            self.pointer_ready(shot.window)?;
            self.motion(shot, from, control)?;
            self.input(BUTTON_PRESS_EVENT, 1)
        })?;
        let result = (|| {
            for step in 1..=10 {
                std::thread::sleep(Duration::from_millis(20));
                let point = (
                    i16::try_from(
                        i32::from(from.0) + (i32::from(to.0) - i32::from(from.0)) * step / 10,
                    )
                    .map_err(xerror)?,
                    i16::try_from(
                        i32::from(from.1) + (i32::from(to.1) - i32::from(from.1)) * step / 10,
                    )
                    .map_err(xerror)?,
                );
                self.with_server(|| self.motion(shot, point, control))?;
            }
            Ok(())
        })();
        let released = self.input(BUTTON_RELEASE_EVENT, 1);
        result.and(released)
    }

    fn keyboard_mapping(&mut self) -> Result<&Keymap> {
        if self.keymap.is_none() {
            self.keymap = Some(Keymap::load(&self.connection)?);
        }
        self.keymap
            .as_ref()
            .ok_or_else(|| failure("keyboard mapping unavailable"))
    }

    fn type_text(&mut self, window: Window, text: &str, control: &Control<'_>) -> Result<Value> {
        if text.len() > 4096 || text.chars().any(char::is_control) {
            return Err(failure(
                "typeWindowText accepts up to 4096 bytes of plain text",
            ));
        }
        let _keymap = self.keyboard_mapping()?;
        let (shift_code, level3_code, spare_keycode, width) = {
            let map = self
                .keymap
                .as_ref()
                .ok_or_else(|| failure("keyboard mapping unavailable"))?;
            (
                map.shift_code,
                map.level3_code,
                map.spare_keycode,
                map.keysyms_per_keycode,
            )
        };
        let planned = {
            let map = self
                .keymap
                .as_ref()
                .ok_or_else(|| failure("keyboard mapping unavailable"))?;
            plan_typed_chars(text, map, spare_keycode)?
        };
        let geometry = self.selected(window)?;
        self.focus(window, geometry, control)?;
        self.ensure_damage(window);
        self.clear_damage(window);
        self.screenshots.clear();
        self.a11y.clear_elements();
        let chunk_size = config::desktop_runtime().type_chunk_chars.max(1);
        let mut cursor = 0;
        while cursor < planned.len() {
            let item = planned
                .get(cursor)
                .ok_or_else(|| failure("invalid text chunk"))?;
            match item {
                PlannedKey::Mapped(_) => {
                    let end = (cursor + chunk_size).min(planned.len());
                    let mut batch = Vec::with_capacity(end - cursor);
                    while cursor < end {
                        if let Some(&PlannedKey::Mapped(stroke)) = planned.get(cursor) {
                            batch.push(stroke);
                            cursor += 1;
                        } else {
                            break;
                        }
                    }
                    self.type_mapped_batch(
                        window,
                        geometry,
                        &batch,
                        shift_code,
                        level3_code,
                        control,
                    )?;
                }
                &PlannedKey::Unmapped(symbol) => {
                    let spare = spare_keycode.ok_or_else(|| {
                        failure("character is unavailable in this desktop's keyboard layout")
                    })?;
                    let binding = SpareKeyBinding::bind(&self.connection, spare, width, symbol)?;
                    self.key_event(window, geometry, binding.code(), &[], control)?;
                    drop(binding);
                    cursor += 1;
                }
            }
        }
        self.last_action = Some(window);
        Ok(json!(true))
    }

    fn type_mapped_batch(
        &self,
        window: Window,
        geometry: Geometry,
        strokes: &[KeyStroke],
        shift_code: Option<u8>,
        level3_code: Option<u8>,
        control: &Control<'_>,
    ) -> Result<()> {
        self.with_server(|| {
            self.keyboard_ready(window, geometry, control)?;
            for &stroke in strokes {
                let mut modifiers = [0_u8; 2];
                let mut count = 0_usize;
                if stroke.shift {
                    let code = shift_code.ok_or_else(|| failure("Shift keycode unavailable"))?;
                    if let Some(slot) = modifiers.get_mut(count) {
                        *slot = code;
                        count += 1;
                    }
                }
                if stroke.level3 {
                    let code = level3_code
                        .ok_or_else(|| failure("Level-3 modifier keycode unavailable"))?;
                    if let Some(slot) = modifiers.get_mut(count) {
                        *slot = code;
                        count += 1;
                    }
                }
                let active = modifiers.get(..count).unwrap_or(&[]);
                self.queue_key_chord(stroke.code, active)?;
            }
            self.sync_server()
        })
    }

    fn press_key(
        &mut self,
        window: Window,
        key: &str,
        modifiers: &[String],
        control: &Control<'_>,
    ) -> Result<Value> {
        if modifiers.len() > 4 {
            return Err(failure("too many key modifiers"));
        }
        let symbol = keysym(key)?;
        let (stroke, mut codes) = {
            let mapping = self.keyboard_mapping()?;
            let stroke = mapping.key(symbol)?;
            let mut codes = modifiers
                .iter()
                .map(|modifier| mapping.modifier_code(modifier))
                .collect::<Result<Vec<_>>>()?;
            if stroke.shift {
                codes.push(mapping.key(SHIFT)?.code);
            }
            if stroke.level3 {
                codes.push(
                    mapping
                        .level3_code
                        .ok_or_else(|| failure("Level-3 modifier unavailable"))?,
                );
            }
            (stroke, codes)
        };
        codes.sort_unstable();
        codes.dedup();
        let geometry = self.selected(window)?;
        self.focus(window, geometry, control)?;
        self.ensure_damage(window);
        self.clear_damage(window);
        self.screenshots.clear();
        self.a11y.clear_elements();
        self.key_event(window, geometry, stroke.code, &codes, control)?;
        self.last_action = Some(window);
        Ok(json!(true))
    }

    fn keyboard_ready(
        &self,
        window: Window,
        geometry: Geometry,
        control: &Control<'_>,
    ) -> Result<()> {
        control.check()?;
        if self.selected(window)? != geometry
            || self
                .connection
                .get_input_focus()
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?
                .focus
                != window
        {
            return Err(failure("keyboard focus or window changed; capture again"));
        }
        self.require_released_input(
            "release mouse buttons and keyboard modifiers, and turn off locked modifiers before typing",
        )?;
        let status = self
            .connection
            .grab_keyboard(
                false,
                window,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .status;
        if status != GrabStatus::SUCCESS {
            return Err(failure(
                "another application has grabbed the keyboard; finish its interaction first",
            ));
        }
        self.connection
            .ungrab_keyboard(CURRENT_TIME)
            .map_err(xerror)?
            .check()
            .map_err(xerror)
    }

    fn queue_key_chord(&self, code: u8, modifiers: &[u8]) -> Result<()> {
        let mut pressed = 0_usize;
        let result = modifiers.iter().chain([&code]).try_for_each(|key| {
            self.queue_input(KEY_PRESS_EVENT, *key)?;
            pressed += 1;
            Ok(())
        });
        let released = [code]
            .iter()
            .chain(modifiers.iter().rev())
            .skip(modifiers.len() + 1 - pressed)
            .map(|key| self.queue_input(KEY_RELEASE_EVENT, *key))
            .fold(Ok(()), Result::and);
        result.and(released)
    }

    fn key_event(
        &self,
        window: Window,
        geometry: Geometry,
        code: u8,
        modifiers: &[u8],
        control: &Control<'_>,
    ) -> Result<()> {
        self.with_server(|| {
            self.keyboard_ready(window, geometry, control)?;
            self.queue_key_chord(code, modifiers)?;
            self.sync_server()
        })
    }

    fn at_spi_bus_address(&self) -> Option<String> {
        if let Some(reply) = self
            .connection
            .get_property(false, self.root, self.at_spi_bus, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            && !reply.value.is_empty()
        {
            let value = String::from_utf8_lossy(&reply.value);
            let trimmed = value.trim_matches(['\0', ' ', '\n', '\r']);
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        std::env::var("AT_SPI_BUS_ADDRESS")
            .ok()
            .filter(|value| !value.trim().is_empty())
    }

    fn resolve_window_meta(
        &self,
        window: Option<Window>,
        pid: Option<u32>,
    ) -> Result<(Window, Option<u32>, String)> {
        let target = if let Some(window) = window {
            let _geometry = self.selected(window)?;
            window
        } else if let Some(id) = pid {
            if self.known.contains(&id) {
                let _geometry = self.selected(id)?;
                id
            } else {
                self.find_window_by_pid(id)?
            }
        } else {
            return Err(failure("pass a windowId from desktop.windows()"));
        };
        let title_cookie = self
            .connection
            .get_property(false, target, self.title, self.utf8, 0, 256)
            .map_err(xerror)?;
        let pid_cookie = self
            .connection
            .get_property(false, target, self.pid, AtomEnum::CARDINAL, 0, 1)
            .map_err(xerror)?;
        let title =
            String::from_utf8_lossy(&title_cookie.reply().map_err(xerror)?.value).into_owned();
        let found_pid = pid_cookie
            .reply()
            .map_err(xerror)?
            .value32()
            .and_then(|mut values| values.next())
            .or(pid);
        Ok((target, found_pid, title))
    }

    fn find_window_by_pid(&self, expected_pid: u32) -> Result<Window> {
        for &window in &self.known {
            if let Ok(cookie) =
                self.connection
                    .get_property(false, window, self.pid, AtomEnum::CARDINAL, 0, 1)
                && let Ok(reply) = cookie.reply()
                && reply.value32().and_then(|mut values| values.next()) == Some(expected_pid)
            {
                return Ok(window);
            }
        }
        Err(failure(
            "no observed Linux window matches that pid; call desktop.windows() first",
        ))
    }

    fn click_bounds(
        &mut self,
        window: Window,
        bounds: Bounds,
        control: &Control<'_>,
    ) -> Result<()> {
        let geometry = self.selected(window)?;
        let (cx, cy) = bounds.center();
        let rel_x = cx - f64::from(geometry.x);
        let rel_y = cy - f64::from(geometry.y);
        let shot = Screenshot {
            window,
            geometry,
            width: u32::from(geometry.width),
            height: u32::from(geometry.height),
            captured: Instant::now(),
        };
        let point = shot.point(rel_x, rel_y)?;
        self.focus(window, geometry, control)?;
        self.settle(shot, point, control)?;
        self.ensure_damage(window);
        self.clear_damage(window);
        self.screenshots.clear();
        self.button(shot, point, 1, control)?;
        self.last_action = Some(window);
        Ok(())
    }

    fn perform_semantic(&mut self, request: Request, control: &Control<'_>) -> Result<Value> {
        let bus = self.at_spi_bus_address();
        match request {
            Request::Inspect {
                window,
                pid,
                query,
                changes,
            } => {
                let (window_id, found_pid, title) = self.resolve_window_meta(window, pid)?;
                self.a11y.inspect(
                    bus.as_deref(),
                    window_id,
                    found_pid,
                    &title,
                    query.as_deref(),
                    changes,
                )
            }
            Request::Press { element_id } => {
                if let Some(bounds) = self.a11y.press(bus.as_deref(), &element_id)?
                    && let Some(window) = self.last_action
                {
                    self.click_bounds(window, bounds, control)?;
                }
                Ok(json!(true))
            }
            Request::SetValue { element_id, text } => {
                if let Some(bounds) = self.a11y.set_value(bus.as_deref(), &element_id, &text)?
                    && let Some(window) = self.last_action
                {
                    self.click_bounds(window, bounds, control)?;
                    drop(self.type_text(window, &text, control)?);
                }
                Ok(json!(true))
            }
            Request::ClickElement {
                window,
                pid,
                query,
                role,
                near,
                timeout_ms,
                visual,
            } => self
                .semantic_click(
                    SemanticScope {
                        bus: bus.as_deref(),
                        window,
                        pid,
                        timeout_ms: timeout_ms.unwrap_or(0),
                    },
                    &query,
                    role.as_deref(),
                    near.as_deref(),
                    control,
                )
                .map_err(|error| {
                    if visual {
                        failure(&format!(
                            "{error}; Linux has no local visual grounder—use screenshotWindow instead"
                        ))
                    } else {
                        error
                    }
                }),
            Request::Fill {
                window,
                pid,
                field,
                text,
                submit,
                timeout_ms,
            } => self.semantic_fill(
                SemanticScope {
                    bus: bus.as_deref(),
                    window,
                    pid,
                    timeout_ms: timeout_ms.unwrap_or(0),
                },
                &field,
                &text,
                submit,
                control,
            ),
            Request::WaitFor {
                window,
                pid,
                text,
                gone,
                role,
                timeout_ms,
            } => self.semantic_wait(
                SemanticScope {
                    bus: bus.as_deref(),
                    window,
                    pid,
                    timeout_ms: timeout_ms.unwrap_or(3000),
                },
                text.as_deref(),
                gone.as_deref(),
                role.as_deref(),
                control,
            ),
            Request::SetToggle {
                window,
                pid,
                label,
                on,
                near,
                timeout_ms,
            } => self.semantic_toggle(
                SemanticScope {
                    bus: bus.as_deref(),
                    window,
                    pid,
                    timeout_ms: timeout_ms.unwrap_or(0),
                },
                &label,
                on,
                near.as_deref(),
                control,
            ),
            Request::Locate {
                window,
                pid,
                query,
                role,
                near,
                visual,
            } => {
                let (window_id, found_pid, title) = self.resolve_window_meta(window, pid)?;
                match self.a11y.resolve_target(
                    bus.as_deref(),
                    &TargetQuery {
                        pid: found_pid,
                        title: &title,
                        query: &query,
                        role: role.as_deref(),
                        near: near.as_deref(),
                        toggle_only: false,
                    },
                ) {
                    Ok(target) => Ok(json!({
                        "found": true,
                        "source": "atspi",
                        "windowId": window_id,
                        "elementId": target.id,
                        "role": target.role,
                        "label": target.label,
                        "bounds": target.bounds.map(|b| json!({"x": b.x, "y": b.y, "width": b.width, "height": b.height})),
                    })),
                    Err(error) => Ok(json!({
                        "found": false,
                        "windowId": window_id,
                        "reason": if visual {
                            format!(
                                "{error}; Linux has no local visual grounder—use screenshotWindow instead"
                            )
                        } else {
                            error.to_string()
                        },
                    })),
                }
            }
            _ => Err(failure("unsupported Linux semantic action")),
        }
    }

    fn complete_semantic_activation(
        &mut self,
        window_id: Window,
        activated: bool,
        bounds: Option<Bounds>,
        missing: &str,
        control: &Control<'_>,
    ) -> Result<()> {
        if activated {
            self.ensure_damage(window_id);
            self.clear_damage(window_id);
            self.screenshots.clear();
            self.last_action = Some(window_id);
            return Ok(());
        }
        let bounds = bounds.ok_or_else(|| failure(missing))?;
        self.click_bounds(window_id, bounds, control)
    }

    fn semantic_click(
        &mut self,
        scope: SemanticScope<'_>,
        query: &str,
        role: Option<&str>,
        near: Option<&str>,
        control: &Control<'_>,
    ) -> Result<Value> {
        let (window_id, found_pid, title) = self.resolve_window_meta(scope.window, scope.pid)?;
        let target = poll_until(scope.timeout_ms.min(10_000), control, || {
            self.a11y.resolve_target(
                scope.bus,
                &TargetQuery {
                    pid: found_pid,
                    title: &title,
                    query,
                    role,
                    near,
                    toggle_only: false,
                },
            )
        })?;
        let is_text_input = matches!(target.role.as_str(), "text" | "entry" | "password text");
        let activated = if is_text_input {
            self.a11y
                .grab_focus(scope.bus, &target.bus_name, &target.object_path)?
        } else {
            target.has_actions
                && self
                    .a11y
                    .do_action(scope.bus, &target.bus_name, &target.object_path, 0)?
        };
        self.complete_semantic_activation(
            window_id,
            activated,
            target.bounds,
            "matched Linux element has neither AT-SPI action nor screen bounds",
            control,
        )?;
        Ok(json!({
            "clicked": true,
            "role": target.role,
            "label": target.label,
            "via": if activated { "atspi" } else { "x11" },
        }))
    }

    fn semantic_fill(
        &mut self,
        scope: SemanticScope<'_>,
        field: &str,
        text: &str,
        submit: bool,
        control: &Control<'_>,
    ) -> Result<Value> {
        let (window_id, found_pid, title) = self.resolve_window_meta(scope.window, scope.pid)?;
        let target = poll_until(scope.timeout_ms.min(10_000), control, || {
            self.a11y.resolve_field(scope.bus, found_pid, &title, field)
        })?;
        let wrote =
            self.a11y
                .set_text_contents(scope.bus, &target.bus_name, &target.object_path, text)?;
        if !wrote {
            if let Some(bounds) = target.bounds {
                self.click_bounds(window_id, bounds, control)?;
            }
            drop(self.type_text(window_id, text, control)?);
        }
        if submit {
            if wrote {
                let focused =
                    self.a11y
                        .grab_focus(scope.bus, &target.bus_name, &target.object_path)?;
                if !focused && let Some(bounds) = target.bounds {
                    self.click_bounds(window_id, bounds, control)?;
                }
            }
            drop(self.press_key(window_id, "return", &[], control)?);
        }
        self.last_action = Some(window_id);
        Ok(json!({"filled": true, "label": target.label, "submitted": submit}))
    }

    fn semantic_wait(
        &mut self,
        scope: SemanticScope<'_>,
        text: Option<&str>,
        gone: Option<&str>,
        role: Option<&str>,
        control: &Control<'_>,
    ) -> Result<Value> {
        if text.is_none() && gone.is_none() {
            return Err(failure("waitFor requires `text` or `gone`"));
        }
        let (window_id, found_pid, title) = self.resolve_window_meta(scope.window, scope.pid)?;
        let started = Instant::now();
        let deadline = started + Duration::from_millis(scope.timeout_ms.min(30_000));
        loop {
            control.check()?;
            if self
                .a11y
                .matches_condition(scope.bus, found_pid, &title, text, gone, role)?
            {
                return Ok(json!({
                    "matched": true,
                    "windowId": window_id,
                    "elapsedMs": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                }));
            }
            if Instant::now() >= deadline {
                return Err(failure("waitFor condition timed out on Linux window"));
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    fn semantic_toggle(
        &mut self,
        scope: SemanticScope<'_>,
        label: &str,
        on: bool,
        near: Option<&str>,
        control: &Control<'_>,
    ) -> Result<Value> {
        let (window_id, found_pid, title) = self.resolve_window_meta(scope.window, scope.pid)?;
        let target = poll_until(scope.timeout_ms.min(10_000), control, || {
            self.a11y.resolve_target(
                scope.bus,
                &TargetQuery {
                    pid: found_pid,
                    title: &title,
                    query: label,
                    role: None,
                    near,
                    toggle_only: true,
                },
            )
        })?;
        if target.toggle == Some(on) {
            return Ok(json!({"changed": false, "on": on, "label": target.label}));
        }
        let activated = target.has_actions
            && self
                .a11y
                .do_action(scope.bus, &target.bus_name, &target.object_path, 0)?;
        self.complete_semantic_activation(
            window_id,
            activated,
            target.bounds,
            "matched toggle has no AT-SPI action or bounds",
            control,
        )?;
        Ok(json!({"changed": true, "on": on, "label": target.label}))
    }
}

#[derive(Clone, Copy)]
struct SemanticScope<'a> {
    bus: Option<&'a str>,
    window: Option<Window>,
    pid: Option<u32>,
    timeout_ms: u64,
}

fn poll_until<T>(
    timeout_ms: u64,
    control: &Control<'_>,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        control.check()?;
        match attempt() {
            Ok(value) => return Ok(value),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(60));
            }
            Err(error) => return Err(error),
        }
    }
}

enum PlannedKey {
    Mapped(KeyStroke),
    Unmapped(u32),
}

fn plan_typed_chars(
    text: &str,
    map: &Keymap,
    spare_keycode: Option<u8>,
) -> Result<Vec<PlannedKey>> {
    let mut out = Vec::with_capacity(text.len());
    for character in text.chars() {
        let symbol = unicode_keysym(character);
        if let Some(stroke) = map.lookup(symbol) {
            out.push(PlannedKey::Mapped(stroke));
        } else if spare_keycode.is_some() {
            out.push(PlannedKey::Unmapped(symbol));
        } else {
            return Err(failure(
                "character is unavailable in this desktop's keyboard layout",
            ));
        }
    }
    Ok(out)
}

fn unpack_true_color_pixels(
    pixels: &Image<'_>,
    width: u16,
    height: u16,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
) -> Result<image::RgbImage> {
    let w = usize::from(width);
    let h = usize::from(height);
    let raw = pixels.data();
    let row_bytes = raw.len().checked_div(h).unwrap_or(0);
    // Fast-path: 32-bit BGRX/RGBX little-endian pixels (standard Xvnc/Xvfb depth 24/32).
    let bgrx = red_mask == 0x00ff_0000 && green_mask == 0x0000_ff00 && blue_mask == 0x0000_00ff;
    let rgbx = red_mask == 0x0000_00ff && green_mask == 0x0000_ff00 && blue_mask == 0x00ff_0000;
    if pixels.bits_per_pixel() == BitsPerPixel::B32 && (bgrx || rgbx) && row_bytes >= w * 4 {
        let mut out = vec![0_u8; w * h * 3];
        for y in 0..h {
            let src_row = raw.get(y * row_bytes..y * row_bytes + w * 4);
            let dst_row = out.get_mut(y * w * 3..(y + 1) * w * 3);
            if let (Some(src_row), Some(dst_row)) = (src_row, dst_row) {
                for (&[b0, b1, b2, _], [d0, d1, d2]) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                {
                    if bgrx {
                        *d0 = b2;
                        *d1 = b1;
                        *d2 = b0;
                    } else {
                        *d0 = b0;
                        *d1 = b1;
                        *d2 = b2;
                    }
                }
            }
        }
        return image::RgbImage::from_raw(u32::from(width), u32::from(height), out)
            .ok_or_else(|| failure("window pixel buffer size mismatch"));
    }
    let [red, green, blue] = [red_mask, green_mask, blue_mask].map(ColorComponent::from_mask);
    let [red, green, blue] = [
        red.map_err(xerror)?,
        green.map_err(xerror)?,
        blue.map_err(xerror)?,
    ];
    Ok(image::RgbImage::from_fn(
        u32::from(width),
        u32::from(height),
        |x, y| {
            let pixel = pixels.get_pixel(
                u16::try_from(x).unwrap_or(u16::MAX),
                u16::try_from(y).unwrap_or(u16::MAX),
            );
            let [r, _] = red.decode(pixel).to_be_bytes();
            let [g, _] = green.decode(pixel).to_be_bytes();
            let [b, _] = blue.decode(pixel).to_be_bytes();
            image::Rgb([r, g, b])
        },
    ))
}

fn resize_fast(pixels: image::RgbImage, max_side: u32) -> image::RgbImage {
    if pixels.width() <= max_side && pixels.height() <= max_side {
        return pixels;
    }
    image::DynamicImage::ImageRgb8(pixels)
        .resize(max_side, max_side, ResizeFilter::Triangle)
        .into_rgb8()
}

fn encode_fast_png(image: &image::RgbImage) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let encoder = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilter::Sub);
    encoder
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(xerror)?;
    Ok(out.into_inner())
}

fn parse_auth_cookie(authentication: &[u8]) -> Result<Vec<u8>> {
    let auth = std::str::from_utf8(authentication)
        .ok()
        .and_then(|value| value.split_whitespace().last())
        .filter(|value| value.len() == 32 && value.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| failure("private display authentication unavailable"))?;
    (0..32)
        .step_by(2)
        .map(|offset| {
            let pair = auth
                .get(offset..offset + 2)
                .ok_or_else(|| failure("private display authentication unavailable"))?;
            u8::from_str_radix(pair, 16).map_err(xerror)
        })
        .collect()
}

struct ReleaseServer<'a>(&'a RustConnection<BoundedStream>);

impl Drop for ReleaseServer<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.ungrab_server() {
            tracing::debug!(%error, "private X11 server ungrab failed");
        }
        if let Err(error) = self.0.flush() {
            tracing::debug!(%error, "private X11 flush failed");
        }
    }
}

impl Screenshot {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the coordinates are checked to lie inside the u16 window geometry"
    )]
    fn point(self, x: f64, y: f64) -> Result<(i16, i16)> {
        if !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x >= f64::from(self.width)
            || y >= f64::from(self.height)
        {
            return Err(failure("coordinates must be inside the window screenshot"));
        }
        Ok((
            (x * f64::from(self.geometry.width) / f64::from(self.width)) as i16,
            (y * f64::from(self.geometry.height) / f64::from(self.height)) as i16,
        ))
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the delta is bounded to 10,000, so at most 250 steps"
)]
fn scroll_steps(delta: f64) -> Result<i32> {
    if !delta.is_finite() || delta.abs() > 10_000.0 {
        return Err(failure("scroll delta exceeds its limit"));
    }
    Ok((delta.abs() / 40.0).ceil() as i32 * if delta < 0.0 { -1 } else { 1 })
}

fn atom(connection: &impl Connection, name: &[u8]) -> Result<Atom> {
    Ok(connection
        .intern_atom(false, name)
        .map_err(xerror)?
        .reply()
        .map_err(xerror)?
        .atom)
}

fn failure(message: &str) -> Error {
    Error::Internal(message.to_owned())
}

fn xerror(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("private X11 desktop: {error}"))
}

#[cfg(test)]
mod tests;
