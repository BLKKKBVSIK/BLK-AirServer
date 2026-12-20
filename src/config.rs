use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
pub enum SecurityMode {
    None,
    OnscreenCode,
    Password,
    OnscreenCodeEveryTime,
}

impl SecurityMode {
    pub fn label(self) -> &'static str {
        match self {
            SecurityMode::None => "No protection",
            SecurityMode::OnscreenCode => "Onscreen code (first connection)",
            SecurityMode::Password => "Password",
            SecurityMode::OnscreenCodeEveryTime => "Onscreen code (every connection)",
        }
    }

    pub fn bridge_value(self) -> i32 {
        match self {
            SecurityMode::None => 0,
            SecurityMode::OnscreenCode => 1,
            SecurityMode::Password => 2,
            SecurityMode::OnscreenCodeEveryTime => 3,
        }
    }

    pub const ALL: [SecurityMode; 4] = [
        SecurityMode::None,
        SecurityMode::OnscreenCode,
        SecurityMode::Password,
        SecurityMode::OnscreenCodeEveryTime,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionPolicy {
    AllowAll,
    AskFirst,
    AllowListOnly,
}

impl ConnectionPolicy {
    pub fn label(self) -> &'static str {
        match self {
            ConnectionPolicy::AllowAll => "Allow every device",
            ConnectionPolicy::AskFirst => "Ask before a new device connects",
            ConnectionPolicy::AllowListOnly => "Only allowed devices",
        }
    }

    pub const ALL: [ConnectionPolicy; 3] = [
        ConnectionPolicy::AllowAll,
        ConnectionPolicy::AskFirst,
        ConnectionPolicy::AllowListOnly,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownDevice {
    pub device_id: String,
    pub name: String,
    pub model: String,
    pub allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default)]
    pub settings_version: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub security: SecurityMode,
    pub password: String,
    pub connection_policy: ConnectionPolicy,
    pub known_devices: Vec<KnownDevice>,
    pub airplay_enabled: bool,
    pub airplay_video_enabled: bool,
    pub audio_enabled: bool,
    pub master_volume: f32,
    pub android_audio: bool,
    pub android_max_size: u32,
    pub android_bit_rate_mbps: u32,
    pub recordings_dir: PathBuf,
    pub screenshots_dir: PathBuf,
    pub show_device_name_overlay: bool,
    pub fullscreen_on_connect: bool,
    pub keep_last_frame: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let movies = dirs::video_dir().unwrap_or_else(|| home().join("Movies"));
        let pictures = dirs::picture_dir().unwrap_or_else(|| home().join("Pictures"));
        Self {
            settings_version: CURRENT_SETTINGS_VERSION,
            name: default_receiver_name(),
            width: 2560,
            height: 1440,
            fps: 60,
            security: SecurityMode::None,
            password: String::new(),
            connection_policy: ConnectionPolicy::AllowAll,
            known_devices: Vec::new(),
            airplay_enabled: true,
            airplay_video_enabled: false,
            audio_enabled: true,
            master_volume: 1.0,
            android_audio: true,
            android_max_size: 1920,
            android_bit_rate_mbps: 8,
            recordings_dir: movies,
            screenshots_dir: pictures,
            show_device_name_overlay: true,
            fullscreen_on_connect: false,
            keep_last_frame: false,
        }
    }
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn default_receiver_name() -> String {
    let host = std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "Mac".to_string());
    format!("{} Receiver", host)
}

const CURRENT_SETTINGS_VERSION: u32 = 2;

pub fn data_dir() -> PathBuf {
    let base = dirs::data_dir().unwrap_or_else(|| home().join(".local/share"));
    let dir = base.join("blk-airserver");
    let previous = base.join("airserver-clone");
    if !dir.exists() && previous.is_dir() {
        let _ = std::fs::rename(&previous, &dir);
    }
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn keyfile_path() -> PathBuf {
    data_dir().join("airplay-ed25519.pem")
}

impl Settings {
    pub fn load() -> Self {
        let mut settings: Settings = std::fs::read(settings_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if settings.migrate() {
            let _ = settings.save();
        }
        settings
    }

    fn migrate(&mut self) -> bool {
        if self.settings_version >= CURRENT_SETTINGS_VERSION {
            return false;
        }
        if (self.width, self.height) == (1920, 1080) {
            self.width = 2560;
            self.height = 1440;
        }
        self.settings_version = CURRENT_SETTINGS_VERSION;
        true
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = settings_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn device_decision(&self, device_id: &str) -> Option<bool> {
        self.known_devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| d.allowed)
    }

    pub fn remember_device(&mut self, device: KnownDevice) {
        if let Some(existing) = self
            .known_devices
            .iter_mut()
            .find(|d| d.device_id == device.device_id)
        {
            *existing = device;
        } else {
            self.known_devices.push(device);
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "blk-airserver",
    about = "Receive iPhone/iPad/Mac AirPlay and Android screens on this computer"
)]
pub struct CliArgs {
    #[arg(long)]
    pub name: Option<String>,

    #[arg(long)]
    pub width: Option<u32>,

    #[arg(long)]
    pub height: Option<u32>,

    #[arg(long)]
    pub fps: Option<u32>,

    #[arg(long, value_enum)]
    pub security: Option<SecurityMode>,

    #[arg(long)]
    pub password: Option<String>,

    #[arg(long, default_value_t = false)]
    pub no_audio: bool,

    #[arg(long, default_value_t = false)]
    pub headless: bool,
}

impl CliArgs {
    pub fn apply(&self, settings: &mut Settings) {
        if let Some(name) = &self.name {
            settings.name = name.clone();
        }
        if let Some(w) = self.width {
            settings.width = w;
        }
        if let Some(h) = self.height {
            settings.height = h;
        }
        if let Some(fps) = self.fps {
            settings.fps = fps;
        }
        if let Some(mode) = self.security {
            settings.security = mode;
        }
        if let Some(pw) = &self.password {
            settings.password = pw.clone();
        }
        if self.no_audio {
            settings.audio_enabled = false;
        }
    }
}

pub fn hardware_address() -> [u8; 6] {
    if let Ok(Some(addr)) = mac_address::get_mac_address() {
        return addr.bytes();
    }
    let path = data_dir().join("device-id");
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() == 6 {
            let mut out = [0u8; 6];
            out.copy_from_slice(&bytes);
            return out;
        }
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut out = [0u8; 6];
    for (i, b) in out.iter_mut().enumerate() {
        *b = (seed >> (i * 8)) as u8;
    }
    out[0] = (out[0] | 0x02) & 0xFE;
    let _ = std::fs::write(path, out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_file_upgrades_display_size_once() {
        let mut old: Settings = serde_json::from_str(r#"{"name":"X","width":1920,"height":1080}"#).unwrap();
        assert_eq!(old.settings_version, 0);
        assert!(old.migrate());
        assert_eq!((old.width, old.height), (2560, 1440));
        assert!(!old.migrate());

        let mut custom: Settings = serde_json::from_str(r#"{"width":1280,"height":720}"#).unwrap();
        assert!(custom.migrate());
        assert_eq!((custom.width, custom.height), (1280, 720));
    }
}
