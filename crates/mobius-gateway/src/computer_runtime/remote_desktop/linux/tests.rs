use super::*;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use x11rb::protocol::xproto::{CreateWindowAux, PropMode};
use x11rb::wrapper::ConnectionExt as _;

fn fixture_desktop(display: &str, authority: &Path) -> Desktop {
    let authentication = Command::new("xauth")
        .arg("-f")
        .arg(authority)
        .args(["list", display])
        .output()
        .unwrap();
    assert!(authentication.status.success());
    Desktop::connect(display, &authentication.stdout).unwrap()
}

#[test]
fn coordinates_and_scroll_are_bounded_in_window_pixels() {
    let shot = Screenshot {
        window: 1,
        geometry: Geometry {
            x: -40,
            y: 20,
            width: 2560,
            height: 1440,
        },
        width: 1280,
        height: 720,
        captured: Instant::now(),
    };
    assert_eq!(shot.point(640.0, 360.0).unwrap(), (1280, 720));
    for (x, y) in [(-1.0, 0.0), (1280.0, 0.0), (0.0, 720.0), (f64::NAN, 0.0)] {
        assert!(shot.point(x, y).is_err());
    }
    assert_eq!(scroll_steps(-1.0).unwrap(), -1);
    assert_eq!(scroll_steps(0.0).unwrap(), 0);
    assert_eq!(scroll_steps(10000.0).unwrap(), 250);
    assert!(scroll_steps(f64::INFINITY).is_err());
    assert!(scroll_steps(10001.0).is_err());
}

#[test]
fn keymap_handles_level3_spare_unicode_and_aliases() {
    // Keycodes 8..=11, 4 keysyms per keycode:
    // 8: 'a', 'A', 'ä' (0xe4), 0
    // 9: Shift_L (0xffe1)
    // 10: ISO_Level3_Shift (0xfe03)
    // 11: spare (all zeros)
    let table = [
        0x61, 0x41, 0xe4, 0, 0xffe1, 0, 0, 0, 0xfe03, 0, 0, 0, 0, 0, 0, 0,
    ];
    let map = Keymap::from_table(8, 11, 4, &table);
    assert_eq!(
        map.lookup(0xe4),
        Some(KeyStroke {
            code: 8,
            shift: false,
            level3: true,
        })
    );
    assert_eq!(map.spare_keycode, Some(11));
    let planned = plan_typed_chars("aä—", &map, map.spare_keycode).unwrap();
    assert_eq!(planned.len(), 3);
    assert!(matches!(planned[0], PlannedKey::Mapped(_)));
    assert!(matches!(planned[1], PlannedKey::Mapped(_)));
    assert!(matches!(planned[2], PlannedKey::Unmapped(0x0100_2014)));
    assert_eq!(keysym("Enter").unwrap(), 0xff0d);
    assert_eq!(keysym("Backspace").unwrap(), 0xff08);
    assert_eq!(keysym("esc").unwrap(), 0xff1b);
}

#[test]
fn fast_resize_and_png_encoding_produce_valid_png() {
    let source = image::RgbImage::from_fn(2000, 1000, |x, y| {
        image::Rgb([(x % 255) as u8, (y % 255) as u8, 42])
    });
    let resized = resize_fast(source, 1280);
    assert_eq!(resized.dimensions(), (1280, 640));
    let encoded = encode_fast_png(&resized).unwrap();
    let decoded = image::load_from_memory(&encoded).unwrap().to_rgb8();
    assert_eq!(decoded.dimensions(), (1280, 640));
}

static FIXTURE_DISPLAY: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Fixture {
    server: Child,
    _directory: tempfile::TempDir,
    desktop: Desktop,
    client: RustConnection<BoundedStream>,
    red: Window,
    blue: Window,
    _allocation: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = self.server.kill() {
            eprintln!("Xvfb fixture was already gone: {error}");
        }
        if let Err(error) = self.server.wait() {
            eprintln!("Xvfb fixture could not be reaped: {error}");
        }
    }
}

impl Fixture {
    fn start() -> Self {
        Self::start_depth(24)
    }

