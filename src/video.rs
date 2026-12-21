use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::ColorImage;
#[cfg(target_os = "macos")]
use eframe::egui::Color32;
#[cfg(target_os = "macos")]
use openh264::{decoder::Decoder, formats::YUVSource, nal_units};
#[cfg(target_os = "macos")]
use rayon::prelude::*;

use crate::recorder::RecorderHub;
use crate::state::{log_event, request_repaint, SharedState, SourceId, StreamInfo, VideoFrame};

const BACKLOG_WARNING: usize = 30;
const STATS_INTERVAL: Duration = Duration::from_secs(2);

enum VideoMsg {
    AnnexB(Vec<u8>, Instant),
    Reset,
}

pub struct VideoPipeline {
    source: SourceId,
    tx: Option<Sender<VideoMsg>>,
    thread: Option<JoinHandle<()>>,
    shared: SharedState,
}

impl VideoPipeline {
    pub fn start(source: SourceId, title: String, shared: SharedState, recorder: RecorderHub) -> Self {
        let (tx, rx) = unbounded::<VideoMsg>();
        if let Ok(mut s) = shared.lock() {
            s.streams.insert(
                source.clone(),
                StreamInfo {
                    title,
                    frame: None,
                    last_frame: None,
                    frames_decoded: 0,
                    decode_errors: 0,
                    fps: 0.0,
                    decode_ms: 0.0,
                    backlog: 0,
                },
            );
        }
        let thread_source = source.clone();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name(format!("video-{}", source.key()))
            .spawn(move || decode_loop(thread_source, rx, thread_shared, recorder))
            .expect("spawn video decoder thread");
        Self {
            source,
            tx: Some(tx),
            thread: Some(thread),
            shared,
        }
    }

    pub fn push(&self, annex_b: &[u8]) {
        if annex_b.is_empty() {
            return;
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(VideoMsg::AnnexB(annex_b.to_vec(), Instant::now()));
        }
    }

