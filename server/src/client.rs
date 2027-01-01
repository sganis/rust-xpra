// server/src/client.rs
// What the client asks of the session: its packets, and what each one does to the X server.
use std::os::unix::net::UnixStream;

use log::{debug, info, warn};
use serde_json::json;
use x11rb::properties::WmHints;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use xpra::net::packet::{Packet, yaml_hash, yaml_hash_strings, yaml_i32, yaml_u32, yaml_u64};
use yaml_rust2::Yaml;

use crate::Result;
use crate::clipboard::copied;
use crate::peer::Peer;
use crate::server::{Server, survive};
use crate::window::family;

// how often the client asks whether we are still there, in seconds
const PING: u32 = 5;

// Whether the client sent a geometry before it learned of the application's latest resize, which
// it would undo. Clients that do not count send nothing.
fn is_stale(config: &Yaml, resizes: u64) -> bool {
    let counter = yaml_hash(config, "resize-counter").map_or(0, yaml_u64);
    counter != 0 && counter < resizes
}

fn integers(value: Option<&Yaml>) -> Vec<i32> {
    match value {
        Some(Yaml::Array(items)) => items.iter().map(yaml_i32).collect(),
        _ => Vec::new(),
    }
}

// The top left corner of the client's monitors taken together.
fn desktop_origin(hello: &Yaml) -> (i32, i32) {
    let Some(Yaml::Hash(monitors)) = yaml_hash(hello, "display").and_then(|d| yaml_hash(d, "monitors")) else {
        return (0, 0);
    };
    let corners = monitors.values().filter_map(|monitor| match integers(yaml_hash(monitor, "geometry"))[..] {
        [x, y, _, _] => Some((x, y)),
        _ => None,
    });
    corners.reduce(|a, b| (a.0.min(b.0), a.1.min(b.1))).unwrap_or((0, 0))
}

// The resolution of the client's screen. A client that sends it also takes our answer, which is
// the one the application draws for, and enlarges the windows by what is left only.
fn screen_dpi(hello: &Yaml) -> u32 {
    yaml_hash(hello, "display").and_then(|d| yaml_hash(d, "screen-dpi")).map_or(96, yaml_u32).clamp(96, 384)
}

// The same corner as `desktop_origin`, for a client that enlarges what we send by only `rest`.
fn scaled_origin(hello: &Yaml, rest: f64) -> (i32, i32) {
    match integers(yaml_hash(hello, "display").and_then(|d| yaml_hash(d, "unscaled-origin")))[..] {
        [x, y] => ((x as f64 / rest).round() as i32, (y as f64 / rest).round() as i32),
        _ => desktop_origin(hello),
    }
}

// h264 in the only layout we produce, 4:2:0.
fn decodes_video(hello: &Yaml) -> bool {
    let Some(encoding) = yaml_hash(hello, "encoding") else {
        return false;
    };
    let layouts = yaml_hash(encoding, "full_csc_modes").map(|modes| yaml_hash_strings(modes, "h264"));
    yaml_hash_strings(encoding, "options").iter().any(|name| name == "h264")
        && layouts.is_some_and(|layouts| layouts.iter().any(|layout| layout == "YUV420P"))
}

