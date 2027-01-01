// src/server/key.rs
// Turns the client's key events into key presses on the X server.
//
// The client names the character a key produced on *its* layout, not the key, so no layout has to
// be loaded here: a character the X server's keymap has under the modifiers now held is typed with
// that key, and any other gets an unused keycode of its own.
use std::collections::HashMap;
use std::sync::Arc;

use log::{debug, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AutoRepeatMode, ChangeKeyboardControlAux, ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::{ConnectionError, ReplyError, RustConnection};

// The modifiers a client reports, and the keys that hold them. The names are the X11 ones for the
// default keymap, which is the only one we start the X server with.
const MODIFIERS: [(&str, &[&str]); 4] = [
    ("shift", &["Shift_L", "Shift_R"]),
    ("control", &["Control_L", "Control_R"]),
    ("mod1", &["Alt_L", "Alt_R", "Meta_L", "Meta_R"]),
    ("mod4", &["Super_L", "Super_R"]),
];
const SHIFT: usize = 0;

// Keys that are not a character, which are the ones the client sends no keysym value for.
// Values from X11/keysymdef.h.
const NAMED: [(&str, u32); 43] = [
    ("space", 0x20), ("BackSpace", 0xff08), ("Tab", 0xff09), ("Return", 0xff0d), ("Pause", 0xff13),
    ("Scroll_Lock", 0xff14), ("Escape", 0xff1b), ("Home", 0xff50), ("Left", 0xff51), ("Up", 0xff52),
    ("Right", 0xff53), ("Down", 0xff54), ("Prior", 0xff55), ("Next", 0xff56), ("End", 0xff57),
    ("Print", 0xff61), ("Insert", 0xff63), ("Menu", 0xff67), ("Num_Lock", 0xff7f), ("Delete", 0xffff),
    ("F1", 0xffbe), ("F2", 0xffbf), ("F3", 0xffc0), ("F4", 0xffc1), ("F5", 0xffc2), ("F6", 0xffc3),
    ("F7", 0xffc4), ("F8", 0xffc5), ("F9", 0xffc6), ("F10", 0xffc7), ("F11", 0xffc8), ("F12", 0xffc9),
    ("Shift_L", 0xffe1), ("Control_L", 0xffe3), ("Alt_L", 0xffe9), ("Super_L", 0xffeb),
    ("dead_grave", 0xfe50), ("dead_acute", 0xfe51), ("dead_circumflex", 0xfe52), ("dead_tilde", 0xfe53),
    ("dead_diaeresis", 0xfe57), ("dead_abovering", 0xfe58), ("dead_cedilla", 0xfe5b),
];

fn keysym(name: &str, value: u32) -> Option<u32> {
    if value != 0 {
        return Some(value);
    }
    NAMED.iter().find(|(known, _)| *known == name).map(|(_, sym)| *sym)
}

// What identifies a key between its press and its release: the character may differ, when a
// modifier is let go first.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Modifier(usize),
    Code(u32),
    Name(String),
}

fn identify(name: &str, code: u32) -> Key {
    match MODIFIERS.iter().position(|(_, keys)| keys.contains(&name)) {
        Some(modifier) => Key::Modifier(modifier),
        None if code != 0 => Key::Code(code),
        None => Key::Name(name.to_string()),
    }
}

// The X server's keymap: for each keycode its keysym without and with Shift.
struct Keymap {
    first: u8,
    syms: Vec<[u32; 2]>,
}

impl Keymap {
    fn load(x: &RustConnection) -> Result<Keymap, ReplyError> {
        let (first, last) = (x.setup().min_keycode, x.setup().max_keycode);
        let reply = x.get_keyboard_mapping(first, last - first + 1)?.reply()?;
        let syms = reply.keysyms.chunks(reply.keysyms_per_keycode as usize)
            .map(|syms| [syms[0], syms.get(1).copied().unwrap_or(0)])
            .collect();
        Ok(Keymap { first, syms })
    }

    fn find(&self, sym: u32, shift: bool) -> Option<u8> {
        // Shift does not turn an arrow or Return into another key, as it does with a character
        let function = (0xff00..=0xffff).contains(&sym);
        let found = self.syms.iter().position(|[plain, shifted]| {
            let typed = if shift && *shifted != 0 { *shifted } else { *plain };
            typed == sym || function && *plain == sym
        })?;
        Some(self.first + found as u8)
    }

    // The keycodes that type nothing, and those of `ours` that still type what we gave them.
    fn spare(&self, ours: &[u8]) -> Vec<u8> {
        (self.first..=u8::MAX).zip(&self.syms)
            .filter(|(code, [plain, shifted])| plain == shifted && (*plain == 0 || ours.contains(code)))
            .map(|(code, _)| code)
            .collect()
    }
}

pub struct Keyboard {
    x: Arc<RustConnection>,
    keymap: Keymap,
    // the keycodes the keymap leaves free, and which one to use next
    spare: Vec<u8>,
    next: usize,
    down: HashMap<Key, u8>,
}

impl Keyboard {
    pub fn new(x: Arc<RustConnection>) -> crate::server::Result<Keyboard> {
        // the client repeats its keys itself, and stops doing so when the network does
        x.change_keyboard_control(&ChangeKeyboardControlAux::new().auto_repeat_mode(AutoRepeatMode::OFF))?;
        let keymap = Keymap::load(&x)?;
        let spare = keymap.spare(&[]);
        debug!("{} spare keycodes", spare.len());
        Ok(Keyboard { x, keymap, spare, next: 0, down: HashMap::new() })
    }

