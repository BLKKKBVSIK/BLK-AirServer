use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const MAX_LOG_LINES: usize = 400;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceId {
    AirPlay,
    Android(String),
}

impl SourceId {
    pub fn key(&self) -> String {
        match self {
            SourceId::AirPlay => "airplay".to_string(),
            SourceId::Android(serial) => format!("android-{}", serial),
        }
    }
}

#[derive(Clone)]
pub struct VideoFrame {
    pub width: usize,
    pub height: usize,
    pub image: Arc<eframe::egui::ColorImage>,
    pub version: u64,
}

#[derive(Clone)]
pub struct StreamInfo {
    pub title: String,
    pub frame: Option<VideoFrame>,
    pub last_frame: Option<Instant>,
    pub frames_decoded: u64,
    pub decode_errors: u64,
    pub fps: f32,
    pub decode_ms: f32,
    pub backlog: usize,
}

#[derive(Clone, Default)]
pub struct NowPlaying {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub cover: Option<VideoFrame>,
    pub progress: Option<(f64, f64)>,
    pub progress_at: Option<Instant>,
}

#[derive(Clone)]
pub struct PendingClient {
    pub device_id: String,
    pub name: String,
    pub model: String,
    pub decision: Arc<(Mutex<Option<bool>>, std::sync::Condvar)>,
}

#[derive(Clone, Default)]
pub struct AirPlayStatus {
    pub running: bool,
    pub port: u16,
    pub error: Option<String>,
    pub connections: i32,
    pub client_name: Option<String>,
    pub client_model: Option<String>,
    pub client_id: Option<String>,
    pub pin: Option<String>,
    pub mirroring: bool,
    pub audio_format: Option<String>,
    pub volume_db: Option<f32>,
    pub now_playing: NowPlaying,
    pub hls_url: Option<String>,
    pub pending_client: Option<PendingClient>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
}

#[derive(Clone, Default)]
pub struct AndroidStatus {
    pub adb_path: Option<String>,
    pub server_path: Option<String>,
    pub server_version: Option<String>,
    pub devices: Vec<AdbDevice>,
    pub connected: Vec<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct AppState {
    pub logs: VecDeque<String>,
    pub airplay: AirPlayStatus,
    pub android: AndroidStatus,
    pub streams: BTreeMap<SourceId, StreamInfo>,
    /// Set when a firewall would stop phones from connecting.
    pub firewall: Option<crate::firewall::FirewallWarning>,
}

impl AppState {
    pub fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        let now = chrono_like_timestamp();
        self.logs.push_back(format!("{} {}", now, msg.into()));
    }
}

fn chrono_like_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 86_400;
    format!("[{:02}:{:02}:{:02}]", s / 3600, (s / 60) % 60, s % 60)
}

pub type SharedState = Arc<Mutex<AppState>>;

pub fn new_shared_state() -> SharedState {
    Arc::new(Mutex::new(AppState::default()))
}

pub fn log_event(state: &SharedState, msg: impl Into<String>) {
    let text = msg.into();
    tracing::info!("{}", text);
    if let Ok(mut guard) = state.lock() {
        guard.push_log(text);
    }
    request_repaint();
}

static REPAINT: OnceLock<eframe::egui::Context> = OnceLock::new();

pub fn set_repaint_context(ctx: eframe::egui::Context) {
    let _ = REPAINT.set(ctx);
}

pub fn request_repaint() {
    if let Some(ctx) = REPAINT.get() {
        ctx.request_repaint();
    }
}
