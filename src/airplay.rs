use std::ffi::{c_char, c_double, c_float, c_int, c_uchar, c_uint, c_ushort, c_void, CStr, CString};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

use crate::audio::{airplay_db_to_linear, AirPlayAudioDecoder, AudioEngine};
use crate::config::{keyfile_path, ConnectionPolicy, KnownDevice, Settings};
use crate::recorder::{find_tool, RecorderHub};
use crate::state::{
    log_event, request_repaint, NowPlaying, PendingClient, SharedState, SourceId, VideoFrame,
};
use crate::video::VideoPipeline;

#[repr(C)]
struct ApServer {
    _private: [u8; 0],
}

#[repr(C)]
struct ApCallbacks {
    ctx: *mut c_void,
    log: Option<extern "C" fn(*mut c_void, c_int, *const c_char)>,
    connections: Option<extern "C" fn(*mut c_void, c_int)>,
    client_request: Option<extern "C" fn(*mut c_void, *const c_char, *const c_char, *const c_char) -> c_int>,
    pin: Option<extern "C" fn(*mut c_void, *const c_char)>,
    video_size: Option<extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int, c_int)>,
    video: Option<extern "C" fn(*mut c_void, *const c_uchar, c_int, c_int, u64)>,
    video_flush: Option<extern "C" fn(*mut c_void)>,
    mirror_running: Option<extern "C" fn(*mut c_void, c_int)>,
    audio_format: Option<extern "C" fn(*mut c_void, c_int, c_int, c_int)>,
    audio: Option<extern "C" fn(*mut c_void, c_int, *const c_uchar, c_int, u64, c_ushort)>,
    audio_flush: Option<extern "C" fn(*mut c_void)>,
    volume: Option<extern "C" fn(*mut c_void, c_float)>,
    metadata: Option<extern "C" fn(*mut c_void, *const c_uchar, c_int)>,
    coverart: Option<extern "C" fn(*mut c_void, *const c_uchar, c_int)>,
    progress: Option<extern "C" fn(*mut c_void, c_uint, c_uint, c_uint)>,
    session_reset: Option<extern "C" fn(*mut c_void, c_int)>,
    hls_play: Option<extern "C" fn(*mut c_void, *const c_char, c_float)>,
    hls_stop: Option<extern "C" fn(*mut c_void)>,
    hls_rate: Option<extern "C" fn(*mut c_void, c_float)>,
    hls_scrub: Option<extern "C" fn(*mut c_void, c_float)>,
    hls_info: Option<extern "C" fn(*mut c_void, *mut c_double, *mut c_double, *mut c_float)>,
}

#[repr(C)]
struct ApConfig {
    name: *const c_char,
    hw_addr: *const c_uchar,
    hw_addr_len: c_int,
    keyfile: *const c_char,
    width: c_int,
    height: c_int,
    fps: c_int,
    security_mode: c_int,
    password: *const c_char,
    hls: c_int,
    log_level: c_int,
}

extern "C" {
    fn ap_server_start(config: *const ApConfig, callbacks: *const ApCallbacks, error: *mut c_int) -> *mut ApServer;
    fn ap_server_port(server: *mut ApServer) -> c_ushort;
    fn ap_server_disconnect_all(server: *mut ApServer);
    fn ap_server_hls_finished(server: *mut ApServer);
    fn ap_server_stop(server: *mut ApServer);
}

struct HlsPlayer {
    child: Child,
    started: Instant,
    offset: f64,
    paused_at: Option<f64>,
}

struct Context {
    shared: SharedState,
    settings: Arc<Mutex<Settings>>,
    audio: Option<AudioEngine>,
    recorder: RecorderHub,
    video: Mutex<Option<VideoPipeline>>,
    audio_decoder: Mutex<Option<AirPlayAudioDecoder>>,
    hls: Mutex<Option<HlsPlayer>>,
    server: Mutex<usize>,
    client_label: Mutex<String>,
}

const SOURCE: SourceId = SourceId::AirPlay;

