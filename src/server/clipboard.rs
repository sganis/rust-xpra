// src/server/clipboard.rs
// The clipboard, for plain text. An application that copies has the client ask for it, and what was
// copied on the client is ours to hand out.
use log::debug;
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xpra::net::packet::{yaml_hash, yaml_str};
use yaml_rust2::Yaml;

use crate::server::Result;
use crate::server::peer::encode;
use crate::server::server::{Atoms, Server};

pub struct Clipboard {
    // owns the clipboard for the client, and receives what applications copy
    window: u32,
    // what was last copied on the client
    text: String,
    // the client's request that an application has yet to answer
    asked: Option<u64>,
    // an answer that comes in pieces, so far
    pieces: Option<Vec<u8>>,
}

impl Clipboard {
    pub fn new(x: &RustConnection, root: u32, atoms: &Atoms) -> Result<Clipboard> {
        let window = x.generate_id()?;
        x.create_window(0, window, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
        x.xfixes_select_selection_input(window, atoms.CLIPBOARD, SelectionEventMask::SET_SELECTION_OWNER)?.check()?;
        Ok(Clipboard { window, text: String::new(), asked: None, pieces: None })
    }
}

// The text of a `clipboard-data` packet, which has one entry for each format.
pub fn copied(options: &Yaml) -> Option<String> {
    match yaml_hash(yaml_hash(options, "data")?, "UTF8_STRING")? {
        Yaml::Array(entry) => entry.get(3).map(yaml_str),
        _ => None,
    }
}

// STRING is latin-1, whose bytes are the first unicode characters.
fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| u8::try_from(c).unwrap_or(b'?')).collect()
}

impl Server {
    // ---- what an application copies ----

    pub fn owner_changed(&self, owner: u32) {
        if owner != self.clipboard.window && owner != x11rb::NONE {
            self.send(json!(["clipboard-data", "CLIPBOARD", { "claim": true, "targets": ["UTF8_STRING"] }]));
        }
    }

    // The client wants to know what it is.
    pub fn ask_owner(&mut self, request: u64) -> Result<()> {
        (self.clipboard.asked, self.clipboard.pieces) = (Some(request), None);
        let (window, atoms) = (self.clipboard.window, &self.atoms);
        self.x.convert_selection(window, atoms.CLIPBOARD, atoms.UTF8_STRING, atoms.CLIPBOARD, x11rb::CURRENT_TIME)?;
        Ok(())
    }

    // The application has answered, with no property if it has no text to give.
    pub fn answered(&mut self, e: &SelectionNotifyEvent) -> Result<()> {
        match e.property {
            x11rb::NONE => self.tell_client(&[]),
            _ => self.receive()?,
        }
        Ok(())
    }

    // The next piece of an answer, if that is what it is.
    pub fn more(&mut self, e: &PropertyNotifyEvent) -> Result<()> {
        if e.window == self.clipboard.window && e.state == Property::NEW_VALUE && self.clipboard.pieces.is_some() {
            self.receive()?;
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<()> {
        let (window, atoms) = (self.clipboard.window, &self.atoms);
        // taking it away is what has the application send the next piece
        let got = self.x.get_property(true, window, atoms.CLIPBOARD, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
        if got.type_ == atoms.INCR {
            self.clipboard.pieces = Some(Vec::new());
            return Ok(());
        }
        match &mut self.clipboard.pieces {
            Some(pieces) if !got.value.is_empty() => pieces.extend(got.value),
            pieces => {
                let text = pieces.take().unwrap_or(got.value);
                self.tell_client(&text);
            }
        }
        Ok(())
    }

    fn tell_client(&mut self, text: &[u8]) {
        let (Some(request), Some(client)) = (self.clipboard.asked.take(), &self.client) else {
            return;
        };
        let packet = match text.is_empty() {
            true => encode(&json!(["clipboard-contents-none", request, "CLIPBOARD"]), None),
            false => encode(&json!(["clipboard-contents", request, "CLIPBOARD", "UTF8_STRING", 8, "bytes", ""]), Some((6, text))),
        };
        let _ = client.out.send(packet);
    }

    // ---- what was copied on the client ----

    pub fn take_clipboard(&mut self, text: String) -> Result<()> {
        self.clipboard.text = text;
        self.x.set_selection_owner(self.clipboard.window, self.atoms.CLIPBOARD, x11rb::CURRENT_TIME)?;
        Ok(())
    }

    // An application is pasting. It first asks for the formats there are, or just for one.
    pub fn hand_out(&self, e: &SelectionRequestEvent) -> Result<()> {
        let (atoms, text) = (&self.atoms, &self.clipboard.text);
        let string = u32::from(AtomEnum::STRING);
        let property = if e.property == x11rb::NONE { e.target } else { e.property };
        let put = |data: &[u8]| self.x.change_property8(PropMode::REPLACE, e.requestor, property, e.target, data);
        let given = if e.target == atoms.TARGETS {
            let formats = [atoms.TARGETS, atoms.UTF8_STRING, atoms.TEXT_UTF8, string];
            self.x.change_property32(PropMode::REPLACE, e.requestor, property, AtomEnum::ATOM, &formats).map(Some)
        } else if e.target == atoms.UTF8_STRING || e.target == atoms.TEXT_UTF8 {
            put(text.as_bytes()).map(Some)
        } else if e.target == string {
            put(&latin1(text)).map(Some)
        } else {
            Ok(None)
        };
        // it waits for an answer in any case
        let property = match given {
            Ok(Some(_)) => property,
            Ok(None) => x11rb::NONE,
            Err(e) => {
                debug!("cannot paste {} bytes: {e}", text.len());
                x11rb::NONE
            }
        };
        self.x.send_event(false, e.requestor, EventMask::NO_EVENT, SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: e.time, requestor: e.requestor,
            selection: e.selection, target: e.target, property,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yaml_rust2::YamlLoader;

    fn options(text: &str) -> Yaml {
        YamlLoader::load_from_str(text).unwrap().remove(0)
    }

    #[test]
    fn the_text_is_found_in_what_the_client_sends() {
        let sent = json!({ "claim": true, "data": { "UTF8_STRING": ["UTF8_STRING", 8, "bytes", "a \"b\"\n\tñ 字 😀 \\"] } });
        assert_eq!(copied(&options(&sent.to_string())).as_deref(), Some("a \"b\"\n\tñ 字 😀 \\"));
        // text, whatever it looks like
        let sent = json!({ "data": { "UTF8_STRING": ["UTF8_STRING", 8, "bytes", "123"] } });
        assert_eq!(copied(&options(&sent.to_string())).as_deref(), Some("123"));
        assert_eq!(copied(&options("{claim: true}")), None);
        assert_eq!(copied(&options("{data: {image/png: [a, 8, bytes, b]}}")), None);
    }

    #[test]
    fn old_applications_get_what_latin1_has() {
        assert_eq!(latin1("añ€字z"), b"a\xf1??z");
    }
}
