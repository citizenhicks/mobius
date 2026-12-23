//! Linux AT-SPI2 accessibility backend built on the zero-dependency D-Bus wire client.
#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "Linux AT-SPI2 entrypoints are invoked by linux.rs on Linux targets"
    )
)]

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::dbus::{DbusConnection, DbusReader, DbusWriter};
use super::desktop_semantics::{
    Bounds, TwinResolution, UiNode, diff_outline, format_outline, rank_nodes, select_field,
    settle_twin,
};
use crate::computer_runtime::config;
use crate::{Error, Result};

const REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";

// AT-SPI2 state bit indices (from atspi-constants.h, verified against live at-spi2-registryd).
const STATE_CHECKED: u32 = 4;
const STATE_ENABLED: u32 = 8;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;

const A11Y_IO_TIMEOUT: Duration = Duration::from_millis(200);

/// Retained accessibility state for the private Linux desktop.
pub(crate) struct LinuxA11y {
    connection: Option<DbusConnection>,
    bus_address: Option<String>,
    snapshot_count: u64,
    outlines: HashMap<u32, Vec<String>>,
    nodes: HashMap<String, UiNode>,
}

/// Query parameters for locating a semantic Linux AT-SPI2 target.
pub(crate) struct TargetQuery<'a> {
    pub(crate) pid: Option<u32>,
    pub(crate) title: &'a str,
    pub(crate) query: &'a str,
    pub(crate) role: Option<&'a str>,
    pub(crate) near: Option<&'a str>,
    pub(crate) toggle_only: bool,
}

/// Outcome of resolving a semantic target on Linux AT-SPI2.
pub(crate) struct ResolvedTarget {
    pub(crate) id: String,
    pub(crate) role: String,
    pub(crate) label: String,
    pub(crate) bounds: Option<Bounds>,
    pub(crate) toggle: Option<bool>,
    pub(crate) bus_name: String,
    pub(crate) object_path: String,
    pub(crate) has_actions: bool,
}