impl Context {
    fn ensure_video(&self) {
        let mut guard = self.video.lock().unwrap();
        if guard.is_none() {
            let title = self.client_label.lock().unwrap().clone();
            *guard = Some(VideoPipeline::start(
                SOURCE,
                title,
                Arc::clone(&self.shared),
                self.recorder.clone(),
            ));
        }
    }

    fn stop_video(&self) {
        let pipeline = self.video.lock().unwrap().take();
        drop(pipeline);
    }

    fn stop_hls(&self) {
        if let Some(mut p) = self.hls.lock().unwrap().take() {
            let _ = p.child.kill();
            let _ = p.child.wait();
        }
        if let Ok(mut s) = self.shared.lock() {
            s.airplay.hls_url = None;
        }
    }
}

fn ctx<'a>(raw: *mut c_void) -> &'a Context {
    unsafe { &*(raw as *const Context) }
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

extern "C" fn cb_log(raw: *mut c_void, level: c_int, msg: *const c_char) {
    let c = ctx(raw);
    let text = cstr(msg);
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if level <= 4 {
        log_event(&c.shared, format!("AirPlay: {}", text));
    } else {
        tracing::debug!("airplay: {}", text);
    }
}

extern "C" fn cb_connections(raw: *mut c_void, open: c_int) {
    let c = ctx(raw);
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.connections = open;
        if open == 0 {
            s.airplay.client_name = None;
            s.airplay.client_model = None;
            s.airplay.client_id = None;
            s.airplay.pin = None;
            s.airplay.mirroring = false;
            s.airplay.audio_format = None;
            s.airplay.now_playing = NowPlaying::default();
        }
    }
    if open == 0 {
        c.stop_video();
        if let Some(a) = &c.audio {
            a.remove(&SOURCE);
        }
        *c.audio_decoder.lock().unwrap() = None;
    }
    request_repaint();
}

extern "C" fn cb_client_request(
    raw: *mut c_void,
    device_id: *const c_char,
    model: *const c_char,
    name: *const c_char,
) -> c_int {
    let c = ctx(raw);
    let device_id = cstr(device_id);
    let model = cstr(model);
    let name = cstr(name);
    let label = if name.is_empty() { model.clone() } else { name.clone() };
    *c.client_label.lock().unwrap() = label.clone();
    if let Some(v) = c.video.lock().unwrap().as_ref() {
        v.set_title(&label);
    }

    let (policy, decision) = {
        let s = c.settings.lock().unwrap();
        (s.connection_policy, s.device_decision(&device_id))
    };
    let admit = match (policy, decision) {
        (_, Some(false)) => false,
        (ConnectionPolicy::AllowAll, _) => true,
        (_, Some(true)) => true,
        (ConnectionPolicy::AllowListOnly, None) => false,
        (ConnectionPolicy::AskFirst, None) => ask_user(c, &device_id, &name, &model),
    };

    if admit {
        if let Ok(mut s) = c.shared.lock() {
            s.airplay.client_name = Some(label.clone());
            s.airplay.client_model = Some(model.clone());
            s.airplay.client_id = Some(device_id.clone());
        }
        log_event(&c.shared, format!("{} ({}) connected", label, model));
    } else {
        log_event(&c.shared, format!("Refused connection from {} ({})", label, model));
    }
    if c.settings.lock().unwrap().device_decision(&device_id).is_none() && !device_id.is_empty() {
        let mut s = c.settings.lock().unwrap();
        if policy != ConnectionPolicy::AllowListOnly || admit {
            s.remember_device(KnownDevice {
                device_id,
                name,
                model,
                allowed: admit,
            });
            let _ = s.save();
        }
    }
    admit as c_int
}

