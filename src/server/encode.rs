// src/server/encode.rs
// The encoder thread: turns captured pixels into `window-draw` packets.
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender};

use libwebp_sys::*;
use log::{error, warn};
use serde_json::{Value, json};
use turbojpeg::{Compressor, Image, PixelFormat, Subsamp};

use crate::server::Result;
use crate::server::peer::encode;
use crate::server::server::Msg;
use crate::server::video::Stream;
use crate::server::window::{Rect, SMALL, Slot};

// what makes a picture text or drawing rather than a photo, and how many pixels to look at
const FEW_COLOURS: usize = 256;
const SAMPLES: usize = 4096;
// how many rows to look at to tell text from a drawing
const ROWS: usize = 16;
const JPEG_QUALITY: i32 = 92;

pub enum Work {
    Encode(Job),
    // the window is gone
    Forget(u32),
}

pub struct Job {
    pub wid: u32,
    pub client: u64,
    // the areas to send, whose pixels follow one another in the slot
    pub areas: Vec<Rect>,
    pub slot: Slot,
    pub lossless: bool,
    // the first area is the next frame of a video
    pub moving: bool,
    // the sequence number of the first area
    pub sequence: u64,
    pub out: Sender<Vec<u8>>,
}

struct Video {
    client: u64,
    area: Rect,
    text: bool,
    // none when the area cannot be encoded
    stream: Option<Stream>,
}

struct Encoder {
    jpeg: Compressor,
    videos: HashMap<u32, Video>,
    // whether text is exact while it moves too, which takes longer than h264
    exact_text: bool,
}

// Keep the several megabytes that every picture takes, for the next one. Or else the allocator may
// return them to the kernel each time, which then has to clear them again.
fn keep_memory() {
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 32 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 << 20);
    }
}

pub fn run(queue: Receiver<Work>, inbox: Sender<Msg>) {
    keep_memory();
    let jpeg = match new_jpeg() {
        Ok(jpeg) => jpeg,
        Err(e) => return error!("no jpeg encoder: {e}"),
    };
    let exact_text = std::env::var_os("XPRA_EXACT_TEXT").is_some();
    let mut encoder = Encoder { jpeg, videos: HashMap::new(), exact_text };
    for work in queue {
        let job = match work {
            Work::Encode(job) => job,
            Work::Forget(wid) => {
                encoder.videos.remove(&wid);
                continue;
            }
        };
        let mut offset = 0;
        let mut lossy = false;
        for (i, area) in job.areas.iter().enumerate() {
            let end = offset + area.size() as usize * 4;
            let (coding, frame, encoded) = encoder.encode(&job, *area, &job.slot.pixels()[offset..end]);
            offset = end;
            let data = match encoded {
                Ok(data) => data,
                Err(e) => {
                    // sent all the same: the client acknowledges it, which is what moves us on
                    error!("cannot encode {area:?} as {coding}: {e}");
                    Vec::new()
                }
            };
            lossy |= coding != "webp";
            let mut options = json!({ "flush": job.areas.len() - 1 - i });
            if let Some(frame) = frame {
                options["frame"] = frame.into();
                if frame == 0 {
                    options["full-range"] = Value::Bool(true);
                }
            }
            let packet = json!([
                "window-draw", job.wid, area.x, area.y, area.w, area.h, coding,
                "", job.sequence + i as u64, area.w as u32 * 4, options,
            ]);
            // fails when that client is gone, which the session finds out by itself
            let _ = job.out.send(encode(&packet, Some((7, &data))));
        }
        let text = job.moving.then_some(!lossy);
        if inbox.send(Msg::Encoded { wid: job.wid, slot: job.slot, lossy, text }).is_err() {
            return;
        }
    }
}

