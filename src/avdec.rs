//! H.264 decoding with FFmpeg's libavcodec, used on Linux. The FFmpeg calls
//! live in `csrc/h264_decoder.c`; this is a thin safe wrapper around them.

use std::ffi::{c_char, c_int, c_void};

use eframe::egui::ColorImage;

#[allow(non_camel_case_types)]
type blk_h264 = c_void;

extern "C" {
    fn blk_h264_new() -> *mut blk_h264;
    fn blk_h264_free(d: *mut blk_h264);
    fn blk_h264_send(d: *mut blk_h264, data: *const u8, len: usize) -> c_int;
    fn blk_h264_receive(d: *mut blk_h264, want_rgba: c_int) -> c_int;
    fn blk_h264_rgba(d: *const blk_h264, width: *mut c_int, height: *mut c_int) -> *const u8;
    fn blk_h264_error(code: c_int, buf: *mut c_char, len: usize);
}

pub struct AvDecoder(*mut blk_h264);

// The decoder is only ever used from one thread at a time.
unsafe impl Send for AvDecoder {}

impl AvDecoder {
    pub fn new() -> Option<Self> {
        let raw = unsafe { blk_h264_new() };
        (!raw.is_null()).then_some(Self(raw))
    }

    /// Decodes one Annex B access unit. Returns the frames it produced (an
    /// image for each when `convert` is set) and any error.
    pub fn decode(&mut self, data: &[u8], convert: bool) -> (Vec<Option<ColorImage>>, Option<String>) {
        let mut frames = Vec::new();
        let sent = unsafe { blk_h264_send(self.0, data.as_ptr(), data.len()) };
        let mut error = (sent < 0).then(|| describe(sent));
        loop {
            let got = unsafe { blk_h264_receive(self.0, convert as c_int) };
            match got {
                0 => break,
                1 => frames.push(None),
                2 => frames.push(Some(self.image())),
                code => {
                    error.get_or_insert_with(|| describe(code));
                    break;
                }
            }
        }
        (frames, error)
    }

    fn image(&self) -> ColorImage {
        let (mut w, mut h) = (0, 0);
        let rgba = unsafe { blk_h264_rgba(self.0, &mut w, &mut h) };
        let (w, h) = (w.max(0) as usize, h.max(0) as usize);
        if rgba.is_null() || w == 0 || h == 0 {
            return ColorImage::new([0, 0], eframe::egui::Color32::BLACK);
        }
        let bytes = unsafe { std::slice::from_raw_parts(rgba, w * h * 4) };
        // Every pixel is opaque, so premultiplied and straight alpha agree.
        ColorImage::from_rgba_premultiplied([w, h], bytes)
    }
}

impl Drop for AvDecoder {
    fn drop(&mut self) {
        unsafe { blk_h264_free(self.0) };
    }
}

fn describe(code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    unsafe { blk_h264_error(code, buf.as_mut_ptr(), buf.len()) };
    let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    format!("FFmpeg: {}", text.to_string_lossy())
}