fn ask_user(c: &Context, device_id: &str, name: &str, model: &str) -> bool {
    let decision = Arc::new((Mutex::new(None::<bool>), Condvar::new()));
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.pending_client = Some(PendingClient {
            device_id: device_id.to_string(),
            name: name.to_string(),
            model: model.to_string(),
            decision: Arc::clone(&decision),
        });
    }
    request_repaint();
    let (lock, cvar) = &*decision;
    let guard = lock.lock().unwrap();
    let (guard, _) = cvar
        .wait_timeout_while(guard, Duration::from_secs(30), |d| d.is_none())
        .unwrap();
    let answer = guard.unwrap_or(false);
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.pending_client = None;
    }
    answer
}

extern "C" fn cb_pin(raw: *mut c_void, pin: *const c_char) {
    let c = ctx(raw);
    let pin = cstr(pin);
    log_event(&c.shared, format!("Enter code {} on your device", pin));
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.pin = Some(pin);
    }
    request_repaint();
}

extern "C" fn cb_video_size(raw: *mut c_void, is_h265: c_int, ws: c_int, hs: c_int, w: c_int, h: c_int) {
    let c = ctx(raw);
    if is_h265 != 0 {
        log_event(&c.shared, "Sender chose H.265, which this receiver does not decode");
    }
    tracing::info!(ws, hs, w, h, "mirroring geometry");
    c.ensure_video();
}

extern "C" fn cb_video(raw: *mut c_void, data: *const c_uchar, len: c_int, is_h265: c_int, _ntp: u64) {
    if data.is_null() || len <= 0 || is_h265 != 0 {
        return;
    }
    let c = ctx(raw);
    let bytes = unsafe { std::slice::from_raw_parts(data, len as usize) };
    c.ensure_video();
    if let Some(v) = c.video.lock().unwrap().as_ref() {
        v.push(bytes);
    }
}

extern "C" fn cb_video_flush(raw: *mut c_void) {
    let c = ctx(raw);
    if let Some(v) = c.video.lock().unwrap().as_ref() {
        v.reset();
    }
}

extern "C" fn cb_mirror_running(raw: *mut c_void, running: c_int) {
    let c = ctx(raw);
    let running = running != 0;
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.mirroring = running;
    }
    if running {
        c.ensure_video();
        log_event(&c.shared, "Screen mirroring started");
    } else {
        c.stop_video();
        log_event(&c.shared, "Screen mirroring stopped");
    }
}

extern "C" fn cb_audio_format(raw: *mut c_void, ct: c_int, spf: c_int, using_screen: c_int) {
    let c = ctx(raw);
    let ct = ct as u8;
    tracing::info!(ct, spf, using_screen, "audio format");
    match AirPlayAudioDecoder::new(ct) {
        Ok(dec) => {
            *c.audio_decoder.lock().unwrap() = Some(dec);
            if let Ok(mut s) = c.shared.lock() {
                s.airplay.audio_format = Some(AirPlayAudioDecoder::label(ct).to_string());
            }
        }
        Err(err) => log_event(&c.shared, format!("Audio: {}", err)),
    }
}

extern "C" fn cb_audio(raw: *mut c_void, ct: c_int, data: *const c_uchar, len: c_int, _ntp: u64, _seq: c_ushort) {
    if data.is_null() || len <= 0 {
        return;
    }
    let c = ctx(raw);
    let Some(engine) = &c.audio else { return };
    if !c.settings.lock().map(|s| s.audio_enabled).unwrap_or(true) {
        return;
    }
    let packet = unsafe { std::slice::from_raw_parts(data, len as usize) };
    let mut guard = c.audio_decoder.lock().unwrap();
    if guard.as_ref().map(|d| d.ct as c_int != ct).unwrap_or(true) {
        *guard = AirPlayAudioDecoder::new(ct as u8).ok();
    }
    if let Some(dec) = guard.as_mut() {
        if let Some(pcm) = dec.decode(packet) {
            engine.push_interleaved_i16(&SOURCE, pcm, 44_100, 2);
        }
    }
}

extern "C" fn cb_audio_flush(raw: *mut c_void) {
    let c = ctx(raw);
    if let Some(a) = &c.audio {
        a.flush(&SOURCE);
    }
}