impl LinuxA11y {
    pub(crate) fn new() -> Self {
        Self {
            connection: None,
            bus_address: None,
            snapshot_count: 0,
            outlines: HashMap::new(),
            nodes: HashMap::new(),
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.nodes.clear();
        self.outlines.clear();
    }

    pub(crate) fn clear_elements(&mut self) {
        self.nodes.clear();
    }

    /// Walks the accessibility tree for a window identified by `window_id`, `pid`, and `title`.
    pub(crate) fn inspect(
        &mut self,
        bus_address: Option<&str>,
        window_id: u32,
        pid: Option<u32>,
        title: &str,
        query: Option<&str>,
        changes: bool,
    ) -> Result<Value> {
        let walked = self.walk_window(bus_address, pid, title)?;
        self.snapshot_count += 1;
        let snapshot = format!("l{}", self.snapshot_count);
        let mut nodes = Vec::with_capacity(walked.len());
        self.nodes.clear();
        for (index, mut node) in walked.into_iter().enumerate() {
            node.id = format!("{snapshot}:{}", index + 1);
            let outline = node.outline_text();
            nodes.push((outline, node));
        }
        let rows = nodes
            .iter()
            .map(|(row, _)| row.as_str().to_owned())
            .collect::<Vec<_>>();
        let ui_nodes = nodes.into_iter().map(|(_, node)| node).collect::<Vec<_>>();
        let previous = self.outlines.insert(window_id, rows);
        let body = if changes && let Some(previous) = previous {
            ("changes", diff_outline(&previous, &ui_nodes))
        } else {
            ("tree", format_outline(&ui_nodes, query))
        };
        for node in ui_nodes {
            let key = node.id.as_str().to_owned();
            self.nodes.insert(key, node);
        }
        Ok(json!({
            "windowId": window_id,
            "snapshot": snapshot,
            body.0: body.1,
        }))
    }

    /// Invokes AT-SPI2 `DoAction(0)` on an observed element, returning its bounds if fallback needed.
    pub(crate) fn press(
        &mut self,
        bus_address: Option<&str>,
        element_id: &str,
    ) -> Result<Option<Bounds>> {
        let (bus, path, bounds, has_actions) = {
            let node = self.nodes.get(element_id).ok_or_else(|| {
                Error::Internal("stale Linux elementId; inspect the window again".into())
            })?;
            (
                node.bus_name.as_str().to_owned(),
                node.object_path.as_str().to_owned(),
                node.bounds,
                !node.actions.is_empty(),
            )
        };
        self.nodes.clear();
        if has_actions && self.do_action(bus_address, &bus, &path, 0)? {
            return Ok(None);
        }
        Ok(bounds)
    }

    /// Sets text on an observed AT-SPI2 editable element, returning bounds if keystroke fallback needed.
    pub(crate) fn set_value(
        &mut self,
        bus_address: Option<&str>,
        element_id: &str,
        text: &str,
    ) -> Result<Option<Bounds>> {
        let (bus, path, bounds) = {
            let node = self.nodes.get(element_id).ok_or_else(|| {
                Error::Internal("stale Linux elementId; inspect the window again".into())
            })?;
            (
                node.bus_name.as_str().to_owned(),
                node.object_path.as_str().to_owned(),
                node.bounds,
            )
        };
        self.nodes.clear();
        if self.set_text_contents(bus_address, &bus, &path, text)? {
            return Ok(None);
        }
        Ok(bounds)
    }

    /// Resolves a semantic control (`click_element`, `set_toggle`, `locate`) in a window.
    pub(crate) fn resolve_target(
        &mut self,
        bus_address: Option<&str>,
        target: &TargetQuery<'_>,
    ) -> Result<ResolvedTarget> {
        let nodes = self.walk_window(bus_address, target.pid, target.title)?;
        let ranked = rank_nodes(&nodes, target.query, target.role);
        let picked = ranked
            .iter()
            .map(|&(index, _)| index)
            .find(|&index| !target.toggle_only || nodes.get(index).is_some_and(UiNode::is_toggle))
            .ok_or_else(|| {
                Error::Internal(format!("no Linux UI element matched \"{}\"", target.query))
            })?;
        let index = match settle_twin(&nodes, picked, target.near) {
            TwinResolution::Unique(index) => index,
            TwinResolution::Ambiguous(count) => {
                return Err(Error::Internal(format!(
                    "{count} Linux controls match \"{}\"; pass `near` to disambiguate",
                    target.query
                )));
            }
        };
        let node = nodes
            .into_iter()
            .nth(index)
            .ok_or_else(|| Error::Internal("resolved element missing".into()))?;
        Ok(ResolvedTarget {
            id: node.id,
            role: node.role,
            label: node.label,
            bounds: node.bounds,
            toggle: node.toggle,
            bus_name: node.bus_name,
            object_path: node.object_path,
            has_actions: !node.actions.is_empty(),
        })
    }

    /// Resolves a text field matching `field` in a window.
    pub(crate) fn resolve_field(
        &mut self,
        bus_address: Option<&str>,
        pid: Option<u32>,
        title: &str,
        field: &str,
    ) -> Result<ResolvedTarget> {
        let nodes = self.walk_window(bus_address, pid, title)?;
        let index = select_field(&nodes, field)
            .ok_or_else(|| Error::Internal(format!("no Linux text field matched \"{field}\"")))?;
        let node = nodes
            .into_iter()
            .nth(index)
            .ok_or_else(|| Error::Internal("resolved field missing".into()))?;
        Ok(ResolvedTarget {
            id: node.id,
            role: node.role,
            label: node.label,
            bounds: node.bounds,
            toggle: node.toggle,
            bus_name: node.bus_name,
            object_path: node.object_path,
            has_actions: !node.actions.is_empty(),
        })
    }

    /// Checks whether a condition (`text` present or `gone` absent) is satisfied on the window.
    pub(crate) fn matches_condition(
        &mut self,
        bus_address: Option<&str>,
        pid: Option<u32>,
        title: &str,
        text: Option<&str>,
        gone: Option<&str>,
        role: Option<&str>,
    ) -> Result<bool> {
        let nodes = self.walk_window(bus_address, pid, title)?;
        if let Some(expected) = text
            && rank_nodes(&nodes, expected, role).is_empty()
        {
            return Ok(false);
        }
        if let Some(absent) = gone
            && !rank_nodes(&nodes, absent, role).is_empty()
        {
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn do_action(
        &mut self,
        bus_address: Option<&str>,
        bus: &str,
        path: &str,
        index: i32,
    ) -> Result<bool> {
        let conn = self.ensure_connected(bus_address)?;
        let mut body = DbusWriter::new();
        body.write_i32(index);
        let reply = conn.call(bus, path, IFACE_ACTION, "DoAction", "i", &body.into_bytes())?;
        DbusReader::new(&reply).read_bool()
    }

    pub(crate) fn set_text_contents(
        &mut self,
        bus_address: Option<&str>,
        bus: &str,
        path: &str,
        text: &str,
    ) -> Result<bool> {
        let conn = self.ensure_connected(bus_address)?;
        let mut body = DbusWriter::new();
        body.write_string(text)?;
        match conn.call(
            bus,
            path,
            IFACE_EDITABLE_TEXT,
            "SetTextContents",
            "s",
            &body.into_bytes(),
        ) {
            Ok(reply) => DbusReader::new(&reply).read_bool(),
            Err(_) => Ok(false),
        }
    }

    pub(crate) fn grab_focus(
        &mut self,
        bus_address: Option<&str>,
        bus: &str,
        path: &str,
    ) -> Result<bool> {
        let conn = self.ensure_connected(bus_address)?;
        match conn.call(bus, path, IFACE_COMPONENT, "GrabFocus", "", &[]) {
            Ok(reply) => DbusReader::new(&reply).read_bool(),
            Err(_) => Ok(false),
        }
    }

    fn ensure_connected(&mut self, bus_address: Option<&str>) -> Result<&mut DbusConnection> {
        let address = bus_address
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::Internal(
                    "Linux AT-SPI2 accessibility bus is unavailable on this display; use screenshotWindow and coordinates"
                        .into(),
                )
            })?;
        if self.bus_address.as_deref() != Some(address) {
            self.connection = None;
            self.bus_address = Some(address.to_owned());
        }
        if self.connection.is_none() {
            self.connection = Some(DbusConnection::connect(address, A11Y_IO_TIMEOUT)?);
        }
        self.connection
            .as_mut()
            .ok_or_else(|| Error::Internal("AT-SPI2 connection unavailable".into()))
    }

    fn walk_window(
        &mut self,
        bus_address: Option<&str>,
        pid: Option<u32>,
        title: &str,
    ) -> Result<Vec<UiNode>> {
        let conn = self.ensure_connected(bus_address)?;
        let root = find_window_root(conn, pid, title)?;
        let limits = config::desktop_runtime();
        let deadline = Instant::now() + Duration::from_millis(limits.a11y_walk_budget_ms);
        let mut queue = VecDeque::from([(root.0, root.1, 0_usize)]);
        let mut results = Vec::new();
        while let Some((bus, path, depth)) = queue.pop_front() {
            if results.len() >= limits.a11y_max_nodes || Instant::now() >= deadline {
                break;
            }
            if let Some(node) = read_node(conn, &bus, &path, depth) {
                results.push(node);
            }
            if depth >= limits.a11y_max_depth {
                continue;
            }
            if let Ok(children) = get_children(conn, &bus, &path) {
                for (child_bus, child_path) in children {
                    if queue.len() + results.len() >= limits.a11y_max_nodes * 4 {
                        break;
                    }
                    queue.push_back((child_bus, child_path, depth + 1));
                }
            }
        }
        Ok(results)
    }
}

fn find_window_root(
    conn: &mut DbusConnection,
    pid: Option<u32>,
    title: &str,
) -> Result<(String, String)> {
    let apps = get_children(conn, REGISTRY_DEST, ROOT_PATH)?;
    let title_lower = title.trim().to_lowercase();
    let mut fallback = None;
    for (app_bus, app_path) in apps {
        let app_pid = get_bus_pid(conn, &app_bus).ok();
        let pid_matches = pid.is_some() && app_pid == pid;
        let Ok(windows) = get_children(conn, &app_bus, &app_path) else {
            continue;
        };
        for (win_bus, win_path) in windows {
            let name = get_string_prop(conn, &win_bus, &win_path, "Name").unwrap_or_default();
            let title_matches = !title_lower.is_empty() && name.to_lowercase() == title_lower;
            if pid_matches && (title_matches || title_lower.is_empty()) {
                return Ok((win_bus, win_path));
            }
            if (pid_matches || title_matches) && fallback.is_none() {
                fallback = Some((win_bus, win_path));
            }
        }
    }
    fallback.ok_or_else(|| {
        Error::Internal("selected Linux window exposes no AT-SPI2 accessibility tree".into())
    })
}

fn read_node(conn: &mut DbusConnection, bus: &str, path: &str, depth: usize) -> Option<UiNode> {
    let states = get_states(conn, bus, path).ok()?;
    if !has_state(&states, STATE_VISIBLE) || !has_state(&states, STATE_SHOWING) {
        return None;
    }
    let role = get_role_name(conn, bus, path).ok()?;
    let name = get_string_prop(conn, bus, path, "Name").unwrap_or_default();
    let description = get_string_prop(conn, bus, path, "Description").unwrap_or_default();
    let label = if name.trim().is_empty() {
        description.trim().to_owned()
    } else {
        name.trim().to_owned()
    };
    let actions = get_action_names(conn, bus, path);
    let value = if role == "password text" {
        None
    } else {
        get_text_preview(conn, bus, path)
    };
    let toggle = matches!(
        role.as_str(),
        "check box" | "toggle button" | "switch" | "radio button" | "check menu item"
    )
    .then(|| has_state(&states, STATE_CHECKED));
    let keep = !actions.is_empty()
        || toggle.is_some()
        || ((!label.is_empty() || value.is_some())
            && matches!(
                role.as_str(),
                "push button"
                    | "text"
                    | "entry"
                    | "password text"
                    | "label"
                    | "heading"
                    | "link"
                    | "menu item"
                    | "page tab"
                    | "list item"
                    | "table cell"
                    | "combo box"
                    | "spin button"
            ));
    if !keep {
        return None;
    }
    let bounds = get_extents(conn, bus, path);
    let enabled = has_state(&states, STATE_ENABLED) && has_state(&states, STATE_SENSITIVE);
    Some(UiNode {
        id: String::new(),
        role,
        label,
        value,
        enabled,
        toggle,
        depth,
        bounds,
        actions,
        bus_name: bus.to_owned(),
        object_path: path.to_owned(),
    })
}

fn has_state(words: &[u32], bit: u32) -> bool {
    let index = usize::try_from(bit / 32).unwrap_or(usize::MAX);
    let mask = 1_u32.checked_shl(bit % 32).unwrap_or(0);
    words.get(index).is_some_and(|word| word & mask != 0)
}

fn get_children(conn: &mut DbusConnection, bus: &str, path: &str) -> Result<Vec<(String, String)>> {
    let reply = conn.call(bus, path, IFACE_ACCESSIBLE, "GetChildren", "", &[])?;
    DbusReader::new(&reply).read_accessible_refs()
}

fn get_role_name(conn: &mut DbusConnection, bus: &str, path: &str) -> Result<String> {
    let reply = conn.call(bus, path, IFACE_ACCESSIBLE, "GetRoleName", "", &[])?;
    DbusReader::new(&reply).read_string()
}

fn get_states(conn: &mut DbusConnection, bus: &str, path: &str) -> Result<Vec<u32>> {
    let reply = conn.call(bus, path, IFACE_ACCESSIBLE, "GetState", "", &[])?;
    DbusReader::new(&reply).read_u32_array()
}

fn get_string_prop(conn: &mut DbusConnection, bus: &str, path: &str, prop: &str) -> Result<String> {
    let mut body = DbusWriter::new();
    body.write_string(IFACE_ACCESSIBLE)?;
    body.write_string(prop)?;
    let reply = conn.call(bus, path, IFACE_PROPS, "Get", "ss", &body.into_bytes())?;
    DbusReader::new(&reply).read_variant_string()
}

fn get_bus_pid(conn: &mut DbusConnection, bus_name: &str) -> Result<u32> {
    let mut body = DbusWriter::new();
    body.write_string(bus_name)?;
    let reply = conn.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetConnectionUnixProcessID",
        "s",
        &body.into_bytes(),
    )?;
    DbusReader::new(&reply).read_u32()
}

