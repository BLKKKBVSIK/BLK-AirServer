use std::ffi::c_void;
use std::ptr::{null, null_mut};

use eframe::egui::{Color32, ColorImage};
use rayon::prelude::*;

use crate::video::Decoded;

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CMFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

type OutputCallback = extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CVPixelBufferRef, CMTime, CMTime);

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    callback: OutputCallback,
    refcon: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFAllocatorNull: CFAllocatorRef;
    fn CFDictionaryCreateMutable(a: CFAllocatorRef, cap: isize, k: *const c_void, v: *const c_void) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(d: CFMutableDictionaryRef, k: *const c_void, v: *const c_void);
    fn CFNumberCreate(a: CFAllocatorRef, kind: isize, value: *const c_void) -> CFNumberRef;
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        a: CFAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_len: i32,
        out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        a: CFAllocatorRef,
        memory: *mut c_void,
        len: usize,
        block_allocator: CFAllocatorRef,
        custom: *const c_void,
        offset: usize,
        data_len: usize,
        flags: u32,
        out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        a: CFAllocatorRef,
        data: CMBlockBufferRef,
        format: CMFormatDescriptionRef,
        num_samples: isize,
        num_timing: isize,
        timing: *const c_void,
        num_sizes: isize,
        sizes: *const usize,
        out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTDecompressionSessionCreate(
        a: CFAllocatorRef,
        format: CMFormatDescriptionRef,
        decoder_spec: CFDictionaryRef,
        image_attrs: CFDictionaryRef,
        callback: *const VTDecompressionOutputCallbackRecord,
        out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        s: VTDecompressionSessionRef,
        sample: CMSampleBufferRef,
        flags: u32,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(s: VTDecompressionSessionRef) -> OSStatus;
    fn VTDecompressionSessionInvalidate(s: VTDecompressionSessionRef);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
}

const PIXEL_FORMAT_32BGRA: i32 = 0x4247_5241;
const CF_NUMBER_SINT32: isize = 3;

struct Output {
    buffer: CVPixelBufferRef,
    status: OSStatus,
}

extern "C" fn on_output(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: OSStatus,
    _flags: u32,
    image: CVPixelBufferRef,
    _pts: CMTime,
    _dur: CMTime,
) {
    let out = unsafe { &mut *(refcon as *mut Output) };
    out.status = status;
    if status == 0 && !image.is_null() {
        if !out.buffer.is_null() {
            unsafe { CFRelease(out.buffer as CFTypeRef) };
        }
        out.buffer = unsafe { CFRetain(image as CFTypeRef) } as CVPixelBufferRef;
    }
}

pub struct VtDecoder {
    sps: Vec<u8>,
    pps: Vec<u8>,
    format: CMFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    output: Box<Output>,
}

unsafe impl Send for VtDecoder {}

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1F).unwrap_or(0)
}

pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|n| n - 3).unwrap_or(data.len());
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        if end > s {
            nals.push(&data[s..end]);
        }
    }
    nals
}

impl VtDecoder {
    pub fn new() -> Self {
        Self {
            sps: Vec::new(),
            pps: Vec::new(),
            format: null_mut(),
            session: null_mut(),
            output: Box::new(Output {
                buffer: null_mut(),
                status: 0,
            }),
        }
    }