extern "C" fn cb_volume(raw: *mut c_void, db: c_float) {
    let c = ctx(raw);
    if let Some(a) = &c.audio {
        a.set_source_volume(&SOURCE, airplay_db_to_linear(db));
    }
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.volume_db = Some(db);
    }
    request_repaint();
}

pub fn parse_dmap_now_playing(buf: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    fn walk(buf: &[u8], out: &mut (Option<String>, Option<String>, Option<String>)) {
        let mut pos = 0;
        while pos + 8 <= buf.len() {
            let tag = &buf[pos..pos + 4];
            let len = u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize;
            let start = pos + 8;
            let end = start.saturating_add(len);
            if end > buf.len() {
                break;
            }
            let value = &buf[start..end];
            let text = || Some(String::from_utf8_lossy(value).into_owned()).filter(|s| !s.is_empty());
            match tag {
                b"mlit" => walk(value, out),
                b"minm" => out.0 = text(),
                b"asar" => out.1 = text(),
                b"asal" => out.2 = text(),
                _ => {}
            }
            pos = end;
        }
    }
    let mut out = (None, None, None);
    walk(buf, &mut out);
    out
}

extern "C" fn cb_metadata(raw: *mut c_void, data: *const c_uchar, len: c_int) {
    let c = ctx(raw);
    let buf = unsafe { std::slice::from_raw_parts(data, len as usize) };
    let (title, artist, album) = parse_dmap_now_playing(buf);
    if let Ok(mut s) = c.shared.lock() {
        let np = &mut s.airplay.now_playing;
        np.title = title;
        np.artist = artist;
        np.album = album;
    }
    request_repaint();
}

extern "C" fn cb_coverart(raw: *mut c_void, data: *const c_uchar, len: c_int) {
    let c = ctx(raw);
    let cover = if data.is_null() || len <= 0 {
        None
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(data, len as usize) };
        image::load_from_memory(bytes).ok().map(|img| {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            VideoFrame {
                width: w as usize,
                height: h as usize,
                image: Arc::new(eframe::egui::ColorImage::from_rgba_unmultiplied(
                    [w as usize, h as usize],
                    rgba.as_raw(),
                )),
                version: Instant::now().elapsed().as_nanos() as u64 ^ len as u64,
            }
        })
    };
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.now_playing.cover = cover;
    }
    request_repaint();
}

extern "C" fn cb_progress(raw: *mut c_void, start: c_uint, curr: c_uint, end: c_uint) {
    let c = ctx(raw);
    let rate = 44_100.0;
    let elapsed = curr.wrapping_sub(start) as f64 / rate;
    let total = end.wrapping_sub(start) as f64 / rate;
    if let Ok(mut s) = c.shared.lock() {
        s.airplay.now_playing.progress = Some((elapsed, total));
        s.airplay.now_playing.progress_at = Some(Instant::now());
    }
    request_repaint();
}

extern "C" fn cb_session_reset(raw: *mut c_void, kind: c_int) {
    let c = ctx(raw);
    match kind {
        101 => log_event(&c.shared, "Lost the connection to the sender (network problem?)"),
        102 => log_event(&c.shared, "The sender tried an unsupported video stream"),
        _ => tracing::debug!(kind, "airplay session reset"),
    }
    if kind >= 100 || kind == 1 {
        c.stop_video();
        c.stop_hls();
    }
}

extern "C" fn cb_hls_play(raw: *mut c_void, location: *const c_char, start: c_float) {
    let c = ctx(raw);
    let url = cstr(location);
    c.stop_hls();
    let Some(ffplay) = find_tool("ffplay") else {
        log_event(&c.shared, "AirPlay video needs ffplay; install it with `brew install ffmpeg`");
        return;
    };
    let mut cmd = Command::new(ffplay);
    cmd.args(["-hide_banner", "-loglevel", "error", "-autoexit", "-window_title", "AirPlay video"]);
    if start > 0.0 {
        cmd.args(["-ss", &format!("{:.3}", start)]);
    }
    cmd.arg(&url).stdout(Stdio::null()).stderr(Stdio::null());
    match cmd.spawn() {
        Ok(child) => {
            *c.hls.lock().unwrap() = Some(HlsPlayer {
                child,
                started: Instant::now(),
                offset: start as f64,
                paused_at: None,
            });
            if let Ok(mut s) = c.shared.lock() {
                s.airplay.hls_url = Some(url.clone());
            }
            log_event(&c.shared, format!("Playing AirPlay video {}", url));
        }
        Err(err) => log_event(&c.shared, format!("Could not start ffplay: {}", err)),
    }
}

