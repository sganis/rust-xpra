// src/server/video.rs
// An h264 stream of one area of a window, with openh264.
use std::ptr::null_mut;

use openh264_sys2::source::APILoader;
use openh264_sys2::*;
use yuv::{
    YuvChromaSubsampling, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix, bgra_to_yuv420,
};

use crate::server::Result;

// The same settings as xpra's own encoder, but for text. A fixed quality: when the network cannot
// keep up it is the number of frames that goes down (`FRAMES` in server.rs), not the picture.
const QP: i32 = 29;
const THREADS: u16 = 2;

pub struct Stream {
    encoder: *mut ISVCEncoder,
    w: usize,
    h: usize,
    yuv: YuvPlanarImageMut<'static, u8>,
    // how many have been encoded
    pub frames: u64,
}

fn check(what: &str, status: i32) -> Result<()> {
    match status {
        0 => Ok(()),
        _ => Err(format!("openh264 {what} failed: {status}").into()),
    }
}

impl Stream {
    // `w` and `h` are even. For `text` it looks for what has scrolled, or else every step of a page is
    // sent in full. Anything else that changes a lot takes longer that way.
    pub fn new(w: usize, h: usize, text: bool) -> Result<Stream> {
        let mut encoder = null_mut();
        // SAFETY: openh264 fills in the encoder, whose methods then take it as their first argument
        unsafe {
            check("create", APILoader::WelsCreateSVCEncoder(&mut encoder))?;
            // from here on, dropping it frees the encoder
            let yuv = YuvPlanarImageMut::alloc(w as u32, h as u32, YuvChromaSubsampling::Yuv420);
            let stream = Stream { encoder, w, h, yuv, frames: 0 };
            let api = &**encoder;
            let mut params: SEncParamExt = std::mem::zeroed();
            check("defaults", api.GetDefaultParams.ok_or("no defaults")?(encoder, &mut params))?;
            params.iUsageType = if text { SCREEN_CONTENT_REAL_TIME } else { CAMERA_VIDEO_REAL_TIME };
            // text cannot have it, and it says so
            params.bEnableAdaptiveQuant &= !text;
            params.iPicWidth = w as i32;
            params.iPicHeight = h as i32;
            params.fMaxFrameRate = 30.0;
            params.iRCMode = RC_OFF_MODE;
            params.iComplexityMode = LOW_COMPLEXITY;
            params.bEnableBackgroundDetection = false;
            params.iMultipleThreadIdc = THREADS;
            params.bUseLoadBalancing = false;
            params.iEntropyCodingModeFlag = 1;
            let layer = &mut params.sSpatialLayers[0];
            layer.uiProfileIdc = PRO_MAIN;
            layer.iDLayerQp = QP;
            layer.sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
            layer.sSliceArgument.uiSliceNum = THREADS as u32;
            layer.bVideoSignalTypePresent = true;
            layer.bFullRange = true;
            check("setup", api.InitializeExt.ok_or("no setup")?(encoder, &params))?;
            Ok(stream)
        }
    }

    // `pixels` is BGRX, without padding.
    pub fn encode(&mut self, pixels: &[u8]) -> Result<Vec<u8>> {
        bgra_to_yuv420(
            &mut self.yuv, pixels, self.w as u32 * 4,
            YuvRange::Full, YuvStandardMatrix::Bt601, YuvConversionMode::Balanced,
        )?;
        let yuv = &mut self.yuv;
        // SAFETY: the planes outlive the call, and the output is read before the next one, which is
        // how long openh264 keeps it
        unsafe {
            let mut picture: SSourcePicture = std::mem::zeroed();
            picture.iColorFormat = videoFormatI420 as i32;
            picture.iPicWidth = self.w as i32;
            picture.iPicHeight = self.h as i32;
            picture.iStride = [yuv.y_stride as i32, yuv.u_stride as i32, yuv.v_stride as i32, 0];
            picture.pData = [
                yuv.y_plane.borrow_mut().as_mut_ptr(), yuv.u_plane.borrow_mut().as_mut_ptr(),
                yuv.v_plane.borrow_mut().as_mut_ptr(), null_mut(),
            ];
            picture.uiTimeStamp = self.frames as i64 * 33;
            let mut info: SFrameBSInfo = std::mem::zeroed();
            check("encode", (**self.encoder).EncodeFrame.ok_or("no encode")?(self.encoder, &picture, &mut info))?;
            self.frames += 1;
            let mut data = Vec::with_capacity(info.iFrameSizeInBytes as usize);
            for layer in &info.sLayerInfo[..info.iLayerNum as usize] {
                let units = std::slice::from_raw_parts(layer.pNalLengthInByte, layer.iNalCount as usize);
                let size: i32 = units.iter().sum();
                data.extend_from_slice(std::slice::from_raw_parts(layer.pBsBuf, size as usize));
            }
            Ok(data)
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if let Some(uninitialize) = (**self.encoder).Uninitialize {
                uninitialize(self.encoder);
            }
            APILoader::WelsDestroySVCEncoder(self.encoder);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a gradient that moves by `step`, in BGRX
    fn picture(w: usize, h: usize, step: usize) -> Vec<u8> {
        (0..w * h).flat_map(|i| [(i % w + step) as u8, (i / w) as u8, 0x80, 0]).collect()
    }

    fn first_unit(data: &[u8]) -> u8 {
        assert_eq!(data[..4], [0, 0, 0, 1]);
        data[4] & 0x1f
    }

    #[test]
    fn a_stream_starts_with_its_parameters_and_goes_on_with_small_frames() {
        let mut stream = Stream::new(640, 482, false).unwrap();
        let first = stream.encode(&picture(640, 482, 0)).unwrap();
        let second = stream.encode(&picture(640, 482, 2)).unwrap();
        // a sequence parameter set, then a slice that depends on what came before it
        assert_eq!((first_unit(&first), first_unit(&second)), (7, 1));
        assert!(second.len() < first.len());
        assert_eq!(stream.frames, 2);
    }

    #[test]
    fn a_page_that_scrolls_is_not_sent_again() {
        // strokes with nothing in common between the lines, as those of text
        let page = |top: usize| -> Vec<u8> {
            (0..640 * 480).flat_map(|i| {
                let place = ((i / 640 + top) / 2 * 1000 + i % 640 / 3) as u32;
                let noise = (place ^ place >> 7).wrapping_mul(0x9E37_79B1);
                [if (noise ^ noise >> 15).wrapping_mul(0x85EB_CA77) >> 30 == 0 { 220 } else { 30 }; 4]
            }).collect()
        };
        let mut stream = Stream::new(640, 480, true).unwrap();
        let first = stream.encode(&page(0)).unwrap();
        let second = stream.encode(&page(40)).unwrap();
        assert!(second.len() * 4 < first.len(), "{} after {}", second.len(), first.len());
    }

    #[test]
    fn an_area_that_is_too_large_is_an_error() {
        assert!(Stream::new(8192, 4096, false).is_err());
    }
}
