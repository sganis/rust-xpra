// src/server/wm.rs
// What the application expects of a window manager, which is the client's to do: what we say that we
// can have done, and what is asked of us.
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::server::Result;
use crate::server::server::{Atoms, Server};
use crate::server::window::XResult;

// what an application that minimizes its window asks for, from ICCCM 4.1.4
const ICONIC: u32 = 3;
// in Motif's hints, that they say something about the frame
const DECORATIONS: u32 = 2;

// Applications that draw their own title bar only leave the moving to a window manager that says it
// can do it, and otherwise do it by themselves, a step behind the pointer.
pub fn declare(x: &RustConnection, root: u32, atoms: &Atoms) -> Result<()> {
    let id = x.generate_id()?;
    x.create_window(0, id, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new())?;
    for window in [root, id] {
        x.change_property32(PropMode::REPLACE, window, atoms._NET_SUPPORTING_WM_CHECK, AtomEnum::WINDOW, &[id])?;
    }
    x.change_property8(PropMode::REPLACE, id, atoms._NET_WM_NAME, atoms.UTF8_STRING, b"Xpra")?;
    x.change_property32(PropMode::REPLACE, root, atoms._NET_SUPPORTED, AtomEnum::ATOM, &[
        atoms._NET_SUPPORTING_WM_CHECK, atoms._NET_FRAME_EXTENTS, atoms._NET_REQUEST_FRAME_EXTENTS,
        atoms._NET_WM_NAME, atoms._NET_WM_MOVERESIZE, atoms._NET_WM_STATE, atoms._NET_WM_STATE_MODAL,
        atoms._NET_WM_STATE_MAXIMIZED_HORZ, atoms._NET_WM_STATE_MAXIMIZED_VERT,
        atoms._NET_WM_STATE_FULLSCREEN, atoms._NET_ACTIVE_WINDOW,
    ])?.check()?;
    Ok(())
}

// The states a window is in.
pub fn states(x: &RustConnection, id: u32, atoms: &Atoms) -> XResult<Vec<Atom>> {
    let states = x.get_property(false, id, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 64)?.reply()?;
    Ok(states.value32().map_or_else(Vec::new, Iterator::collect))
}

// The states that the client can put a window in, with its name for them.
pub fn sizes(atoms: &Atoms) -> [(&'static str, Vec<Atom>); 2] {
    [
        ("maximized", vec![atoms._NET_WM_STATE_MAXIMIZED_HORZ, atoms._NET_WM_STATE_MAXIMIZED_VERT]),
        ("fullscreen", vec![atoms._NET_WM_STATE_FULLSCREEN]),
    ]
}

pub fn has(states: &[Atom], all: &[Atom]) -> bool {
    all.iter().all(|state| states.contains(state))
}

// What kind of frame a window wants, 0 being none, if it says so.
pub fn decorations(x: &RustConnection, id: u32, atoms: &Atoms) -> XResult<Option<u32>> {
    let hints = x.get_property(false, id, atoms._MOTIF_WM_HINTS, AtomEnum::ANY, 0, 5)?.reply()?;
    Ok(wanted(&hints.value32().map_or_else(Vec::new, Iterator::collect)))
}

fn wanted(hints: &[u32]) -> Option<u32> {
    match hints {
        [flags, _, decorations, ..] if flags & DECORATIONS != 0 => Some(*decorations),
        _ => None,
    }
}

// The state that is asked for: 0 is off, 1 is on, and 2 is the other one.
fn asked(action: u32, now: bool) -> bool {
    match action {
        0 => false,
        1 => true,
        _ => !now,
    }
}

impl Server {
    pub fn message(&self, e: &ClientMessageEvent) -> Result<()> {
        let (wid, atoms, data) = (e.window, &self.atoms, e.data.as_data32());
        if e.type_ == atoms._NET_REQUEST_FRAME_EXTENTS {
            // before the window is mapped, to work out its size
            self.set_frame(wid)?;
        } else if !self.windows.contains_key(&wid) {
            return Ok(());
        } else if e.type_ == atoms._NET_WM_MOVERESIZE {
            let [x, y, direction, button, source] = data;
            self.send(json!(["window-initiate-moveresize", wid, x, y, direction, button, source]));
        } else if e.type_ == atoms.WM_CHANGE_STATE && data[0] == ICONIC {
            self.send(json!(["window-metadata", wid, { "iconic": true }]));
        } else if e.type_ == atoms._NET_ACTIVE_WINDOW {
            // the client then tells us that it has the focus
            self.send(json!(["window-raise", wid]));
        } else if e.type_ == atoms._NET_WM_STATE {
            for (name, state) in sizes(atoms) {
                if has(&data[1..3], &state) {
                    let on = asked(data[0], has(&states(&self.x, wid, atoms)?, &state));
                    self.set_state(wid, &state, on)?;
                    self.send(json!(["window-metadata", wid, { name: on }]));
                }
            }
        }
        Ok(())
    }

    // The frame around a window is the client's, and takes no room here.
    pub fn set_frame(&self, id: u32) -> Result<()> {
        self.x.change_property32(PropMode::REPLACE, id, self.atoms._NET_FRAME_EXTENTS, AtomEnum::CARDINAL, &[0; 4])?;
        Ok(())
    }

    // Have the application know whether its window is in that state.
    pub fn set_state(&self, wid: u32, state: &[Atom], on: bool) -> Result<()> {
        let mut states = states(&self.x, wid, &self.atoms)?;
        if has(&states, state) != on {
            states.retain(|other| !state.contains(other));
            if on {
                states.extend(state);
            }
            self.x.change_property32(PropMode::REPLACE, wid, self.atoms._NET_WM_STATE, AtomEnum::ATOM, &states)?;
        }
        Ok(())
    }

    pub fn set_active(&self, wid: u32) -> Result<()> {
        self.x.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, &[wid])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_only_refused_by_hints_that_speak_of_it() {
        // gedit, konsole, hints about something else, and none
        assert_eq!(wanted(&[2, 0, 0, 0, 0]), Some(0));
        assert_eq!(wanted(&[3, 62, 126, 0, 0]), Some(126));
        assert_eq!(wanted(&[1, 62, 0, 0, 0]), None);
        assert_eq!(wanted(&[]), None);
    }

    #[test]
    fn a_state_is_set_cleared_or_toggled() {
        assert_eq!([asked(0, true), asked(0, false)], [false, false]);
        assert_eq!([asked(1, true), asked(1, false)], [true, true]);
        assert_eq!([asked(2, true), asked(2, false)], [false, true]);
    }
}