fn get_action_names(conn: &mut DbusConnection, bus: &str, path: &str) -> Vec<String> {
    let mut body = DbusWriter::new();
    if body.write_string(IFACE_ACTION).is_err() || body.write_string("NActions").is_err() {
        return Vec::new();
    }
    let Ok(reply) = conn.call(bus, path, IFACE_PROPS, "Get", "ss", &body.into_bytes()) else {
        return Vec::new();
    };
    let mut reader = DbusReader::new(&reply);
    if reader.read_signature().ok().as_deref() != Some("i") {
        return Vec::new();
    }
    let count = reader.read_i32().unwrap_or(0).clamp(0, 4);
    let mut names = Vec::new();
    for index in 0..count {
        let mut req = DbusWriter::new();
        req.write_i32(index);
        if let Ok(action_reply) =
            conn.call(bus, path, IFACE_ACTION, "GetName", "i", &req.into_bytes())
            && let Ok(name) = DbusReader::new(&action_reply).read_string()
            && !name.is_empty()
        {
            names.push(name.to_ascii_lowercase());
        }
    }
    names
}

fn get_text_preview(conn: &mut DbusConnection, bus: &str, path: &str) -> Option<String> {
    let mut req = DbusWriter::new();
    req.write_i32(0);
    req.write_i32(200);
    let reply = conn
        .call(bus, path, IFACE_TEXT, "GetText", "ii", &req.into_bytes())
        .ok()?;
    let text = DbusReader::new(&reply).read_string().ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn get_extents(conn: &mut DbusConnection, bus: &str, path: &str) -> Option<Bounds> {
    let mut req = DbusWriter::new();
    req.write_u32(0); // ATSPI_COORD_TYPE_SCREEN
    let reply = conn
        .call(
            bus,
            path,
            IFACE_COMPONENT,
            "GetExtents",
            "u",
            &req.into_bytes(),
        )
        .ok()?;
    let mut reader = DbusReader::new(&reply);
    reader.align(8).ok()?;
    let x = reader.read_i32().ok()?;
    let y = reader.read_i32().ok()?;
    let width = reader.read_i32().ok()?;
    let height = reader.read_i32().ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds {
        x: f64::from(x),
        y: f64::from(y),
        width: f64::from(width),
        height: f64::from(height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_bit_helper_checks_atspi_flags_safely() {
        let words = vec![(1_u32 << STATE_CHECKED) | (1_u32 << STATE_VISIBLE), 0];
        assert!(has_state(&words, STATE_CHECKED));
        assert!(has_state(&words, STATE_VISIBLE));
        assert!(!has_state(&words, STATE_ENABLED));
        assert!(!has_state(&words, 99));
    }
}
