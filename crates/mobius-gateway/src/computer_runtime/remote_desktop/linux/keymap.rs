//! Cached X11 keymap with Level-3 (AltGr) and spare-keycode Unicode typing support.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;

use crate::computer_runtime::remote_desktop::desktop_semantics::canonical_key;
use crate::{Error, Result};

pub(super) const SHIFT: u32 = 0xffe1;
const CONTROL: u32 = 0xffe3;
const ALT: u32 = 0xffe9;
const SUPER: u32 = 0xffeb;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const MODE_SWITCH: u32 = 0xff7e;

/// Keycode plus modifier flags needed to produce a keysym on the current X11 map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyStroke {
    pub(super) code: u8,
    pub(super) shift: bool,
    pub(super) level3: bool,
}

/// Cached X11 keyboard map: levels 0..=3, modifier keycodes, and an unused spare keycode.
pub(super) struct Keymap {
    keys: HashMap<u32, KeyStroke>,
    pub(super) shift_code: Option<u8>,
    pub(super) level3_code: Option<u8>,
    pub(super) spare_keycode: Option<u8>,
    pub(super) keysyms_per_keycode: u8,
}

impl Keymap {
    pub(super) fn load(connection: &impl Connection) -> Result<Self> {
        let setup = connection.setup();
        let count = setup.max_keycode.saturating_sub(setup.min_keycode) + 1;
        let mapping = connection
            .get_keyboard_mapping(setup.min_keycode, count)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        if mapping.keysyms_per_keycode == 0 {
            return Err(failure("keyboard mapping unavailable"));
        }
        Ok(Self::from_table(
            setup.min_keycode,
            setup.max_keycode,
            mapping.keysyms_per_keycode,
            &mapping.keysyms,
        ))
    }

    pub(super) fn from_table(
        min_keycode: u8,
        max_keycode: u8,
        keysyms_per_keycode: u8,
        keysyms: &[u32],
    ) -> Self {
        let width = usize::from(keysyms_per_keycode);
        let mut keys = HashMap::with_capacity(keysyms.len());
        let mut spare_keycode = None;
        for (code, symbols) in (min_keycode..=max_keycode).zip(keysyms.chunks(width)) {
            if spare_keycode.is_none() && symbols.iter().all(|&sym| sym == 0) {
                spare_keycode = Some(code);
            }
            // Levels 0..=3 cover plain, Shift, Level-3 (AltGr), and Shift+Level-3.
            for (level, &symbol) in symbols.iter().take(4).enumerate() {
                if symbol == 0 {
                    continue;
                }
                if let Entry::Vacant(slot) = keys.entry(symbol) {
                    slot.insert(KeyStroke {
                        code,
                        shift: level == 1 || level == 3,
                        level3: level == 2 || level == 3,
                    });
                }
            }
        }
        let shift_code = keys.get(&SHIFT).map(|stroke| stroke.code);
        let level3_code = keys
            .get(&ISO_LEVEL3_SHIFT)
            .or_else(|| keys.get(&MODE_SWITCH))
            .map(|stroke| stroke.code);
        Self {
            keys,
            shift_code,
            level3_code,
            spare_keycode,
            keysyms_per_keycode,
        }
    }

    pub(super) fn lookup(&self, symbol: u32) -> Option<KeyStroke> {
        let stroke = self.keys.get(&symbol).copied()?;
        if stroke.level3 && self.level3_code.is_none() {
            return None;
        }
        Some(stroke)
    }

    pub(super) fn key(&self, symbol: u32) -> Result<KeyStroke> {
        self.lookup(symbol)
            .ok_or_else(|| failure("character is unavailable in this desktop's keyboard layout"))
    }

    pub(super) fn modifier_code(&self, modifier: &str) -> Result<u8> {
        let symbol = match modifier {
            "shift" => SHIFT,
            "control" => CONTROL,
            "alt" => ALT,
            "super" => SUPER,
            _ => return Err(failure("modifiers are shift, control, alt or super")),
        };
        Ok(self.key(symbol)?.code)
    }
}

/// Temporarily binds an unmapped Unicode keysym to a spare X11 keycode and restores it on drop.
pub(super) struct SpareKeyBinding<'a, C: Connection> {
    connection: &'a C,
    keycode: u8,
    width: u8,
}

impl<'a, C: Connection> SpareKeyBinding<'a, C> {
    pub(super) fn bind(connection: &'a C, keycode: u8, width: u8, symbol: u32) -> Result<Self> {
        let mut syms = vec![0_u32; usize::from(width)];
        if let Some(slot) = syms.first_mut() {
            *slot = symbol;
        }
        connection
            .change_keyboard_mapping(1, keycode, width, &syms)
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        Ok(Self {
            connection,
            keycode,
            width,
        })
    }

    pub(super) const fn code(&self) -> u8 {
        self.keycode
    }
}

impl<C: Connection> Drop for SpareKeyBinding<'_, C> {
    fn drop(&mut self) {
        let empty = vec![0_u32; usize::from(self.width)];
        if let Err(error) =
            self.connection
                .change_keyboard_mapping(1, self.keycode, self.width, &empty)
        {
            tracing::debug!(%error, "failed to restore temporary X11 keycode");
        }
        if let Err(error) = self.connection.flush() {
            tracing::debug!(%error, "failed to flush temporary X11 keycode restore");
        }
    }
}

pub(super) fn unicode_keysym(character: char) -> u32 {
    let symbol = u32::from(character);
    if symbol <= 0xff {
        symbol
    } else {
        0x0100_0000 | symbol
    }
}

pub(super) fn keysym(key: &str) -> Result<u32> {
    let canonical = canonical_key(key);
    if let [byte] = canonical.as_bytes()
        && byte.is_ascii_graphic()
    {
        return Ok(u32::from(*byte));
    }
    if let Some(number) = canonical
        .strip_prefix('f')
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|number| (1..=12).contains(number))
    {
        return Ok(0xffbd + number);
    }
    match canonical.as_str() {
        "return" => Ok(0xff0d),
        "tab" => Ok(0xff09),
        "space" => Ok(0x20),
        "escape" => Ok(0xff1b),
        "delete" => Ok(0xff08),
        "forwarddelete" => Ok(0xffff),
        "left" => Ok(0xff51),
        "up" => Ok(0xff52),
        "right" => Ok(0xff53),
        "down" => Ok(0xff54),
        "home" => Ok(0xff50),
        "end" => Ok(0xff57),
        "pageup" => Ok(0xff55),
        "pagedown" => Ok(0xff56),
        _ => Err(failure("unsupported desktop key")),
    }
}

fn failure(message: &str) -> Error {
    Error::Internal(message.to_owned())
}

fn xerror(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("private X11 desktop: {error}"))
}
