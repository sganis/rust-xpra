// server/src/encode.rs
// The encoder thread: turns captured pixels into `window-draw` packets.
use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender};

use libwebp_sys::*;
use log::error;
use serde_json::json;
use turbojpeg::{Compressor, Image, PixelFormat, Subsamp};

use crate::Result;
use crate::peer::encode;
use crate::server::Msg;
use crate::window::{Rect, Slot};

// up to this many pixels, lossless is always the quicker and the smaller choice
const SMALL: usize = 256 * 256;
// what makes a picture text or drawing rather than a photo, and how many pixels to look at
const FEW_COLOURS: usize = 256;
const SAMPLES: usize = 4096;
const JPEG_QUALITY: i32 = 92;

pub struct Job {
    pub wid: u32,
    // the areas to send, whose pixels follow one another in the slot
    pub areas: Vec<Rect>,
    pub slot: Slot,
    pub lossless: bool,
    // the sequence number of the first area
    pub sequence: u64,
    pub out: Sender<Vec<u8>>,
}

pub fn run(jobs: Receiver<Job>, inbox: Sender<Msg>) {
    let mut jpeg = match new_jpeg() {
        Ok(jpeg) => jpeg,
        Err(e) => return error!("no jpeg encoder: {e}"),
    };
    for job in jobs {
        let mut offset = 0;
        let mut lossy = false;
        for (i, area) in job.areas.iter().enumerate() {
            let (w, h) = (area.w as usize, area.h as usize);
            let pixels = &job.slot.pixels()[offset..offset + w * h * 4];
            offset += w * h * 4;
            let exact = job.lossless || w * h <= SMALL || few_colours(pixels);
            let encoded = if exact { webp(pixels, w, h) } else { to_jpeg(&mut jpeg, pixels, w, h) };
            let data = match encoded {
                Ok(data) => data,
                Err(e) => {
                    // sent all the same: the client acknowledges it, which is what moves us on
                    error!("cannot encode {w}x{h}: {e}");
                    Vec::new()
                }
            };
            lossy |= !exact;
            let packet = json!([
                "window-draw", job.wid, area.x, area.y, w, h, if exact { "webp" } else { "jpeg" },
                "", job.sequence + i as u64, w * 4, { "flush": job.areas.len() - 1 - i },
            ]);
            // fails when that client is gone, which the session finds out by itself
            let _ = job.out.send(encode(&packet, Some((7, &data))));
        }
        if inbox.send(Msg::Encoded { wid: job.wid, slot: job.slot, lossy }).is_err() {
            return;
        }
    }
}

fn few_colours(pixels: &[u8]) -> bool {
    let count = pixels.len() / 4;
    // an odd step, so that it does not walk down a single column
    let step = (count / SAMPLES).max(1) | 1;
    let mut seen = HashSet::with_capacity(FEW_COLOURS + 1);
    pixels.chunks_exact(4).step_by(step).all(|pixel| {
        seen.insert([pixel[0], pixel[1], pixel[2]]);
        seen.len() <= FEW_COLOURS
    })
}

fn new_jpeg() -> Result<Compressor> {
    let mut jpeg = Compressor::new()?;
    jpeg.set_quality(JPEG_QUALITY)?;
    jpeg.set_subsamp(Subsamp::None)?;
    Ok(jpeg)
}

fn to_jpeg(jpeg: &mut Compressor, pixels: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let image = Image { pixels, width: w, pitch: w * 4, height: h, format: PixelFormat::BGRX };
    Ok(jpeg.compress_to_vec(image)?)
}

// Lossless webp, with the settings xpra uses for text.
fn webp(pixels: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let mut config = WebPConfig::new_with_preset(WebPPreset::WEBP_PRESET_TEXT, 100.0)
        .map_err(|()| "webp version mismatch")?;
    config.lossless = 1;
    config.quality = 0.0;
    // the quickest method, except where the time does not matter and the size does
    config.method = (w * h <= 2304) as i32;
    config.image_hint = WebPImageHint::WEBP_HINT_GRAPH;
    config.thread_level = 1;
    let mut picture = WebPPicture::new().map_err(|()| "webp version mismatch")?;
    picture.use_argb = 1;
    picture.width = w as i32;
    picture.height = h as i32;
    // SAFETY: `pixels` holds w*h*4 bytes, and the writer outlives the call that uses it
    unsafe {
        let mut writer: WebPMemoryWriter = std::mem::zeroed();
        WebPMemoryWriterInit(&mut writer);
        picture.writer = Some(WebPMemoryWrite);
        picture.custom_ptr = (&raw mut writer).cast();
        let done = WebPPictureImportBGRX(&mut picture, pixels.as_ptr(), w as i32 * 4) != 0
            && WebPEncode(&config, &mut picture) != 0;
        let data = match done {
            true => Ok(std::slice::from_raw_parts(writer.mem, writer.size).to_vec()),
            false => Err(format!("webp error {:?}", picture.error_code).into()),
        };
        WebPPictureFree(&mut picture);
        WebPMemoryWriterClear(&mut writer);
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a picture with `colours` different ones, in BGRX
    fn picture(w: usize, h: usize, colours: usize) -> Vec<u8> {
        (0..w * h).flat_map(|i| {
            let c = (i % colours) as u32;
            [c as u8, (c >> 8) as u8, 0x55, 0]
        }).collect()
    }

    #[test]
    fn text_has_few_colours_and_a_photo_has_many() {
        assert!(few_colours(&picture(640, 480, 200)));
        assert!(!few_colours(&picture(640, 480, 60_000)));
    }

    #[test]
    fn lossless_webp_gives_the_same_pixels_back() {
        let (w, h) = (67, 41);
        let pixels = picture(w, h, 1000);
        let data = webp(&pixels, w, h).unwrap();
        let (mut dw, mut dh) = (0, 0);
        let decoded = unsafe {
            let p = WebPDecodeBGRA(data.as_ptr(), data.len(), &mut dw, &mut dh);
            assert!(!p.is_null());
            let decoded = std::slice::from_raw_parts(p, w * h * 4).to_vec();
            WebPFree(p.cast());
            decoded
        };
        assert_eq!((dw, dh), (w as i32, h as i32));
        assert!(pixels.chunks(4).zip(decoded.chunks(4)).all(|(a, b)| a[..3] == b[..3]));
    }

    #[test]
    fn a_jpeg_has_the_size_it_was_given() {
        let data = to_jpeg(&mut new_jpeg().unwrap(), &picture(64, 48, 5000), 64, 48).unwrap();
        let header = turbojpeg::read_header(&data).unwrap();
        assert_eq!((header.width, header.height), (64, 48));
    }
}
