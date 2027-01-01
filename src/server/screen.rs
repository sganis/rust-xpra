// src/server/screen.rs
// The client's screen, which the application is to take for its own: the resolution it draws for, and
// the size its windows and menus have to fit in.
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, ModeInfo, Rotation};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use xpra::net::packet::{yaml_hash, yaml_u32};
use yaml_rust2::Yaml;

use crate::server::Result;
use crate::server::client::integers;

// what the display starts with, and the most it can have
pub const LARGEST: (u16, u16) = (8192, 4096);

// The resolution of the client's screen. A client that sends it also takes our answer, which is
// the one the application draws for, and enlarges the windows by what is left only.
pub fn dpi(hello: &Yaml) -> u32 {
    yaml_hash(hello, "display").and_then(|d| yaml_hash(d, "screen-dpi")).map_or(96, yaml_u32).clamp(96, 384)
}

// The rectangle that the client's monitors make together, as x, y, width and height.
fn monitors(hello: &Yaml) -> Option<[i32; 4]> {
    let Yaml::Hash(monitors) = yaml_hash(yaml_hash(hello, "display")?, "monitors")? else {
        return None;
    };
    let corners = monitors.values().filter_map(|monitor| match integers(yaml_hash(monitor, "geometry"))[..] {
        [x, y, w, h] => Some([x, y, x + w, y + h]),
        _ => None,
    });
    let [left, top, right, bottom] = corners.reduce(|a, b| {
        [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
    })?;
    Some([left, top, right - left, bottom - top])
}

// The same in the pixels of an application that draws for `drawn` dpi. The client gives its monitors
// in those of 96 dpi, and goes by them unless it also sends the corner in its own.
pub fn desktop(hello: &Yaml, drawn: u32) -> Option<[i32; 4]> {
    let [x, y, w, h] = monitors(hello)?;
    let Some([left, top]) = integers(yaml_hash(yaml_hash(hello, "display")?, "unscaled-origin")).first_chunk().copied() else {
        return Some([x, y, w, h]);
    };
    let dpi = dpi(hello) as f64;
    let rest = (dpi / drawn as f64).max(1.0);
    let scaled = |value: i32, scale: f64| (value as f64 * scale).round() as i32;
    Some([scaled(left, 1.0 / rest), scaled(top, 1.0 / rest), scaled(w, dpi / 96.0 / rest), scaled(h, dpi / 96.0 / rest)])
}

// Give the display that size.
pub fn resize(x: &RustConnection, root: u32, w: i32, h: i32) -> Result<()> {
    let (w, h) = (w.clamp(320, LARGEST.0 as i32) as u16, h.clamp(200, LARGEST.1 as i32) as u16);
    let now = x.randr_get_screen_resources(root)?.reply()?;
    let (&[crtc, ..], &[output, ..]) = (&now.crtcs[..], &now.outputs[..]) else {
        return Err("the display has no screen".into());
    };
    let mode = match now.modes.iter().find(|mode| (mode.width, mode.height) == (w, h)) {
        Some(mode) => mode.id,
        None => {
            let name = format!("{w}x{h}");
            // 60 pictures a second
            let info = ModeInfo {
                width: w, height: h, htotal: w, vtotal: h, dot_clock: w as u32 * h as u32 * 60,
                name_len: name.len() as u16, ..Default::default()
            };
            let mode = x.randr_create_mode(root, info, name.as_bytes())?.reply()?.mode;
            x.randr_add_output_mode(output, mode)?.check()?;
            mode
        }
    };
    let mm = |pixels: u16| (pixels as f32 * 25.4 / 96.0).round() as u32;
    // in one go for the applications. What is shown has to fit in the display at every step
    x.grab_server()?;
    let show = |mode, outputs: &[u32]| -> Result<()> {
        x.randr_set_crtc_config(crtc, x11rb::CURRENT_TIME, now.config_timestamp, 0, 0, mode, Rotation::ROTATE0, outputs)?.reply()?;
        Ok(())
    };
    let done = show(x11rb::NONE, &[])
        .and_then(|()| Ok(x.randr_set_screen_size(root, w, h, mm(w), mm(h))?.check()?))
        .and_then(|()| show(mode, &[output]));
    x.ungrab_server()?;
    x.flush()?;
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use yaml_rust2::YamlLoader;

    fn yaml(source: &str) -> Yaml {
        YamlLoader::load_from_str(source).unwrap().remove(0)
    }

    #[test]
    fn the_application_draws_for_the_resolution_of_the_screen() {
        assert_eq!(dpi(&yaml("{}")), 96);
        assert_eq!(dpi(&yaml("{display: {screen-dpi: 144}}")), 144);
        assert_eq!(dpi(&yaml("{display: {screen-dpi: 5}}")), 96);
    }

    #[test]
    fn the_desktop_has_all_the_monitors() {
        assert_eq!(desktop(&yaml("{}"), 96), None);
        let hello = yaml(r#"{"display": {"monitors": {"0": {"geometry": [0, 0, 1920, 1200]}, "1": {"geometry": [-1920, 40, 1920, 1080]}}}}"#);
        assert_eq!(desktop(&hello, 96), Some([-1920, 0, 3840, 1200]));
    }

    #[test]
    fn the_desktop_is_in_the_pixels_that_are_drawn() {
        let hello = yaml(r#"{"display": {"screen-dpi": 144, "unscaled-origin": [-1920, 0], "monitors": {"0": {"geometry": [-1280, 0, 1280, 800]}}}}"#);
        assert_eq!(desktop(&hello, 144), Some([-1920, 0, 1920, 1200]));
        assert_eq!(desktop(&hello, 96), Some([-1280, 0, 1280, 800]));
        // one that enlarges everything by itself
        let hello = yaml(r#"{"display": {"monitors": {"0": {"geometry": [-1280, 0, 1280, 800]}}}}"#);
        assert_eq!(desktop(&hello, 144), Some([-1280, 0, 1280, 800]));
    }
}