    pub fn reset(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(VideoMsg::Reset);
        }
    }

    pub fn set_title(&self, title: &str) {
        if let Ok(mut s) = self.shared.lock() {
            if let Some(info) = s.streams.get_mut(&self.source) {
                info.title = title.to_string();
            }
        }
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(mut s) = self.shared.lock() {
            s.streams.remove(&self.source);
        }
        request_repaint();
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct Matrix {
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

#[cfg(target_os = "macos")]
const BT601: Matrix = Matrix { rv: 409, gu: 100, gv: 208, bu: 516 };
#[cfg(target_os = "macos")]
const BT709: Matrix = Matrix { rv: 459, gu: 55, gv: 136, bu: 541 };

#[cfg(target_os = "macos")]
fn matrix_for(height: usize, width: usize) -> Matrix {
    if width.max(height) >= 1280 || width.min(height) >= 720 {
        BT709
    } else {
        BT601
    }
}

#[cfg(target_os = "macos")]
#[inline]
fn clamp(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[cfg(target_os = "macos")]
pub fn yuv_to_color_image(yuv: &impl YUVSource) -> ColorImage {
    let (w, h) = yuv.dimensions();
    let (sy, su, sv) = yuv.strides();
    let (yp, up, vp) = (yuv.y(), yuv.u(), yuv.v());
    let m = matrix_for(h, w);
    let mut pixels = vec![Color32::BLACK; w * h];
    pixels
        .par_chunks_mut(w * 2)
        .enumerate()
        .for_each(|(pair, rows)| {
            let cy = pair;
            for (dy, row) in rows.chunks_mut(w).enumerate() {
                let y_row = &yp[(pair * 2 + dy) * sy..];
                let u_row = &up[cy * su..];
                let v_row = &vp[cy * sv..];
                for (x, px) in row.iter_mut().enumerate() {
                    let c = 298 * (y_row[x] as i32 - 16);
                    let d = u_row[x / 2] as i32 - 128;
                    let e = v_row[x / 2] as i32 - 128;
                    *px = Color32::from_rgb(
                        clamp((c + m.rv * e + 128) >> 8),
                        clamp((c - m.gu * d - m.gv * e + 128) >> 8),
                        clamp((c + m.bu * d + 128) >> 8),
                    );
                }
            }
        });
    ColorImage { size: [w, h], pixels }
}

pub enum Decoded {
    Nothing,
    Frame(Option<ColorImage>),
}

enum FrameDecoder {
    #[cfg(target_os = "macos")]
    Hardware(crate::vt::VtDecoder),
    #[cfg(target_os = "macos")]
    Software(Decoder),
    #[cfg(not(target_os = "macos"))]
    Software(crate::avdec::AvDecoder),
}

impl FrameDecoder {
    fn new(prefer_hardware: bool) -> Option<Self> {
        #[cfg(target_os = "macos")]
        if prefer_hardware {
            return Some(FrameDecoder::Hardware(crate::vt::VtDecoder::new()));
        }
        let _ = prefer_hardware;
        #[cfg(target_os = "macos")]
        return Decoder::new().ok().map(FrameDecoder::Software);
        #[cfg(not(target_os = "macos"))]
        return crate::avdec::AvDecoder::new().map(FrameDecoder::Software);
    }

    fn name(&self) -> &'static str {
        match self {
            #[cfg(target_os = "macos")]
            FrameDecoder::Hardware(_) => "VideoToolbox (hardware)",
            #[cfg(target_os = "macos")]
            FrameDecoder::Software(_) => "OpenH264 (software)",
            #[cfg(not(target_os = "macos"))]
            FrameDecoder::Software(_) => "FFmpeg (software)",
        }
    }

    fn decode(&mut self, data: &[u8], convert: bool) -> (Vec<Decoded>, Vec<String>) {
        match self {
            #[cfg(target_os = "macos")]
            FrameDecoder::Hardware(vt) => match vt.decode(data, convert) {
                Ok(d) => (vec![d], Vec::new()),
                Err(e) => (Vec::new(), vec![e]),
            },
            #[cfg(not(target_os = "macos"))]
            FrameDecoder::Software(dec) => {
                let (frames, error) = dec.decode(data, convert);
                (frames.into_iter().map(Decoded::Frame).collect(), error.into_iter().collect())
            }
            #[cfg(target_os = "macos")]
            FrameDecoder::Software(dec) => {
                let mut out = Vec::new();
                let mut errors = Vec::new();
                for nal in nal_units(data) {
                    match dec.decode(nal) {
                        Ok(Some(yuv)) => out.push(Decoded::Frame(convert.then(|| yuv_to_color_image(&yuv)))),
                        Ok(None) => {}
                        Err(e) => errors.push(e.to_string()),
                    }
                }
                (out, errors)
            }
        }
    }
}

struct Stats {
    window_start: Instant,
    packets: u32,
    bytes: usize,
    frames: u32,
    shown: u32,
    errors: u32,
    decode_time: Duration,
    max_latency: Duration,
    first_error: Option<String>,
}

impl Stats {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            packets: 0,
            bytes: 0,
            frames: 0,
            shown: 0,
            errors: 0,
            decode_time: Duration::ZERO,
            max_latency: Duration::ZERO,
            first_error: None,
        }
    }
}

fn open_dump(source: &SourceId) -> Option<std::fs::File> {
    let path = crate::config::data_dir().join(format!("last-{}.h264", source.key()));
    std::fs::File::create(path).ok()
}

const DUMP_LIMIT: usize = 200 * 1024 * 1024;
const HARDWARE_FAILURES_BEFORE_FALLBACK: u32 = 20;

