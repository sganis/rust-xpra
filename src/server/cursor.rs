// src/server/cursor.rs
// The pointer's shape, as the png image that is the only cursor encoding the client takes.
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageAndNameReply};
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::server::Result;
use crate::server::peer::encode;

// the arrow in the X cursor font, whose mask is the glyph after it
const LEFT_PTR: u16 = 68;

// Have an arrow over the windows whose application does not choose a pointer, as dialogs and menus
// often do not: they show that of the root window, which starts out as a cross.
pub fn set_default(x: &RustConnection, root: u32) -> Result<()> {
    let (font, arrow) = (x.generate_id()?, x.generate_id()?);
    x.open_font(font, b"cursor")?.check()?;
    x.create_glyph_cursor(arrow, font, font, LEFT_PTR, LEFT_PTR + 1, 0, 0, 0, 0xffff, 0xffff, 0xffff)?.check()?;
    x.close_font(font)?;
    // for the client to show its own arrow, since the ones in this font have no name
    x.xfixes_set_cursor_name(arrow, b"left_ptr")?;
    x.change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(arrow))?.check()?;
    Ok(())
}

// ["cursor-data", encoding, w, h, xhot, yhot, serial, pixels, name]
pub fn cursor_packet(cursor: &GetCursorImageAndNameReply) -> Vec<u8> {
    let (w, h) = (cursor.width as u32, cursor.height as u32);
    let image = png(w, h, &straight_rgba(&cursor.cursor_image));
    // for the client to show its own pointer of that shape, if it has one
    let name = String::from_utf8_lossy(&cursor.name);
    let packet = json!([
        "cursor-data", "png", w, h, cursor.xhot, cursor.yhot, cursor.cursor_serial, "", name,
    ]);
    encode(&packet, Some((7, &image)))
}

// X gives ARGB with the colours already multiplied by the alpha, png wants them as they were.
fn straight_rgba(pixels: &[u32]) -> Vec<u8> {
    pixels.iter().flat_map(|pixel| {
        let [a, r, g, b] = pixel.to_be_bytes();
        let straight = |c: u8| match a {
            0 => 0,
            _ => (c as u32 * 255 / a as u32).min(255) as u8,
        };
        [straight(r), straight(g), straight(b), a]
    }).collect()
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ *byte as u32, |crc, _| (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg()))
    })
}

fn adler32(data: &[u8]) -> u32 {
    let (a, b) = data.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + *byte as u32) % 65521;
        (a, (b + a) % 65521)
    });
    b << 16 | a
}

// An uncompressed png: a cursor or an icon is a few kilobytes and rarely changes, not worth a dependency.
pub fn png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(rgba.len() + h as usize);
    for row in rgba.chunks(w.max(1) as usize * 4) {
        raw.push(0);    // no filter
        raw.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xffff).count();
    for (i, block) in raw.chunks(0xffff).enumerate() {
        zlib.push((i + 1 == blocks) as u8);
        zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut header = [w.to_be_bytes(), h.to_be_bytes()].concat();
    header.extend_from_slice(&[8, 6, 0, 0, 0]);     // 8 bits per channel, rgba
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", &header), (b"IDAT", &zlib), (b"IEND", &Vec::new())] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksums_match_the_published_test_values() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn alpha_is_divided_back_out_of_the_colours() {
        assert_eq!(straight_rgba(&[0xff10_2030]), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(straight_rgba(&[0x8040_0000]), [127, 0, 0, 0x80]);
        assert_eq!(straight_rgba(&[0]), [0, 0, 0, 0]);
    }

    #[test]
    fn a_png_ends_with_the_standard_trailer() {
        let image = png(1, 1, &[1, 2, 3, 4]);
        assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(image.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]));
    }
}