    fn teardown(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
                self.session = null_mut();
            }
            if !self.format.is_null() {
                CFRelease(self.format as CFTypeRef);
                self.format = null_mut();
            }
        }
    }

    fn rebuild(&mut self) -> Result<(), String> {
        self.teardown();
        let ptrs = [self.sps.as_ptr(), self.pps.as_ptr()];
        let sizes = [self.sps.len(), self.pps.len()];
        let mut format = null_mut();
        let st = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(null(), 2, ptrs.as_ptr(), sizes.as_ptr(), 4, &mut format)
        };
        if st != 0 {
            return Err(format!("VideoToolbox rejected the stream parameters ({})", st));
        }
        self.format = format;
        let session = unsafe {
            let attrs = CFDictionaryCreateMutable(
                null(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const _ as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const _ as *const c_void,
            );
            let fmt = PIXEL_FORMAT_32BGRA;
            let num = CFNumberCreate(null(), CF_NUMBER_SINT32, &fmt as *const i32 as *const c_void);
            CFDictionarySetValue(attrs, kCVPixelBufferPixelFormatTypeKey, num);
            CFRelease(num);
            let record = VTDecompressionOutputCallbackRecord {
                callback: on_output,
                refcon: &mut *self.output as *mut Output as *mut c_void,
            };
            let mut session = null_mut();
            let st = VTDecompressionSessionCreate(null(), format, null(), attrs, &record, &mut session);
            CFRelease(attrs as CFTypeRef);
            if st != 0 {
                return Err(format!("VideoToolbox could not start a decoder ({})", st));
            }
            session
        };
        self.session = session;
        Ok(())
    }

    pub fn decode(&mut self, annex_b: &[u8], convert: bool) -> Result<Decoded, String> {
        let mut avcc = Vec::with_capacity(annex_b.len() + 16);
        let mut params_changed = false;
        for nal in split_annex_b(annex_b) {
            match nal_type(nal) {
                7 => {
                    if self.sps != nal {
                        self.sps = nal.to_vec();
                        params_changed = true;
                    }
                }
                8 => {
                    if self.pps != nal {
                        self.pps = nal.to_vec();
                        params_changed = true;
                    }
                }
                9 => {}
                _ => {
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        if (params_changed || self.session.is_null()) && !self.sps.is_empty() && !self.pps.is_empty() {
            self.rebuild()?;
        }
        if avcc.is_empty() || self.session.is_null() {
            return Ok(Decoded::Nothing);
        }

        unsafe {
            let mut block = null_mut();
            let st = CMBlockBufferCreateWithMemoryBlock(
                null(),
                avcc.as_mut_ptr() as *mut c_void,
                avcc.len(),
                kCFAllocatorNull,
                null(),
                0,
                avcc.len(),
                0,
                &mut block,
            );
            if st != 0 {
                return Err(format!("could not wrap frame data ({})", st));
            }
            let size = avcc.len();
            let mut sample = null_mut();
            let st = CMSampleBufferCreateReady(null(), block, self.format, 1, 0, null(), 1, &size, &mut sample);
            CFRelease(block as CFTypeRef);
            if st != 0 {
                return Err(format!("could not build a sample ({})", st));
            }
            self.output.status = 0;
            let mut info = 0u32;
            let st = VTDecompressionSessionDecodeFrame(self.session, sample, 0, null_mut(), &mut info);
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            CFRelease(sample as CFTypeRef);
            if st != 0 {
                if st == -12909 || st == -12911 {
                    self.teardown();
                }
                return Err(format!("VideoToolbox decode error {}", st));
            }
            if self.output.status != 0 {
                return Err(format!("VideoToolbox frame error {}", self.output.status));
            }
        }

        let pb = std::mem::replace(&mut self.output.buffer, null_mut());
        if pb.is_null() {
            return Ok(Decoded::Nothing);
        }
        let image = convert.then(|| unsafe { bgra_to_color_image(pb) });
        unsafe { CFRelease(pb as CFTypeRef) };
        Ok(Decoded::Frame(image))
    }
}

unsafe fn bgra_to_color_image(pb: CVPixelBufferRef) -> ColorImage {
    CVPixelBufferLockBaseAddress(pb, 1);
    let w = CVPixelBufferGetWidth(pb);
    let h = CVPixelBufferGetHeight(pb);
    let stride = CVPixelBufferGetBytesPerRow(pb);
    let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
    let src = std::slice::from_raw_parts(base, stride * h);
    let mut pixels = vec![Color32::BLACK; w * h];
    pixels.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let line = &src[y * stride..y * stride + w * 4];
        for (px, bgra) in row.iter_mut().zip(line.chunks_exact(4)) {
            *px = Color32::from_rgb(bgra[2], bgra[1], bgra[0]);
        }
    });
    CVPixelBufferUnlockBaseAddress(pb, 1);
    ColorImage { size: [w, h], pixels }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        self.teardown();
        if !self.output.buffer.is_null() {
            unsafe { CFRelease(self.output.buffer as CFTypeRef) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(size: &str, extra: &[&str]) -> Option<Vec<u8>> {
        let ffmpeg = crate::recorder::find_tool("ffmpeg")?;
        let src = format!("testsrc2=size={}:rate=30:duration=1", size);
        let mut args = vec!["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &src];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[
            "-c:v", "libx264", "-profile:v", "high", "-bf", "0", "-tune", "zerolatency", "-pix_fmt",
            "yuv420p", "-f", "h264", "pipe:1",
        ]);
        let out = std::process::Command::new(ffmpeg).args(&args).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut units: Vec<Vec<u8>> = Vec::new();
        let mut pending: Vec<u8> = Vec::new();
        let mut pending_has_slice = false;
        for nal in split_annex_b(stream) {
            let t = nal_type(nal);
            let is_slice = matches!(t, 1 | 5);
            let first_slice = is_slice && nal.get(1).map(|b| b & 0x80 != 0).unwrap_or(false);
            let starts_new = (first_slice || matches!(t, 7 | 9)) && pending_has_slice;
            if starts_new {
                units.push(std::mem::take(&mut pending));
                pending_has_slice = false;
            }
            pending.extend_from_slice(&[0, 0, 0, 1]);
            pending.extend_from_slice(nal);
            pending_has_slice |= is_slice;
        }
        if pending_has_slice {
            units.push(pending);
        }
        units
    }

    fn decode_all(stream: &[u8]) -> (usize, Vec<String>, Vec<[usize; 2]>) {
        let mut dec = VtDecoder::new();
        let (mut frames, mut errors, mut sizes) = (0, Vec::new(), Vec::new());
        for unit in access_units(stream) {
            match dec.decode(&unit, true) {
                Ok(Decoded::Frame(Some(img))) => {
                    frames += 1;
                    if sizes.last() != Some(&img.size) {
                        sizes.push(img.size);
                    }
                }
                Ok(_) => {}
                Err(e) => errors.push(e),
            }
        }
        (frames, errors, sizes)
    }

    #[test]
    fn hardware_decodes_phone_sized_stream() {
        let Some(stream) = encode("662x1440", &[]) else { return };
        let (frames, errors, sizes) = decode_all(&stream);
        assert!(errors.is_empty(), "{:?}", errors);
        assert_eq!(frames, 30);
        assert_eq!(sizes, vec![[662, 1440]]);
    }

    #[test]
    fn hardware_follows_resolution_change() {
        let (Some(a), Some(b)) = (encode("662x1440", &[]), encode("1440x662", &[])) else { return };
        let mut both = a.clone();
        both.extend_from_slice(&b);
        let (frames, errors, sizes) = decode_all(&both);
        assert!(errors.is_empty(), "{:?}", errors);
        assert_eq!(frames, 60);
        assert_eq!(sizes, vec![[662, 1440], [1440, 662]]);
    }

    #[test]
    fn hardware_colours_are_correct() {
        let Some(stream) = encode("1280x720", &["-vf", "drawbox=x=0:y=0:w=640:h=720:color=red:t=fill,drawbox=x=640:y=0:w=640:h=720:color=white:t=fill"]) else {
            return;
        };
        let mut dec = VtDecoder::new();
        let img = access_units(&stream)
            .into_iter()
            .find_map(|u| match dec.decode(&u, true) {
                Ok(Decoded::Frame(Some(img))) => Some(img),
                _ => None,
            })
            .expect("frame");
        let red = img.pixels[360 * 1280 + 320];
        let white = img.pixels[360 * 1280 + 960];
        assert!(red.r() > 220 && red.g() < 40 && red.b() < 40, "{:?}", red);
        assert!(white.r() > 235 && white.g() > 235 && white.b() > 235, "{:?}", white);
    }
}