fn decode_loop(source: SourceId, rx: Receiver<VideoMsg>, shared: SharedState, recorder: RecorderHub) {
    let Some(mut decoder) = FrameDecoder::new(true) else {
        log_event(&shared, "Could not initialise an H.264 decoder");
        return;
    };
    log_event(&shared, format!("Video decoder: {}", decoder.name()));
    let mut version = 0u64;
    let mut stats = Stats::new();
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables, unused_assignments))]
    let mut consecutive_errors = 0u32;
    let mut backlog_warned = false;
    let mut dump = open_dump(&source);
    let mut dumped = 0usize;
    let mut history: Vec<u8> = Vec::new();

    while let Ok(msg) = rx.recv() {
        let (data, received) = match msg {
            VideoMsg::AnnexB(d, t) => (d, t),
            VideoMsg::Reset => {
                let hardware = !matches!(decoder, FrameDecoder::Software(_));
                if let Some(d) = FrameDecoder::new(hardware) {
                    decoder = d;
                }
                continue;
            }
        };
        recorder.write_video(&source, &data);
        if let Some(f) = dump.as_mut() {
            if dumped < DUMP_LIMIT {
                use std::io::Write;
                let _ = f.write_all(&data);
                dumped += data.len();
            }
        }
        if history.len() < 4 * 1024 * 1024 {
            history.extend_from_slice(&data);
        }
        stats.packets += 1;
        stats.bytes += data.len();

        let backlog = rx.len();
        if backlog > BACKLOG_WARNING && !backlog_warned {
            backlog_warned = true;
            log_event(&shared, format!("Video decoder is falling behind ({} packets queued)", backlog));
        } else if backlog == 0 {
            backlog_warned = false;
        }

        let started = Instant::now();
        let (outputs, errors) = decoder.decode(&data, backlog == 0);
        stats.decode_time += started.elapsed();
        stats.max_latency = stats.max_latency.max(received.elapsed());

        let mut image = None;
        for out in outputs {
            if let Decoded::Frame(img) = out {
                stats.frames += 1;
                if img.is_some() {
                    image = img;
                }
            }
        }
        if errors.is_empty() {
            if image.is_some() {
                consecutive_errors = 0;
            }
        } else {
            stats.errors += errors.len() as u32;
            consecutive_errors += 1;
            if stats.first_error.is_none() {
                stats.first_error = errors.first().cloned();
            }
            if let Ok(mut s) = shared.lock() {
                if let Some(info) = s.streams.get_mut(&source) {
                    info.decode_errors += errors.len() as u64;
                }
            }
            #[cfg(target_os = "macos")]
            if matches!(decoder, FrameDecoder::Hardware(_)) && consecutive_errors >= HARDWARE_FAILURES_BEFORE_FALLBACK {
                if let Some(mut soft) = FrameDecoder::new(false) {
                    log_event(&shared, format!("Hardware decoding keeps failing ({}); switching to software", errors[0]));
                    let _ = soft.decode(&history, false);
                    decoder = soft;
                    consecutive_errors = 0;
                }
            }
        }
        if history.len() >= 4 * 1024 * 1024 {
            history.clear();
        }

        let window = stats.window_start.elapsed();
        let update = (window >= Duration::from_secs(1)).then(|| {
            (
                stats.frames as f32 / window.as_secs_f32(),
                if stats.packets > 0 { stats.decode_time.as_secs_f32() * 1000.0 / stats.packets as f32 } else { 0.0 },
            )
        });

        if image.is_some() || update.is_some() {
            if let Ok(mut s) = shared.lock() {
                if let Some(info) = s.streams.get_mut(&source) {
                    if let Some(img) = image.take() {
                        version += 1;
                        stats.shown += 1;
                        info.frame = Some(VideoFrame {
                            width: img.size[0],
                            height: img.size[1],
                            image: Arc::new(img),
                            version,
                        });
                        info.frames_decoded += 1;
                        info.last_frame = Some(Instant::now());
                    }
                    info.backlog = backlog;
                    if let Some((fps, ms)) = update {
                        info.fps = fps;
                        info.decode_ms = ms;
                    }
                }
            }
            request_repaint();
        }

        if window >= STATS_INTERVAL {
            let size = shared
                .lock()
                .ok()
                .and_then(|s| s.streams.get(&source).and_then(|i| i.frame.as_ref().map(|f| (f.width, f.height))))
                .unwrap_or((0, 0));
            log_event(
                &shared,
                format!(
                    "Video {}x{} via {}: {} packets ({} KB), {} frames decoded, {} shown, {} errors{}, decode {:.1} ms, max delay {} ms",
                    size.0,
                    size.1,
                    decoder.name(),
                    stats.packets,
                    stats.bytes / 1024,
                    stats.frames,
                    stats.shown,
                    stats.errors,
                    stats.first_error.as_ref().map(|e| format!(" (first: {})", e)).unwrap_or_default(),
                    stats.decode_time.as_secs_f32() * 1000.0 / stats.packets.max(1) as f32,
                    stats.max_latency.as_millis()
                ),
            );
            stats = Stats::new();
        }
    }
}