fn clamp(value: i32) -> i16 {
    value.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

impl Server {
    pub fn connected(&mut self, stream: UnixStream) -> Result<()> {
        self.connections += 1;
        match Peer::new(self.connections, stream, self.inbox.clone()) {
            Ok(peer) => self.waiting.push(peer),
            Err(e) => warn!("cannot serve a connection: {e}"),
        }
        Ok(())
    }

    pub fn gone(&mut self, id: u64) -> Result<()> {
        self.waiting.retain(|peer| peer.id != id);
        if self.client.take_if(|client| client.id == id).is_some() {
            info!("the client has disconnected");
            self.keyboard.release_all()?;
        }
        Ok(())
    }

    pub fn packet(&mut self, id: u64, packet: &Packet) -> Result<()> {
        let fields = &packet.main;
        let kind = packet.get_str(0);
        if let Some(i) = self.waiting.iter().position(|peer| peer.id == id) {
            if kind == "hello" && fields.len() > 1 {
                let peer = self.waiting.swap_remove(i);
                return self.hello(peer, &fields[1]);
            }
            return Ok(());
        }
        if self.client.as_ref().is_none_or(|client| client.id != id) {
            // left over from a client that has been replaced
            return Ok(());
        }
        let wid = |index: usize| fields.get(index).map_or(0, yaml_u32);
        match (kind.as_str(), fields.len()) {
            ("window-ack", 5..) => {
                if let Some(window) = self.windows.get_mut(&wid(1)) {
                    window.acknowledged(packet.get_u64(4));
                }
            }
            ("pointer-motion", 5..) => self.pointer(&fields[4])?,
            ("pointer-button", 7..) => {
                self.pointer(&fields[6])?;
                let event = if packet.get_bool(5) { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT };
                self.x.xtest_fake_input(event, packet.get_u32(4) as u8, 0, x11rb::NONE, 0, 0, 0)?;
            }
            ("keyboard-event", 5..) => {
                let attributes = &fields[4];
                let number = |key: &str| yaml_hash(attributes, key).map_or(0, yaml_u32);
                let modifiers = yaml_hash_strings(attributes, "modifiers");
                self.keyboard.event(&packet.get_str(2), number("keyval"), number("keycode"), packet.get_bool(3), &modifiers)?;
            }
            ("window-focus", 2..) => self.focus(wid(1))?,
            ("window-map", 6..) => {
                let geometry = [packet.get_i32(2), packet.get_i32(3), packet.get_i32(4), packet.get_i32(5)];
                self.place(wid(1), geometry, false)?;
            }
            ("window-configure", 3..) => {
                let config = &fields[2];
                let maximized = yaml_hash(config, "state").and_then(|state| yaml_hash(state, "maximized")?.as_bool());
                if let Some(maximized) = maximized.filter(|_| self.windows.contains_key(&wid(1))) {
                    self.set_maximized(wid(1), maximized)?;
                }
                let stale = self.windows.get(&wid(1)).is_some_and(|window| is_stale(config, window.resizes));
                if let [x, y, w, h] = integers(yaml_hash(config, "geometry"))[..] {
                    self.place(wid(1), [x, y, w, h], stale)?;
                }
            }
            ("window-close", 2..) => self.close(wid(1))?,
            ("clipboard-data", 3..) => {
                if let Some(text) = copied(&fields[2]) {
                    self.take_clipboard(text)?;
                }
            }
            ("clipboard-request", 3..) => self.ask_owner(packet.get_u64(1))?,
            // the latencies we would report are ones we do not measure
            ("ping", 2..) => self.send(json!(["ping-echo", packet.get_i64(1), 0, 0, 0, -1])),
            ("connection-close", _) => self.gone(id)?,
            _ => debug!("ignoring {kind}"),
        }
        Ok(())
    }

    fn hello(&mut self, peer: Peer, hello: &Yaml) -> Result<()> {
        info!("a client has connected");
        if let Some(previous) = self.client.replace(peer) {
            previous.close("new client");
            self.keyboard.release_all()?;
        }
        let dpi = screen_dpi(hello);
        self.launch(dpi)?;
        self.origin = scaled_origin(hello, (dpi as f64 / self.dpi as f64).max(1.0));
        self.video = decodes_video(hello);
        self.send(json!(["hello", {
            "version": env!("CARGO_PKG_VERSION"), "protocol-version": [8, 0], "ping": PING,
            "display": { "screen-dpi": self.dpi }, "clipboard": { "enabled": true, "selections": ["CLIPBOARD"] },
        }]));
        self.send(json!(["startup-complete"]));
        for window in self.windows.values_mut() {
            // it has none of this window yet, and will never acknowledge what the last one got
            window.frames.clear();
            (window.full, window.lossy, window.seen) = (true, false, (window.w, window.h));
        }
        // from the bottom up, so that a menu comes after the window it belongs to, and above it
        for id in self.x.query_tree(self.root)?.reply()?.children {
            if let Some(window) = self.windows.get(&id) {
                survive(self.announce(window));
            }
        }
        self.send_cursor()
    }

    fn pointer(&self, position: &Yaml) -> Result<()> {
        if let [x, y, ..] = integers(Some(position))[..] {
            let (x, y) = (clamp(x - self.origin.0), clamp(y - self.origin.1));
            self.x.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, x, y, 0)?;
        }
        Ok(())
    }

    fn focus(&mut self, wid: u32) -> Result<()> {
        if let Some(window) = self.windows.get(&wid) {
            if window.popup {
                return Ok(());
            }
            // its dialogs stay above it, as they do on the client's screen, and the menus above all
            let stacked = self.x.query_tree(self.root)?.reply()?.children;
            let popups = stacked.iter().copied().filter(|id| self.windows.get(id).is_some_and(|window| window.popup));
            for id in family(&stacked, wid, |id| self.windows.get(&id)?.owner).into_iter().chain(popups) {
                self.x.configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
            }
            // the application says which of the two ways it wants: to be given it, to be told, or both
            let hints = WmHints::get(&*self.x, wid)?.reply_unchecked()?;
            if hints.and_then(|hints| hints.input) != Some(false) {
                self.x.set_input_focus(InputFocus::PARENT, wid, x11rb::CURRENT_TIME)?;
            }
            self.ask(wid, self.atoms.WM_TAKE_FOCUS)?;
        } else {
            self.keyboard.release_all()?;
            self.x.set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)?;
        }
        Ok(())
    }

    // The client says where its window is.
    fn place(&mut self, wid: u32, [x, y, w, h]: [i32; 4], stale: bool) -> Result<()> {
        let Some(window) = self.windows.get_mut(&wid) else {
            return Ok(());
        };
        let size = (w.clamp(1, 16384) as u16, h.clamp(1, 16384) as u16);
        if window.seen != size {
            // a client's window starts out empty at its new size
            window.seen = size;
            window.full = true;
        }
        if !stale && !window.popup {
            self.x.configure_window(wid, &ConfigureWindowAux::new()
                .x(clamp(x - self.origin.0) as i32).y(clamp(y - self.origin.1) as i32)
                .width(size.0 as u32).height(size.1 as u32))?;
        }
        Ok(())
    }

    // Ask the window to close, if it is one that can be asked.
    fn close(&self, wid: u32) -> Result<()> {
        if !self.windows.contains_key(&wid) {
            return Ok(());
        }
        if !self.ask(wid, self.atoms.WM_DELETE_WINDOW)? {
            self.x.kill_client(wid)?;
        }
        Ok(())
    }

    // Send the window this message, if it is one it understands.
    fn ask(&self, wid: u32, what: Atom) -> Result<bool> {
        let protocols = self.atoms.WM_PROTOCOLS;
        let supported = self.x.get_property(false, wid, protocols, AtomEnum::ATOM, 0, 64)?.reply()?;
        let supported = supported.value32().is_some_and(|mut atoms| atoms.any(|atom| atom == what));
        if supported {
            let message = ClientMessageEvent::new(32, wid, protocols, [what, x11rb::CURRENT_TIME, 0, 0, 0]);
            self.x.send_event(false, wid, EventMask::NO_EVENT, message)?;
        }
        Ok(supported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yaml_rust2::YamlLoader;

    fn yaml(source: &str) -> Yaml {
        YamlLoader::load_from_str(source).unwrap().remove(0)
    }

    #[test]
    fn the_origin_is_the_corner_of_all_the_monitors() {
        assert_eq!(desktop_origin(&yaml("{}")), (0, 0));
        let hello = yaml(r#"{"display": {"monitors": {"0": {"geometry": [0, 0, 1920, 1200]}, "1": {"geometry": [-1920, 40, 1920, 1080]}}}}"#);
        assert_eq!(desktop_origin(&hello), (-1920, 0));
    }

    #[test]
    fn the_application_draws_for_the_resolution_of_the_screen() {
        assert_eq!(screen_dpi(&yaml("{}")), 96);
        assert_eq!(screen_dpi(&yaml("{display: {screen-dpi: 144}}")), 144);
        assert_eq!(screen_dpi(&yaml("{display: {screen-dpi: 5}}")), 96);
        let hello = yaml(r#"{"display": {"unscaled-origin": [-2561, 0], "monitors": {"0": {"geometry": [-1707, 0, 1707, 960]}}}}"#);
        assert_eq!(scaled_origin(&hello, 1.0), (-2561, 0));
        assert_eq!(scaled_origin(&hello, 1.5), (-1707, 0));
        assert_eq!(scaled_origin(&yaml(r#"{"display": {"monitors": {"0": {"geometry": [-1707, 0, 1707, 960]}}}}"#), 1.0), (-1707, 0));
    }

    #[test]
    fn video_is_for_a_client_that_decodes_it() {
        assert!(decodes_video(&yaml("{encoding: {options: [jpeg, h264], full_csc_modes: {h264: [YUV420P]}}}")));
        assert!(!decodes_video(&yaml("{encoding: {options: [jpeg, h264], full_csc_modes: {h264: [YUV444P]}}}")));
        assert!(!decodes_video(&yaml("{encoding: {options: [jpeg, webp]}}")));
        assert!(!decodes_video(&yaml("{}")));
    }

    #[test]
    fn a_geometry_older_than_the_last_resize_is_stale() {
        assert!(is_stale(&yaml("{resize-counter: 1}"), 2));
        assert!(!is_stale(&yaml("{resize-counter: 2}"), 2));
        // a client that does not count
        assert!(!is_stale(&yaml("{}"), 2));
    }
}