    // An application changed the keymap, or we did.
    pub fn reload(&mut self) -> Result<(), ReplyError> {
        self.keymap = Keymap::load(&self.x)?;
        self.spare = self.keymap.spare(&self.spare);
        Ok(())
    }

    pub fn event(&mut self, name: &str, value: u32, code: u32, pressed: bool, modifiers: &[String]) -> Result<(), ConnectionError> {
        let key = identify(name, code);
        if let Key::Modifier(_) = key {
            if !pressed {
                return self.release(&key);
            }
            if self.down.contains_key(&key) {
                return Ok(());
            }
        } else {
            self.sync_modifiers(modifiers)?;
            // a repeat arrives as another press
            self.release(&key)?;
            if !pressed {
                return Ok(());
            }
        }
        let Some(sym) = keysym(name, value) else {
            debug!("ignoring the key {name:?}");
            return Ok(());
        };
        let shift = self.down.contains_key(&Key::Modifier(SHIFT));
        let code = match self.keymap.find(sym, shift) {
            Some(code) => code,
            None => match self.assign(sym)? {
                Some(code) => code,
                None => {
                    warn!("no keycode left for {name:?}");
                    return Ok(());
                }
            },
        };
        self.fake(KEY_PRESS_EVENT, code)?;
        self.down.insert(key, code);
        Ok(())
    }

    // Leaving the window or the session: nothing may stay pressed, its release would never come.
    pub fn release_all(&mut self) -> Result<(), ConnectionError> {
        let codes: Vec<u8> = self.down.drain().map(|(_, code)| code).collect();
        codes.into_iter().try_for_each(|code| self.fake(KEY_RELEASE_EVENT, code))
    }

    // The modifiers' own events get lost when the client's window did not have the focus, so
    // every other key says which ones are held.
    fn sync_modifiers(&mut self, held: &[String]) -> Result<(), ConnectionError> {
        for (i, (name, keys)) in MODIFIERS.iter().enumerate() {
            let key = Key::Modifier(i);
            let wanted = held.iter().any(|modifier| modifier == name);
            if wanted == self.down.contains_key(&key) {
                continue;
            }
            if !wanted {
                self.release(&key)?;
            } else if let Some(code) = keysym(keys[0], 0).and_then(|sym| self.keymap.find(sym, false)) {
                self.fake(KEY_PRESS_EVENT, code)?;
                self.down.insert(key, code);
            }
        }
        Ok(())
    }

    fn assign(&mut self, sym: u32) -> Result<Option<u8>, ConnectionError> {
        for _ in 0..self.spare.len() {
            let code = self.spare[self.next % self.spare.len()];
            self.next += 1;
            if !self.down.values().any(|down| *down == code) {
                // the same with and without Shift
                self.x.change_keyboard_mapping(1, code, 2, &[sym, sym])?;
                self.keymap.syms[(code - self.keymap.first) as usize] = [sym, sym];
                return Ok(Some(code));
            }
        }
        Ok(None)
    }

    fn release(&mut self, key: &Key) -> Result<(), ConnectionError> {
        match self.down.remove(key) {
            Some(code) => self.fake(KEY_RELEASE_EVENT, code),
            None => Ok(()),
        }
    }

    fn fake(&self, event: u8, code: u8) -> Result<(), ConnectionError> {
        self.x.xtest_fake_input(event, code, 0, x11rb::NONE, 0, 0, 0)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // keycodes 8.. : a, 2, Left, Tab, nothing, an assigned ñ
    fn keymap() -> Keymap {
        Keymap { first: 8, syms: vec![
            [0x61, 0x41], [0x32, 0x40], [0xff51, 0], [0xff09, 0xfe20], [0, 0], [0xf1, 0xf1],
        ] }
    }

    #[test]
    fn a_character_needs_the_shift_state_that_types_it() {
        assert_eq!(keymap().find(0x61, false), Some(8));
        assert_eq!(keymap().find(0x41, true), Some(8));
        // Caps Lock on the client: a capital without Shift
        assert_eq!(keymap().find(0x41, false), None);
        // another layout: @ without Shift, or 2 with it
        assert_eq!(keymap().find(0x40, true), Some(9));
        assert_eq!(keymap().find(0x40, false), None);
        assert_eq!(keymap().find(0x32, true), None);
        // one we assigned types the same either way
        assert_eq!(keymap().find(0xf1, false), Some(13));
        assert_eq!(keymap().find(0xf1, true), Some(13));
    }

    #[test]
    fn a_function_key_is_the_same_key_with_shift() {
        assert_eq!(keymap().find(0xff51, true), Some(10));
        assert_eq!(keymap().find(0xff09, true), Some(11));
    }

    #[test]
    fn only_empty_keycodes_and_our_own_are_spare() {
        assert_eq!(keymap().spare(&[]), [12]);
        assert_eq!(keymap().spare(&[12, 13]), [12, 13]);
        // one of ours that a new keymap has put a key on
        assert_eq!(keymap().spare(&[8, 12]), [12]);
    }

    #[test]
    fn a_key_is_identified_by_its_position_when_the_client_knows_it() {
        // Shift+1 pressed as "!", released as "1" once Shift is up
        assert_eq!(identify("exclam", 2), identify("1", 2));
        assert_ne!(identify("exclam", 0), identify("1", 0));
        // either Shift, whatever its position
        assert_eq!(identify("Shift_L", 42), identify("Shift_R", 54));
    }

    #[test]
    fn characters_come_as_values_and_the_rest_as_names() {
        assert_eq!(keysym("at", 0x40), Some(0x40));
        assert_eq!(keysym("Return", 0), Some(0xff0d));
        assert_eq!(keysym("ISO_Level3_Shift", 0), None);
    }
}