pub fn shared_frame(shared: &SharedState, source: &SourceId) -> Option<VideoFrame> {
    shared
        .lock()
        .ok()
        .and_then(|s| s.streams.get(source).and_then(|i| i.frame.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::new_shared_state;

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

    /// Splits an Annex B stream into access units the way AirPlay sends them:
    /// parameter sets travel with the next picture, one picture per packet.
    fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut units = Vec::new();
        let mut current = Vec::new();
        for nal in openh264::nal_units(stream) {
            current.extend_from_slice(nal);
            let start = if nal.starts_with(&[0, 0, 1]) { 3 } else { 4 };
            if matches!(nal.get(start).map(|h| h & 0x1f), Some(1 | 5)) {
                units.push(std::mem::take(&mut current));
            }
        }
        units
    }

    fn decode_all(stream: &[u8]) -> (usize, usize, Option<ColorImage>) {
        let mut decoder = FrameDecoder::new(false).expect("software decoder");
        let (mut frames, mut errors, mut last) = (0, 0, None);
        for unit in access_units(stream) {
            let (outputs, errs) = decoder.decode(&unit, true);
            errors += errs.len();
            for out in outputs {
                if let Decoded::Frame(img) = out {
                    frames += 1;
                    last = img.or(last);
                }
            }
        }
        (frames, errors, last)
    }

    #[test]
    fn decodes_low_latency_h264_into_color_images() {
        let Some(stream) = encode("590x1278", &[]) else { return };
        let shared = new_shared_state();
        let pipeline = VideoPipeline::start(SourceId::AirPlay, "test".into(), Arc::clone(&shared), RecorderHub::default());
        for unit in access_units(&stream) {
            pipeline.push(&unit);
            std::thread::sleep(Duration::from_millis(2));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while shared.lock().unwrap().streams[&SourceId::AirPlay].frames_decoded < 10 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let frame = shared_frame(&shared, &SourceId::AirPlay).expect("a decoded frame");
        assert_eq!((frame.width, frame.height), (590, 1278));
        assert_eq!(frame.image.pixels.len(), 590 * 1278);
        drop(pipeline);
        assert!(shared.lock().unwrap().streams.is_empty());
    }

    #[test]
    fn colour_conversion_matches_solid_colours() {
        let Some(stream) = encode("1280x720", &["-vf", "drawbox=x=0:y=0:w=640:h=720:color=red:t=fill,drawbox=x=640:y=0:w=640:h=720:color=white:t=fill"]) else {
            return;
        };
        let (_, errors, img) = decode_all(&stream);
        assert_eq!(errors, 0);
        let img = img.expect("decoded frame");
        let red = img.pixels[360 * 1280 + 320];
        let white = img.pixels[360 * 1280 + 960];
        assert!(red.r() > 230 && red.g() < 30 && red.b() < 30, "{:?}", red);
        assert!(white.r() > 240 && white.g() > 240 && white.b() > 240, "{:?}", white);
    }

    /// Replays a saved mirroring session, such as the `last-airplay.h264` that
    /// the app writes to its data folder:
    /// `BLK_H264_SAMPLE=path cargo test --release -- --ignored replays_saved_session`
    #[test]
    #[ignore]
    fn replays_saved_session() {
        let path = std::env::var("BLK_H264_SAMPLE").expect("set BLK_H264_SAMPLE to a raw H.264 file");
        let stream = std::fs::read(&path).expect("read sample");
        let units = access_units(&stream).len();
        let (frames, errors, _) = decode_all(&stream);
        eprintln!("{}: {} pictures, {} decoded, {} errors", path, units, frames, errors);
        assert_eq!(errors, 0);
        assert_eq!(frames, units);
    }
}