extern "C" fn cb_hls_stop(raw: *mut c_void) {
    ctx(raw).stop_hls();
}

extern "C" fn cb_hls_rate(raw: *mut c_void, rate: c_float) {
    let c = ctx(raw);
    let mut guard = c.hls.lock().unwrap();
    if let Some(p) = guard.as_mut() {
        if rate == 0.0 && p.paused_at.is_none() {
            p.paused_at = Some(p.offset + p.started.elapsed().as_secs_f64());
        } else if rate > 0.0 {
            if let Some(pos) = p.paused_at.take() {
                p.offset = pos;
                p.started = Instant::now();
            }
        }
    }
}

extern "C" fn cb_hls_scrub(raw: *mut c_void, position: c_float) {
    let c = ctx(raw);
    let url = c.shared.lock().ok().and_then(|s| s.airplay.hls_url.clone());
    if let Some(url) = url {
        let loc = CString::new(url).unwrap_or_default();
        cb_hls_play(raw, loc.as_ptr(), position);
    }
}

extern "C" fn cb_hls_info(raw: *mut c_void, duration: *mut c_double, position: *mut c_double, rate: *mut c_float) {
    let c = ctx(raw);
    let mut guard = c.hls.lock().unwrap();
    let (pos, r, finished) = match guard.as_mut() {
        Some(p) => {
            let finished = matches!(p.child.try_wait(), Ok(Some(_)));
            match p.paused_at {
                Some(pos) => (pos, 0.0, finished),
                None => (p.offset + p.started.elapsed().as_secs_f64(), 1.0, finished),
            }
        }
        None => (0.0, 0.0, false),
    };
    unsafe {
        *duration = 0.0;
        *position = pos;
        *rate = r;
    }
    if finished {
        guard.take();
        drop(guard);
        let server = *c.server.lock().unwrap();
        if server != 0 {
            unsafe { ap_server_hls_finished(server as *mut ApServer) };
        }
    }
}

pub struct AirPlayServer {
    raw: *mut ApServer,
    context: *mut Context,
}

unsafe impl Send for AirPlayServer {}