    fn start_depth(depth: u8) -> Self {
        let allocation = FIXTURE_DISPLAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("Xauthority");
        let number = (100..200)
            .find(|number| {
                !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
                    && !Path::new(&format!("/tmp/.X{number}-lock")).exists()
            })
            .unwrap();
        let display = format!(":{number}");
        assert!(
            Command::new("xauth")
                .arg("-f")
                .arg(&authority)
                .args(["add", &display, ".", "0123456789abcdef0123456789abcdef"])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        let server = Command::new("Xvfb")
            .args([
                &display,
                "-screen",
                "0",
                &format!("800x600x{depth}"),
                "-nolisten",
                "tcp",
                "-auth",
            ])
            .arg(&authority)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let desktop = fixture_desktop(&display, &authority);
        let client = fixture_desktop(&display, &authority).connection;
        let root = client.setup().roots[0].root;
        let red = fixture_window(&client, root, 30, 30, 0x00ff_0000, "Red selected window");
        let blue = fixture_window(&client, root, 50, 50, 0x0000_00ff, "Blue unrelated window");
        client
            .change_property32(
                PropMode::REPLACE,
                root,
                desktop.clients,
                AtomEnum::WINDOW,
                &[red, blue],
            )
            .unwrap()
            .check()
            .unwrap();
        Self {
            server,
            _directory: directory,
            desktop,
            client,
            red,
            blue,
            _allocation: allocation,
        }
    }

    fn request(&mut self, value: Value) -> Result<Value> {
        let held = AtomicBool::new(false);
        let cancelled = AtomicBool::new(false);
        self.desktop.request(
            &mobius::SessionId::new("session")?,
            false,
            value,
            &Control {
                held: &held,
                cancelled: &cancelled,
            },
        )
    }

    fn input_event(&self) -> Event {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(event @ (Event::ButtonPress(_) | Event::KeyPress(_))) =
                self.client.poll_for_event().unwrap()
            {
                return event;
            }
            assert!(Instant::now() < deadline, "fixture input event timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn fixture_window(
    client: &impl Connection,
    root: Window,
    x: i16,
    y: i16,
    color: u32,
    title: &str,
) -> Window {
    let window = client.generate_id().unwrap();
    client
        .create_window(
            client.setup().roots[0].root_depth,
            window,
            root,
            x,
            y,
            200,
            160,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(color)
                .event_mask(EventMask::BUTTON_PRESS | EventMask::KEY_PRESS),
        )
        .unwrap()
        .check()
        .unwrap();
    client
        .change_property8(
            PropMode::REPLACE,
            window,
            atom(client, b"_NET_WM_NAME").unwrap(),
            atom(client, b"UTF8_STRING").unwrap(),
            title.as_bytes(),
        )
        .unwrap()
        .check()
        .unwrap();
    client.map_window(window).unwrap().check().unwrap();
    window
}

#[test]
#[ignore = "requires a disposable Xvfb display and xauth; never uses the user's desktop"]
fn x11_captures_only_selected_window_and_targets_input() {
    let mut fixture = Fixture::start();
    fixture
        .desktop
        .begin(&mobius::SessionId::new("session").unwrap());
    let windows = fixture.request(json!({"action":"windows"})).unwrap();
    assert_eq!(windows.as_array().unwrap().len(), 2);
    assert!(
        fixture
            .request(json!({"action":"screenshot_window","windowId":fixture.desktop.root}))
            .is_err()
    );
    let shot = fixture
        .request(json!({"action":"screenshot_window","windowId":fixture.red}))
        .unwrap();
    let png = base64::engine::general_purpose::STANDARD
        .decode(shot["png"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&png).unwrap().to_rgb8();
    assert_eq!(
        image.get_pixel(60, 60).0,
        [255, 0, 0],
        "overlapping blue window must not leak into red capture"
    );
    assert_eq!(image.dimensions(), (200, 160));
    fixture.request(json!({"action":"click","screenshotId":shot["screenshotId"],"x":60,"y":60,"button":"left","clicks":1})).unwrap();
    let Event::ButtonPress(clicked) = fixture.input_event() else {
        panic!("expected button press");
    };
    assert_eq!(
        (clicked.event, clicked.event_x, clicked.event_y),
        (fixture.red, 60, 60)
    );
    let after = fixture
        .request(json!({"action":"screenshot","afterAction":true}))
        .unwrap();
    assert_eq!(after["windowId"], fixture.red);
    fixture
        .request(
            json!({"action":"press_window_key","windowId":fixture.red,"key":"a","modifiers":[]}),
        )
        .unwrap();
    let Event::KeyPress(keyed) = fixture.input_event() else {
        panic!("expected key press");
    };
    assert_eq!(keyed.event, fixture.red);
    assert!(fixture.request(json!({"action":"click","screenshotId":shot["screenshotId"],"x":60,"y":60,"button":"left","clicks":1})).is_err());
    fixture
        .desktop
        .begin(&mobius::SessionId::new("session").unwrap());
    assert!(
        fixture
            .request(json!({"action":"screenshot","afterAction":true}))
            .is_err()
    );
    let held = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    assert!(
        fixture
            .desktop
            .request(
                &mobius::SessionId::new("another-session").unwrap(),
                true,
                json!({"action":"apps"}),
                &Control {
                    held: &held,
                    cancelled: &cancelled
                }
            )
            .is_err()
    );
    assert!(fixture.desktop.known.is_empty() && fixture.desktop.screenshots.is_empty());
    drop(fixture);
}

#[test]
#[ignore = "requires a disposable Xvfb display and xauth; never uses the user's desktop"]
fn x11_rejects_stale_closed_unknown_and_taken_over_windows() {
    let mut fixture = Fixture::start();
    fixture
        .desktop
        .begin(&mobius::SessionId::new("session").unwrap());
    fixture.request(json!({"action":"windows"})).unwrap();
    assert!(
        fixture
            .request(json!({"action":"screenshot_window","windowId":9999}))
            .is_err()
    );
    let shot = fixture
        .request(json!({"action":"screenshot_window","windowId":fixture.red}))
        .unwrap();
    fixture
        .client
        .configure_window(fixture.red, &ConfigureWindowAux::new().x(40))
        .unwrap()
        .check()
        .unwrap();
    assert!(
        fixture
            .request(json!({"action":"move","screenshotId":shot["screenshotId"],"x":5,"y":5}))
            .is_err()
    );
    fixture
        .client
        .configure_window(fixture.red, &ConfigureWindowAux::new().x(-30))
        .unwrap()
        .check()
        .unwrap();
    let offscreen = fixture
        .request(json!({"action":"screenshot_window","windowId":fixture.red}))
        .unwrap();
    assert!(fixture.request(json!({"action":"click","screenshotId":offscreen["screenshotId"],"x":5,"y":5,"button":"left","clicks":1})).is_err());
    let caps = fixture
        .desktop
        .keyboard_mapping()
        .unwrap()
        .key(0xffe5)
        .unwrap()
        .code;
    fixture.desktop.input(KEY_PRESS_EVENT, caps).unwrap();
    fixture.desktop.input(KEY_RELEASE_EVENT, caps).unwrap();
    assert!(
        fixture
            .request(json!({"action":"type_window_text","windowId":fixture.red,"text":"abc"}))
            .is_err()
    );
    fixture.desktop.input(KEY_PRESS_EVENT, caps).unwrap();
    fixture.desktop.input(KEY_RELEASE_EVENT, caps).unwrap();
    fixture.desktop.invalidate();
    assert!(
        fixture.desktop.known.is_empty()
            && fixture.desktop.screenshots.is_empty()
            && fixture.desktop.last_action.is_none()
    );
    assert!(
        fixture
            .request(json!({"action":"screenshot_window","windowId":fixture.red}))
            .is_err()
    );
    fixture.request(json!({"action":"windows"})).unwrap();
    let shot = fixture
        .request(json!({"action":"screenshot_window","windowId":fixture.red}))
        .unwrap();
    fixture
        .desktop
        .screenshots
        .get_mut(shot["screenshotId"].as_str().unwrap())
        .unwrap()
        .captured = Instant::now() - Duration::from_secs(61);
    assert!(
        fixture
            .request(json!({"action":"move","screenshotId":shot["screenshotId"],"x":5,"y":5}))
            .is_err()
    );
    fixture
        .client
        .destroy_window(fixture.red)
        .unwrap()
        .check()
        .unwrap();
    assert!(
        fixture
            .request(json!({"action":"screenshot_window","windowId":fixture.red}))
            .is_err()
    );
    let held = AtomicBool::new(true);
    let cancelled = AtomicBool::new(false);
    assert!(
        fixture
            .desktop
            .perform(
                Request::ScreenshotWindow {
                    window: fixture.blue
                },
                &Control {
                    held: &held,
                    cancelled: &cancelled
                }
            )
            .is_err()
    );
    held.store(false, Ordering::Release);
    cancelled.store(true, Ordering::Release);
    assert!(
        fixture
            .desktop
            .perform(
                Request::ScreenshotWindow {
                    window: fixture.blue
                },
                &Control {
                    held: &held,
                    cancelled: &cancelled
                }
            )
            .is_err()
    );
    drop(fixture);
}

struct Gtk3Fixture {
    children: Vec<Child>,
    _directory: tempfile::TempDir,
    desktop: Desktop,
    window: Window,
    _allocation: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Gtk3Fixture {
    fn drop(&mut self) {
        for child in self.children.iter_mut().rev() {
            drop(child.kill());
            drop(child.wait());
        }
    }
}

const GTK3_APP_SCRIPT: &str = r#"
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

win = Gtk.Window(title="Mobius Linux Live Test")
win.set_default_size(640, 420)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
box.set_border_width(12)
win.add(box)

status = Gtk.Label(label="Status: Ready")
box.pack_start(status, False, False, 0)

bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
for title in ("Compose Message", "Preferences", "Save Changes", "Archive Thread"):
    btn = Gtk.Button(label=title)
    btn.connect("clicked", lambda _w, t=title: status.set_text(f"Status: Clicked {t}"))
    bar.pack_start(btn, False, False, 0)
box.pack_start(bar, False, False, 0)

for item in ("Invoice 2026", "Receipt 2025"):
    row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12)
    lbl = Gtk.Label(label=item)
    row.pack_start(lbl, False, False, 0)
    open_btn = Gtk.Button(label="Open")
    open_btn.connect("clicked", lambda _w, i=item: status.set_text(f"Status: Opened {i}"))
    row.pack_start(open_btn, False, False, 0)
    del_btn = Gtk.Button(label="Remove")
    del_btn.connect("clicked", lambda _w, i=item: status.set_text(f"Status: Removed {i}"))
    row.pack_start(del_btn, False, False, 0)
    box.pack_start(row, False, False, 0)

entry = Gtk.Entry()
entry.set_placeholder_text("Email Address")
entry.get_accessible().set_name("Email Address")
entry.connect("activate", lambda e: status.set_text(f"Status: Submitted {e.get_text()}"))
box.pack_start(entry, False, False, 0)

notes = Gtk.Entry()
notes.set_placeholder_text("Unicode Notes")
notes.get_accessible().set_name("Unicode Notes")
notes.connect("changed", lambda e: status.set_text(f"Status: Notes={e.get_text()}"))
box.pack_start(notes, False, False, 0)

toggle = Gtk.CheckButton(label="Auto-save")
toggle.connect("toggled", lambda t: status.set_text(f"Status: Auto-save={'ON' if t.get_active() else 'OFF'}"))
box.pack_start(toggle, False, False, 0)

win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
"#;

impl Gtk3Fixture {
    fn start() -> Self {
        let allocation = FIXTURE_DISPLAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("Xauthority");
        let bus_path = directory.path().join("atspi.sock");
        let bus_address = format!("unix:path={}", bus_path.display());
        let number = (100..200)
            .find(|number| {
                !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
                    && !Path::new(&format!("/tmp/.X{number}-lock")).exists()
            })
            .unwrap();
        let display = format!(":{number}");
        assert!(
            Command::new("xauth")
                .arg("-f")
                .arg(&authority)
                .args(["add", &display, ".", "0123456789abcdef0123456789abcdef"])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        let mut children = Vec::new();
        children.push(
            Command::new("Xvfb")
                .args([
                    &display,
                    "-screen",
                    "0",
                    "1024x768x24",
                    "-nolisten",
                    "tcp",
                    "-auth",
                ])
                .arg(&authority)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
            assert!(Instant::now() < deadline, "Xvfb did not start");
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut desktop = fixture_desktop(&display, &authority);
        // Publish AT_SPI_BUS on the X11 root window so both desktop.rs and GTK3 discover it.
        desktop
            .connection
            .change_property8(
                PropMode::REPLACE,
                desktop.root,
                desktop.at_spi_bus,
                desktop.utf8,
                bus_address.as_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();

        children.push(
            Command::new("openbox")
                .env("DISPLAY", &display)
                .env("XAUTHORITY", &authority)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        children.push(
            Command::new("dbus-daemon")
                .args([
                    "--config-file=/usr/share/defaults/at-spi2/accessibility.conf",
                    &format!("--address={bus_address}"),
                    "--nofork",
                    "--nopidfile",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let sock_deadline = Instant::now() + Duration::from_secs(5);
        while !bus_path.exists() {
            assert!(
                Instant::now() < sock_deadline,
                "AT-SPI2 dbus-daemon did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        children.push(
            Command::new("/usr/libexec/at-spi2-registryd")
                .env("DISPLAY", &display)
                .env("XAUTHORITY", &authority)
                .env("AT_SPI_BUS_ADDRESS", &bus_address)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        std::thread::sleep(Duration::from_millis(250));
        children.push(
            Command::new("python3")
                .args(["-c", GTK3_APP_SCRIPT])
                .env("DISPLAY", &display)
                .env("XAUTHORITY", &authority)
                .env("AT_SPI_BUS_ADDRESS", &bus_address)
                .env("ACCESSIBILITY_ENABLED", "1")
                .env("GTK_MODULES", "gail:atk-bridge")
                .env("NO_AT_BRIDGE", "0")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );

        desktop.begin(&mobius::SessionId::new("session").unwrap());
        let held = AtomicBool::new(false);
        let cancelled = AtomicBool::new(false);
        let control = Control {
            held: &held,
            cancelled: &cancelled,
        };
        let win_deadline = Instant::now() + Duration::from_secs(10);
        let window = loop {
            let reply = desktop
                .request(
                    &mobius::SessionId::new("session").unwrap(),
                    false,
                    json!({"action": "windows"}),
                    &control,
                )
                .unwrap();
            if let Some(id) = reply.as_array().and_then(|arr| {
                arr.iter().find_map(|entry| {
                    let title = entry.get("title").and_then(Value::as_str).unwrap_or("");
                    if title.contains("Mobius Linux Live Test") {
                        entry
                            .get("windowId")
                            .and_then(Value::as_u64)
                            .and_then(|v| Window::try_from(v).ok())
                    } else {
                        None
                    }
                })
            }) {
                break id;
            }
            assert!(
                Instant::now() < win_deadline,
                "GTK3 window did not appear in _NET_CLIENT_LIST"
            );
            std::thread::sleep(Duration::from_millis(80));
        };
        // Give ATK bridge a moment to register the GTK3 app on AT-SPI2.
        let a11y_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < a11y_deadline {
            if let Ok(reply) = desktop.request(
                &mobius::SessionId::new("session").unwrap(),
                false,
                json!({"action": "inspect", "windowId": window}),
                &control,
            ) && reply
                .get("tree")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains("Preferences"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }

        Self {
            children,
            _directory: directory,
            desktop,
            window,
            _allocation: allocation,
        }
    }

    fn request(&mut self, value: Value) -> Result<Value> {
        let held = AtomicBool::new(false);
        let cancelled = AtomicBool::new(false);
        self.desktop.request(
            &mobius::SessionId::new("session")?,
            false,
            value,
            &Control {
                held: &held,
                cancelled: &cancelled,
            },
        )
    }
}

#[test]
#[ignore = "requires a disposable Xvfb display, Openbox, AT-SPI2 bus, and GTK3"]
fn x11_and_atspi_live_gtk3_semantic_actions_unicode_and_unchanged_gating() {
    let mut fixture = Gtk3Fixture::start();
    let window = fixture.window;

    // 1. Live AT-SPI2 inspect (full outline)
    let t0 = Instant::now();
    let inspected = fixture
        .request(json!({"action": "inspect", "windowId": window}))
        .unwrap();
    let inspect_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let outline = inspected["tree"].as_str().unwrap();
    assert!(
        outline.contains("Preferences"),
        "tree missing Preferences:\n{outline}"
    );
    assert!(
        outline.contains("Invoice 2026"),
        "tree missing Invoice 2026:\n{outline}"
    );
    assert!(
        outline.contains("Auto-save"),
        "tree missing Auto-save:\n{outline}"
    );

    // 2. Live synonym click_element ("settings" -> "Preferences") + wait_for verification
    let t1 = Instant::now();
    let clicked = fixture
        .request(json!({"action": "click_element", "windowId": window, "query": "settings"}))
        .unwrap();
    let click_syn_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(clicked["clicked"], json!(true));
    assert_eq!(clicked["label"], json!("Preferences"));
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Clicked Preferences", "timeoutMs": 3000}))
        .unwrap();

    // 3. Live twin disambiguation ("Open" near "Receipt 2025") + incremental diff
    let t2 = Instant::now();
    let twin = fixture
        .request(json!({
            "action": "click_element",
            "windowId": window,
            "query": "Open",
            "near": "Receipt 2025"
        }))
        .unwrap();
    let click_twin_ms = t2.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(twin["clicked"], json!(true));
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Opened Receipt 2025", "timeoutMs": 3000}))
        .unwrap();
    let diff = fixture
        .request(json!({"action": "inspect", "windowId": window, "changes": true}))
        .unwrap();
    assert!(
        diff["changes"]
            .as_str()
            .unwrap()
            .contains("Opened Receipt 2025"),
        "changes diff should highlight new status: {}",
        diff["changes"]
    );

    // 4. Live semantic fill + submit on Gtk.Entry ("Email Address")
    let t3 = Instant::now();
    let filled = fixture
        .request(json!({
            "action": "fill",
            "windowId": window,
            "field": "Email Address",
            "text": "alice@example.com",
            "submit": true
        }))
        .unwrap();
    let fill_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(filled["filled"], json!(true));
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Submitted alice@example.com", "timeoutMs": 3000}))
        .unwrap();

    // 5. Live set_toggle (ON -> idempotent ON -> OFF)
    let t4 = Instant::now();
    let tog_on = fixture
        .request(
            json!({"action": "set_toggle", "windowId": window, "label": "Auto-save", "on": true}),
        )
        .unwrap();
    let toggle_ms = t4.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tog_on["changed"], json!(true));
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Auto-save=ON", "timeoutMs": 3000}))
        .unwrap();
    let tog_same = fixture
        .request(
            json!({"action": "set_toggle", "windowId": window, "label": "Auto-save", "on": true}),
        )
        .unwrap();
    assert_eq!(tog_same["changed"], json!(false));
    let tog_off = fixture
        .request(
            json!({"action": "set_toggle", "windowId": window, "label": "Auto-save", "on": false}),
        )
        .unwrap();
    assert_eq!(tog_off["changed"], json!(true));
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Auto-save=OFF", "timeoutMs": 3000}))
        .unwrap();

    // 6. Live X11 Unicode typing via cached Keymap + RAII SpareKeyBinding fallback!
    let notes_loc = fixture
        .request(json!({"action": "locate", "windowId": window, "query": "Unicode Notes"}))
        .unwrap();
    assert_eq!(notes_loc["found"], json!(true));
    fixture
        .request(json!({"action": "click_element", "windowId": window, "query": "Unicode Notes"}))
        .unwrap();
    let t5 = Instant::now();
    fixture
        .request(json!({"action": "type_window_text", "windowId": window, "text": "café — π"}))
        .unwrap();
    let unicode_ms = t5.elapsed().as_secs_f64() * 1000.0;
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Notes=café — π", "timeoutMs": 3000}))
        .unwrap();

    // 7. Live screenshot + post-action XDAMAGE settle + unchanged-frame SHA-256 gating.
    // Click Save Changes and settle once so GTK3 finishes repainting before checking unchanged gating.
    fixture
        .request(json!({"action": "click_element", "windowId": window, "query": "Save Changes"}))
        .unwrap();
    fixture
        .request(json!({"action": "wait_for", "windowId": window, "text": "Clicked Save Changes", "timeoutMs": 3000}))
        .unwrap();
    let settled = fixture
        .request(json!({"action": "screenshot", "afterAction": true}))
        .unwrap();
    assert!(settled["png"].is_string());
    // Capture a fresh idle post-action check; once repainted, pixels are stable (unchanged: true).
    let t6 = Instant::now();
    let after = fixture
        .request(json!({"action": "screenshot", "afterAction": true}))
        .unwrap();
    let settle_unchanged_ms = t6.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        after["unchanged"],
        json!(true),
        "expected unchanged=true after repaint settled: {after}"
    );
    assert!(
        after.get("png").is_none(),
        "unchanged frame must omit PNG payload"
    );
    assert_ne!(
        after["screenshotId"], settled["screenshotId"],
        "must mint fresh screenshotId"
    );

    // 8. 10-case live Linux AT-SPI2 semantic accuracy sweep
    let eval_cases: &[(&str, Option<&str>, &str)] = &[
        ("Save Changes", None, "Save Changes"),
        ("Preferences", None, "Preferences"),
        ("Compose Message", None, "Compose Message"),
        ("Archive Thread", None, "Archive Thread"),
        ("settings", None, "Preferences"),
        ("new message", None, "Compose Message"),
        ("Open", Some("Invoice 2026"), "Open"),
        ("Open", Some("Receipt 2025"), "Open"),
        ("Remove", Some("Invoice 2026"), "Remove"),
        ("Remove", Some("Receipt 2025"), "Remove"),
    ];
    let mut matched = 0usize;
    let eval_start = Instant::now();
    for &(query, near, expected_label) in eval_cases {
        let loc = fixture
            .request(json!({
                "action": "locate",
                "windowId": window,
                "query": query,
                "near": near
            }))
            .unwrap();
        if loc["found"] == json!(true) && loc["label"] == json!(expected_label) {
            matched += 1;
        }
    }
    drop(fixture);
    let eval_avg_ms = eval_start.elapsed().as_secs_f64() * 1000.0
        / f64::from(u32::try_from(eval_cases.len()).unwrap());
    assert_eq!(
        matched,
        eval_cases.len(),
        "all 10 live GTK3 AT-SPI2 locate cases must match"
    );

    println!(
        "LINUX_LIVE_GTK3_METRICS: inspect={inspect_ms:.1}ms click_synonym={click_syn_ms:.1}ms click_twin={click_twin_ms:.1}ms fill_submit={fill_ms:.1}ms toggle={toggle_ms:.1}ms unicode_type={unicode_ms:.1}ms settle_unchanged={settle_unchanged_ms:.1}ms locate_accuracy={matched}/{} (avg={eval_avg_ms:.1}ms)",
        eval_cases.len()
    );
}

#[test]
#[ignore = "requires a disposable Xvfb display and xauth; benchmarks before vs after Linux paths"]
fn linux_before_vs_after_live_speed_benchmark() {
    // 1. Screenshot 2560x1440 -> 1280x720 unpack + resize + PNG encode (BEFORE vs AFTER)
    let w = 2560_u16;
    let h = 1440_u16;
    let mut bgrx = vec![0_u8; usize::from(w) * usize::from(h) * 4];
    for (idx, chunk) in bgrx.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = idx % usize::from(w);
        let y = idx / usize::from(w);
        chunk[0] = u8::try_from(x % 251).unwrap();
        chunk[1] = u8::try_from(y % 251).unwrap();
        chunk[2] = u8::try_from((x + y) % 251).unwrap();
        chunk[3] = 255;
    }
    let raw_image = Image::new(
        w,
        h,
        x11rb::image::ScanlinePad::Pad32,
        24,
        BitsPerPixel::B32,
        x11rb::image::ImageOrder::LsbFirst,
        bgrx.into(),
    )
    .unwrap();

    // BEFORE: generic get_pixel + Lanczos3 + default PNG compression
    let t_before_img = Instant::now();
    let [red, green, blue] =
        [0x00ff_0000_u32, 0x0000_ff00, 0x0000_00ff].map(|m| ColorComponent::from_mask(m).unwrap());
    let old_rgb = image::RgbImage::from_fn(u32::from(w), u32::from(h), |x, y| {
        let px = raw_image.get_pixel(u16::try_from(x).unwrap(), u16::try_from(y).unwrap());
        image::Rgb([
            red.decode(px).to_be_bytes()[0],
            green.decode(px).to_be_bytes()[0],
            blue.decode(px).to_be_bytes()[0],
        ])
    });
    let old_resized =
        image::DynamicImage::ImageRgb8(old_rgb).resize(1280, 1280, ResizeFilter::Lanczos3);
    let mut old_png = Cursor::new(Vec::new());
    old_resized
        .write_to(&mut old_png, image::ImageFormat::Png)
        .unwrap();
    let before_img_ms = t_before_img.elapsed().as_secs_f64() * 1000.0;

    // AFTER: 32-bit as_chunks fast unpack + Triangle resize + Fast/Sub PNG
    let t_after_img = Instant::now();
    let new_rgb =
        unpack_true_color_pixels(&raw_image, w, h, 0x00ff_0000, 0x0000_ff00, 0x0000_00ff).unwrap();
    let new_resized = resize_fast(new_rgb, 1280);
    let new_png = encode_fast_png(&new_resized).unwrap();
    let after_img_ms = t_after_img.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(new_resized.dimensions(), (1280, 720));

    // 2. Live Xvfb: 100-char typing + 20-tick scroll + unchanged post-action capture
    let mut fixture = Fixture::start();
    fixture
        .desktop
        .begin(&mobius::SessionId::new("session").unwrap());
    fixture.request(json!({"action": "windows"})).unwrap();
    let shot = fixture
        .request(json!({"action": "screenshot_window", "windowId": fixture.red}))
        .unwrap();
    let sample_text = "The quick brown fox jumps over 12345 lazy dogs in Linux X11 desktop automation benchmark test!!";
    let held = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    let control = Control {
        held: &held,
        cancelled: &cancelled,
    };

    // BEFORE typing simulation: reload keyboard mapping + individual sync input per char
    let t_before_type = Instant::now();
    for ch in sample_text.chars() {
        let map = Keymap::load(&fixture.desktop.connection).unwrap();
        let stroke = map.lookup(unicode_keysym(ch)).unwrap();
        if stroke.shift {
            fixture
                .desktop
                .input(KEY_PRESS_EVENT, map.shift_code.unwrap())
                .unwrap();
        }
        fixture.desktop.input(KEY_PRESS_EVENT, stroke.code).unwrap();
        fixture
            .desktop
            .input(KEY_RELEASE_EVENT, stroke.code)
            .unwrap();
        if stroke.shift {
            fixture
                .desktop
                .input(KEY_RELEASE_EVENT, map.shift_code.unwrap())
                .unwrap();
        }
    }
    let before_type_ms = t_before_type.elapsed().as_secs_f64() * 1000.0;

    // AFTER typing: cached Keymap + chunked batched XTEST
    let t_after_type = Instant::now();
    fixture
        .request(
            json!({"action": "type_window_text", "windowId": fixture.red, "text": sample_text}),
        )
        .unwrap();
    let after_type_ms = t_after_type.elapsed().as_secs_f64() * 1000.0;

    // BEFORE scroll simulation: 20x grab_server + pointer_ready + motion + button
    let geom = fixture.desktop.selected(fixture.red).unwrap();
    let s = Screenshot {
        window: fixture.red,
        geometry: geom,
        width: u32::from(geom.width),
        height: u32::from(geom.height),
        captured: Instant::now(),
    };
    let pt = s.point(60.0, 60.0).unwrap();
    let t_before_scroll = Instant::now();
    for _ in 0..20 {
        fixture.desktop.button(s, pt, 5, &control).unwrap();
    }
    let before_scroll_ms = t_before_scroll.elapsed().as_secs_f64() * 1000.0;

    // AFTER scroll: single grab_server + batched 20 ticks
    let t_after_scroll = Instant::now();
    fixture
        .desktop
        .scroll_batched(s, pt, 0, 20, &control)
        .unwrap();
    let after_scroll_ms = t_after_scroll.elapsed().as_secs_f64() * 1000.0;

    // AFTER post-action unchanged screenshot (vs BEFORE 300ms worker sleep + full capture)
    let _fresh = fixture
        .request(json!({"action": "screenshot_window", "windowId": fixture.red}))
        .unwrap();
    let t_after_unchanged = Instant::now();
    let unchanged = fixture
        .request(json!({"action": "screenshot", "afterAction": true}))
        .unwrap();
    let after_unchanged_ms = t_after_unchanged.elapsed().as_secs_f64() * 1000.0;
    drop(fixture);
    assert_eq!(unchanged["unchanged"], json!(true));
    assert!(shot["png"].is_string());

    println!(
        "LINUX_BENCH_IMAGE_2560x1440: before={before_img_ms:.1}ms ({}KB) -> after={after_img_ms:.1}ms ({}KB) speedup={:.2}x",
        old_png.into_inner().len() / 1024,
        new_png.len() / 1024,
        before_img_ms / after_img_ms.max(0.01)
    );
    println!(
        "LINUX_BENCH_TYPE_95CHARS: before={before_type_ms:.1}ms -> after={after_type_ms:.1}ms speedup={:.2}x",
        before_type_ms / after_type_ms.max(0.01)
    );
    println!(
        "LINUX_BENCH_SCROLL_20TICKS: before={before_scroll_ms:.1}ms -> after={after_scroll_ms:.1}ms speedup={:.2}x",
        before_scroll_ms / after_scroll_ms.max(0.01)
    );
    println!(
        "LINUX_BENCH_POST_ACTION_UNCHANGED: before>=300.0ms+PNG -> after={after_unchanged_ms:.1}ms (0 bytes PNG) speedup={:.1}x",
        300.0 / after_unchanged_ms.max(0.01)
    );
}
