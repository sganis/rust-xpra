// src/server/icon.rs
// The icon of a window, as the png image that is the only kind the client takes.
use serde_json::json;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

use crate::server::Result;
use crate::server::cursor::png;
use crate::server::peer::encode;
use crate::server::server::Server;

// how much of the property to read, in pixels: some applications have an icon of every size in it
const LONGEST: u32 = 1 << 20;
// the size of an icon in the taskbar, on a screen of 96 dpi
const SIZE: u32 = 32;

impl Server {
    // ["window-icon", wid, w, h, encoding, pixels]
    pub fn send_icon(&self, wid: u32) -> Result<()> {
        let Some(client) = &self.client else {
            return Ok(());
        };
        let icons = self.x.get_property(false, wid, self.atoms._NET_WM_ICON, AtomEnum::CARDINAL, 0, LONGEST)?.reply()?;
        let icons = icons.value32().map_or_else(Vec::new, Iterator::collect);
        if let Some((w, h, pixels)) = choose(&icons, SIZE * self.dpi / 96) {
            let image = png(w, h, &rgba(pixels));
            let _ = client.out.send(encode(&json!(["window-icon", wid, w, h, "png", ""]), Some((5, &image))));
        }
        Ok(())
    }
}

// The smallest icon that is large enough, or else the largest. They come one after the other, each
// as its width, its height and its pixels.
fn choose(mut data: &[u32], size: u32) -> Option<(u32, u32, &[u32])> {
    std::iter::from_fn(|| {
        let [w, h, rest @ ..] = data else {
            return None;
        };
        let (pixels, next) = rest.split_at_checked(*w as usize * *h as usize)?;
        data = next;
        Some((*w, *h, pixels))
    }).filter(|(.., pixels)| !pixels.is_empty()).min_by_key(|(w, ..)| if *w < size { u32::MAX - w } else { *w })
}

// From ARGB. Unlike those of a cursor, the colours are not multiplied by the alpha.
fn rgba(pixels: &[u32]) -> Vec<u8> {
    pixels.iter().flat_map(|pixel| pixel.rotate_left(8).to_be_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_is_the_smallest_that_is_large_enough() {
        let data: Vec<u32> = [4u32, 1, 2, 3].into_iter()
            .flat_map(|w| [vec![w, w], vec![w; (w * w) as usize]].concat())
            .collect();
        let width = |size| choose(&data, size).map(|(w, h, pixels)| (w, h, pixels.to_vec()));
        assert_eq!(width(2), Some((2, 2, vec![2; 4])));
        assert_eq!(width(3), Some((3, 3, vec![3; 9])));
        assert_eq!(width(48), Some((4, 4, vec![4; 16])));
    }

    #[test]
    fn an_icon_that_is_cut_short_is_left_out() {
        assert_eq!(choose(&[1, 1, 7, 2, 2, 8, 8], 2), Some((1, 1, &[7][..])));
        assert_eq!(choose(&[u32::MAX, u32::MAX, 8], 2), None);
        assert_eq!(choose(&[0, 0], 2), None);
        assert_eq!(choose(&[], 2), None);
    }

    #[test]
    fn the_alpha_goes_last_and_the_colours_stay() {
        assert_eq!(rgba(&[0x8010_2030]), [0x10, 0x20, 0x30, 0x80]);
    }
}