impl AirPlayServer {
    pub fn start(
        settings: Arc<Mutex<Settings>>,
        shared: SharedState,
        audio: Option<AudioEngine>,
        recorder: RecorderHub,
        hw_addr: [u8; 6],
    ) -> Result<Self> {
        let s = settings.lock().unwrap().clone();
        let context = Box::into_raw(Box::new(Context {
            shared: Arc::clone(&shared),
            settings: Arc::clone(&settings),
            audio,
            recorder,
            video: Mutex::new(None),
            audio_decoder: Mutex::new(None),
            hls: Mutex::new(None),
            server: Mutex::new(0),
            client_label: Mutex::new("AirPlay".to_string()),
        }));
        let callbacks = ApCallbacks {
            ctx: context as *mut c_void,
            log: Some(cb_log),
            connections: Some(cb_connections),
            client_request: Some(cb_client_request),
            pin: Some(cb_pin),
            video_size: Some(cb_video_size),
            video: Some(cb_video),
            video_flush: Some(cb_video_flush),
            mirror_running: Some(cb_mirror_running),
            audio_format: Some(cb_audio_format),
            audio: Some(cb_audio),
            audio_flush: Some(cb_audio_flush),
            volume: Some(cb_volume),
            metadata: Some(cb_metadata),
            coverart: Some(cb_coverart),
            progress: Some(cb_progress),
            session_reset: Some(cb_session_reset),
            hls_play: Some(cb_hls_play),
            hls_stop: Some(cb_hls_stop),
            hls_rate: Some(cb_hls_rate),
            hls_scrub: Some(cb_hls_scrub),
            hls_info: Some(cb_hls_info),
        };
        let name = CString::new(s.name.replace('\0', ""))?;
        let keyfile = CString::new(keyfile_path().to_string_lossy().into_owned())?;
        let password = CString::new(s.password.replace('\0', ""))?;
        let config = ApConfig {
            name: name.as_ptr(),
            hw_addr: hw_addr.as_ptr(),
            hw_addr_len: hw_addr.len() as c_int,
            keyfile: keyfile.as_ptr(),
            width: s.width as c_int,
            height: s.height as c_int,
            fps: s.fps as c_int,
            security_mode: s.security.bridge_value(),
            password: password.as_ptr(),
            hls: s.airplay_video_enabled as c_int,
            log_level: if std::env::var_os("AIRPLAY_DEBUG").is_some() { 7 } else { 4 },
        };
        let mut error: c_int = 0;
        let raw = unsafe { ap_server_start(&config, &callbacks, &mut error) };
        if raw.is_null() {
            drop(unsafe { Box::from_raw(context) });
            return Err(anyhow!(start_error_text(error)));
        }
        unsafe { (*context).server.lock().unwrap().clone_from(&(raw as usize)) };
        let port = unsafe { ap_server_port(raw) };
        if let Ok(mut st) = shared.lock() {
            st.airplay.running = true;
            st.airplay.port = port;
            st.airplay.error = None;
        }
        log_event(
            &shared,
            format!("AirPlay receiver \"{}\" is visible on the network (port {})", s.name, port),
        );
        Ok(Self { raw, context })
    }

    pub fn disconnect_all(&self) {
        unsafe { ap_server_disconnect_all(self.raw) };
    }
}

impl Drop for AirPlayServer {
    fn drop(&mut self) {
        let context = unsafe { &*self.context };
        context.stop_hls();
        *context.server.lock().unwrap() = 0;
        unsafe { ap_server_stop(self.raw) };
        let context = unsafe { Box::from_raw(self.context) };
        context.stop_video();
        if let Some(a) = &context.audio {
            a.remove(&SOURCE);
        }
        if let Ok(mut s) = context.shared.lock() {
            s.airplay = Default::default();
        }
        log_event(&context.shared, "AirPlay receiver stopped");
    }
}

fn start_error_text(code: c_int) -> String {
    match code {
        10..=19 => format!(
            "Bonjour (mDNS) registration failed (code {}). On Linux install avahi-daemon and libavahi-compat-libdnssd.",
            code - 10
        ),
        3 => "Could not create or read the pairing key file".to_string(),
        4 => "Could not open a network port for AirPlay".to_string(),
        5 => "Could not advertise the receiver with Bonjour".to_string(),
        other => format!("AirPlay receiver failed to start (code {})", other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(tag: &[u8; 4], value: &[u8]) -> Vec<u8> {
        let mut v = tag.to_vec();
        v.extend_from_slice(&(value.len() as u32).to_be_bytes());
        v.extend_from_slice(value);
        v
    }

    #[test]
    fn parses_dmap_listing_item() {
        let mut inner = atom(b"minm", b"Song");
        inner.extend(atom(b"asar", b"Artist"));
        inner.extend(atom(b"asal", b"Album"));
        inner.extend(atom(b"astm", &[0, 0, 1, 0]));
        let buf = atom(b"mlit", &inner);
        let (t, a, al) = parse_dmap_now_playing(&buf);
        assert_eq!(t.as_deref(), Some("Song"));
        assert_eq!(a.as_deref(), Some("Artist"));
        assert_eq!(al.as_deref(), Some("Album"));
    }

    #[test]
    fn truncated_dmap_is_ignored() {
        let mut buf = atom(b"minm", b"Song");
        buf.truncate(10);
        assert_eq!(parse_dmap_now_playing(&buf), (None, None, None));
    }
}