impl Encoder {
    // The encoding chosen for an area, its number if it is the frame of a video, and its data.
    fn encode(&mut self, job: &Job, area: Rect, pixels: &[u8]) -> (&'static str, Option<u64>, Result<Vec<u8>>) {
        let (w, h) = (area.w as usize, area.h as usize);
        if area.size() <= SMALL {
            return ("webp", None, webp(pixels, w, h));
        }
        let text = few_colours(pixels) && (!job.moving || is_text(pixels, w));
        let exact = job.lossless || text && (!job.moving || self.exact_text);
        if job.moving && !exact && area.is_even() {
            if let Some(stream) = self.stream(job, area, text) {
                return ("h264", Some(stream.frames), stream.encode(pixels));
            }
        } else {
            // it has stopped, so the video is over
            self.videos.remove(&job.wid);
        }
        match exact {
            true => ("webp", None, webp(pixels, w, h)),
            false => ("jpeg", None, to_jpeg(&mut self.jpeg, pixels, w, h)),
        }
    }

    // The video this window is showing, a new one if it is not of the same area for the same client, or
    // if it was of text and no longer is.
    fn stream(&mut self, job: &Job, area: Rect, text: bool) -> Option<&mut Stream> {
        let same = |v: &Video| v.client == job.client && v.area == area && v.text == text;
        let current = self.videos.get(&job.wid).is_some_and(same);
        if !current {
            // has the client start over with its decoder too
            let _ = job.out.send(encode(&json!(["window-eos", job.wid]), None));
            let stream = Stream::new(area.w as usize, area.h as usize, text)
                .inspect_err(|e| warn!("no video for {area:?}: {e}"))
                .ok();
            self.videos.insert(job.wid, Video { client: job.client, area, text, stream });
        }
        self.videos.get_mut(&job.wid)?.stream.as_mut()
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

// Text is thin: nearly every pixel that is not background has a different one beside it, which often
// is the background. A simple 3D model may have as few colours, but it fills whole areas with them. In
// a map of 256 colours, as of a seismic section, every pixel may have another one, but there is no
// background between them. h264 shows both just as well with a fraction of the data.
fn is_text(pixels: &[u8], w: usize) -> bool {
    let h = pixels.len() / (w * 4);
    let rows = || {
        let some = pixels.chunks_exact(w * 4).skip(h / ROWS / 2).step_by((h / ROWS).max(1));
        some.map(|row| row.chunks_exact(4).map(|pixel| &pixel[..3]))
    };
    let mut colours: HashMap<&[u8], usize> = HashMap::new();
    for pixel in rows().flatten() {
        *colours.entry(pixel).or_default() += 1;
    }
    let count: usize = colours.values().sum();
    let (background, size) = colours.into_iter().max_by_key(|&(_, size)| size).unwrap_or_default();
    let (mut edges, mut beside_it) = (0, 0);
    for row in rows() {
        for (a, b) in row.clone().zip(row.skip(1)).filter(|(a, b)| a != b) {
            edges += 1;
            beside_it += (a == background || b == background) as usize;
        }
    }
    edges * 2 >= count - size && beside_it * 5 >= count - size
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
    fn text_is_thin_and_a_drawing_is_not() {
        let paint = |inked: fn(usize, usize) -> bool| -> Vec<u8> {
            (0..400 * 300).flat_map(|i| if inked(i % 400, i / 400) { [0; 4] } else { [255; 4] }).collect()
        };
        // strokes of two pixels, and a solid square
        assert!(is_text(&paint(|x, y| x % 10 < 2 && y % 20 < 15), 400));
        assert!(!is_text(&paint(|x, y| (100..300).contains(&x) && (50..250).contains(&y)), 400));
        // a blank page
        assert!(is_text(&paint(|_, _| false), 400));
    }

    #[test]
    fn a_map_of_few_colours_is_not_text() {
        // another colour at every pixel, and nothing on the left part
        let map = |blank: usize| -> Vec<u8> {
            (0..400 * 300).flat_map(|i| match i % 400 < blank {
                true => [255; 4],
                false => [(i % 400 * 3 + i / 400) as u8, 90, 20, 0],
            }).collect()
        };
        assert!(few_colours(&map(0)));
        assert!(!is_text(&map(0), 400));
        assert!(!is_text(&map(160), 400));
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
