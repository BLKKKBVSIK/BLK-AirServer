use std::io::Read;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use crate::audio::AudioEngine;
use crate::recorder::{find_tool, RecorderHub};
use crate::state::{log_event, request_repaint, AdbDevice, SharedState, SourceId};
use crate::video::VideoPipeline;

const DEVICE_SERVER_PATH: &str = "/data/local/tmp/scrcpy-server.jar";
const CODEC_H264: u32 = 0x6832_3634;
const CODEC_RAW: u32 = 0x0072_6177;
const FLAG_CONFIG: u64 = 1 << 63;

#[derive(Clone, Debug)]
pub struct ScrcpyServer {
    pub path: PathBuf,
    pub version: String,
}

pub fn adb_path() -> Option<String> {
    find_tool("adb").or_else(|| {
        let home = dirs::home_dir()?;
        let candidates = [
            home.join("Library/Android/sdk/platform-tools/adb"),
            home.join("Android/Sdk/platform-tools/adb"),
        ];
        candidates
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    })
}

fn version_from_path(path: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(path).ok()?;
    let parts: Vec<String> = resolved
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let idx = parts.iter().position(|p| p == "scrcpy")?;
    let candidate = parts.get(idx + 1)?;
    candidate
        .chars()
        .next()
        .filter(|c| c.is_ascii_digit())
        .map(|_| candidate.split('_').next().unwrap_or(candidate).to_string())
}

fn version_from_cli() -> Option<String> {
    let scrcpy = find_tool("scrcpy")?;
    let out = Command::new(scrcpy).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?;
    first.split_whitespace().nth(1).map(|s| s.to_string())
}

pub fn find_scrcpy_server() -> Option<ScrcpyServer> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("SCRCPY_SERVER_PATH") {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(crate::config::data_dir().join("scrcpy-server"));
    for prefix in ["/opt/homebrew", "/usr/local", "/usr"] {
        candidates.push(Path::new(prefix).join("share/scrcpy/scrcpy-server"));
    }
    let path = candidates.into_iter().find(|p| p.is_file())?;
    let version = std::env::var("SCRCPY_SERVER_VERSION")
        .ok()
        .or_else(|| version_from_path(&path))
        .or_else(version_from_cli)?;
    Some(ScrcpyServer { path, version })
}

fn adb(adb: &str, serial: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(adb);
    if let Some(s) = serial {
        cmd.args(["-s", s]);
    }
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run adb {}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("adb {} failed: {}{}", args.join(" "), stdout.trim(), stderr.trim());
    }
    Ok(stdout)
}

pub fn parse_adb_devices(text: &str) -> Vec<AdbDevice> {
    text.lines()
        .skip_while(|l| !l.starts_with("List of devices"))
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?.to_string();
            let state = parts.next()?.to_string();
            let model = parts
                .find_map(|p| p.strip_prefix("model:"))
                .map(|m| m.replace('_', " "))
                .unwrap_or_else(|| serial.clone());
            Some(AdbDevice { serial, state, model })
        })
        .collect()
}

pub fn list_devices(adb_bin: &str) -> Result<Vec<AdbDevice>> {
    Ok(parse_adb_devices(&adb(adb_bin, None, &["devices", "-l"])?))
}

pub fn connect_wifi(adb_bin: &str, address: &str) -> Result<String> {
    let addr = if address.contains(':') {
        address.to_string()
    } else {
        format!("{}:5555", address)
    };
    let out = adb(adb_bin, None, &["connect", &addr])?;
    if out.contains("cannot") || out.contains("failed") {
        bail!("{}", out.trim());
    }
    Ok(out.trim().to_string())
}

pub fn enable_wifi_debugging(adb_bin: &str, serial: &str) -> Result<String> {
    let route = adb(adb_bin, Some(serial), &["shell", "ip", "route"]).unwrap_or_default();
    let ip = route
        .split_whitespace()
        .skip_while(|w| *w != "src")
        .nth(1)
        .map(|s| s.to_string());
    adb(adb_bin, Some(serial), &["tcpip", "5555"])?;
    ip.map(|ip| format!("{}:5555", ip))
        .ok_or_else(|| anyhow!("Wi-Fi debugging enabled, but the phone's IP address could not be read"))
}

pub struct AndroidOptions {
    pub audio: bool,
    pub max_size: u32,
    pub bit_rate_mbps: u32,
}

pub struct AndroidSession {
    pub serial: String,
    adb: String,
    forward_port: u16,
    server: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    sockets: Vec<TcpStream>,
    threads: Vec<JoinHandle<()>>,
    audio: Option<AudioEngine>,
    shared: SharedState,
}

fn read_exact_or_stop(stream: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Relaxed) {
            bail!("stopped");
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => bail!("device closed the stream"),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn read_packet(stream: &mut TcpStream, stop: &AtomicBool) -> Result<(u64, Vec<u8>)> {
    let mut header = [0u8; 12];
    read_exact_or_stop(stream, &mut header, stop)?;
    let pts_flags = u64::from_be_bytes(header[0..8].try_into().unwrap());
    let len = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
    if len > 32 * 1024 * 1024 {
        bail!("invalid packet size {}", len);
    }
    let mut payload = vec![0u8; len];
    read_exact_or_stop(stream, &mut payload, stop)?;
    Ok((pts_flags, payload))
}

fn connect_tunnel(port: u16, expect_dummy: bool, server: &Arc<Mutex<Option<Child>>>) -> Result<TcpStream> {
    for _ in 0..100 {
        if let Some(child) = server.lock().unwrap().as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                bail!("the Android screen server exited early ({})", status);
            }
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            if !expect_dummy {
                return Ok(stream);
            }
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut byte = [0u8; 1];
            if stream.read_exact(&mut byte).is_ok() {
                return Ok(stream);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("timed out waiting for the Android screen server")
}

fn random_scid() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32).rotate_left(13))
        .unwrap_or(0x1234_5678);
    (nanos ^ std::process::id().rotate_left(7)) & 0x7FFF_FFFF
}

impl AndroidSession {
    pub fn start(
        serial: &str,
        model: &str,
        options: AndroidOptions,
        shared: SharedState,
        audio: Option<AudioEngine>,
        recorder: RecorderHub,
    ) -> Result<Self> {
        let adb_bin = adb_path().ok_or_else(|| {
            anyhow!("adb was not found. Install Android platform tools with `brew install android-platform-tools`.")
        })?;
        let server = find_scrcpy_server().ok_or_else(|| {
            anyhow!("The Android screen server was not found. Install it with `brew install scrcpy`.")
        })?;
        log_event(&shared, format!("Android: preparing {} (scrcpy server {})", model, server.version));

        adb(&adb_bin, Some(serial), &["push", &server.path.to_string_lossy(), DEVICE_SERVER_PATH])
            .context("could not copy the screen server to the phone")?;

        let scid = random_scid();
        let socket_name = format!("localabstract:scrcpy_{:08x}", scid);
        let port_text = adb(&adb_bin, Some(serial), &["forward", "tcp:0", &socket_name])?;
        let forward_port: u16 = port_text
            .trim()
            .parse()
            .map_err(|_| anyhow!("unexpected adb forward output: {}", port_text.trim()))?;

        let audio_wanted = options.audio && audio.is_some();
        let server_args = vec![
            format!("CLASSPATH={}", DEVICE_SERVER_PATH),
            "app_process".into(),
            "/".into(),
            "com.genymobile.scrcpy.Server".into(),
            server.version.clone(),
            format!("scid={:08x}", scid),
            "log_level=info".into(),
            "tunnel_forward=true".into(),
            "control=false".into(),
            format!("audio={}", audio_wanted),
            "audio_codec=raw".into(),
            "video_codec=h264".into(),
            format!("max_size={}", options.max_size),
            format!("video_bit_rate={}", options.bit_rate_mbps.max(1) * 1_000_000),
            "send_device_meta=true".into(),
            "send_dummy_byte=true".into(),
            "send_codec_meta=true".into(),
            "send_frame_meta=true".into(),
            "cleanup=true".into(),
            "stay_awake=true".into(),
        ];
        let mut cmd = Command::new(&adb_bin);
        cmd.args(["-s", serial, "shell"])
            .args(&server_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().context("could not start the screen server on the phone")?;
        let server_child = Arc::new(Mutex::new(Some(child)));

        let cleanup_forward = |adb_bin: &str| {
            let _ = adb(adb_bin, Some(serial), &["forward", "--remove", &format!("tcp:{}", forward_port)]);
        };

        let mut video_sock = match connect_tunnel(forward_port, true, &server_child) {
            Ok(s) => s,
            Err(e) => {
                if let Some(mut c) = server_child.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                cleanup_forward(&adb_bin);
                return Err(e);
            }
        };
        let audio_sock = if audio_wanted {
            connect_tunnel(forward_port, false, &server_child).ok()
        } else {
            None
        };

        let stop = Arc::new(AtomicBool::new(false));
        video_sock.set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut meta = [0u8; 64];
        read_exact_or_stop(&mut video_sock, &mut meta, &stop)?;
        let device_name = String::from_utf8_lossy(&meta)
            .trim_end_matches('\0')
            .to_string();
        let mut codec = [0u8; 12];
        read_exact_or_stop(&mut video_sock, &mut codec, &stop)?;
        let codec_id = u32::from_be_bytes(codec[0..4].try_into().unwrap());
        let width = u32::from_be_bytes(codec[4..8].try_into().unwrap());
        let height = u32::from_be_bytes(codec[8..12].try_into().unwrap());
        if codec_id != CODEC_H264 {
            bail!("phone sent an unexpected video codec 0x{:08x}", codec_id);
        }
        let title = if device_name.is_empty() { model.to_string() } else { device_name };
        log_event(&shared, format!("Android: mirroring {} ({}x{})", title, width, height));

        let source = SourceId::Android(serial.to_string());
        let mut sockets = vec![video_sock.try_clone()?];
        let mut threads = Vec::new();

        {
            let stop = Arc::clone(&stop);
            let shared = Arc::clone(&shared);
            let source = source.clone();
            let title = title.clone();
            let mut sock = video_sock;
            threads.push(std::thread::spawn(move || {
                let pipeline = VideoPipeline::start(source, title, Arc::clone(&shared), recorder);
                loop {
                    match read_packet(&mut sock, &stop) {
                        Ok((_, payload)) => pipeline.push(&payload),
                        Err(err) => {
                            if !stop.load(Ordering::Relaxed) {
                                log_event(&shared, format!("Android video ended: {}", err));
                            }
                            break;
                        }
                    }
                }
                drop(pipeline);
                request_repaint();
            }));
        }

        if let (Some(mut sock), Some(engine)) = (audio_sock, audio.clone()) {
            sockets.push(sock.try_clone()?);
            sock.set_read_timeout(Some(Duration::from_millis(500)))?;
            let stop = Arc::clone(&stop);
            let shared = Arc::clone(&shared);
            let source = source.clone();
            threads.push(std::thread::spawn(move || {
                let mut codec = [0u8; 4];
                if read_exact_or_stop(&mut sock, &mut codec, &stop).is_err() {
                    return;
                }
                match u32::from_be_bytes(codec) {
                    CODEC_RAW => {}
                    0 => {
                        log_event(&shared, "Android: this phone cannot share its audio (needs Android 11+)");
                        return;
                    }
                    other => {
                        log_event(&shared, format!("Android: audio unavailable (code 0x{:08x})", other));
                        return;
                    }
                }
                let mut pcm: Vec<i16> = Vec::new();
                while let Ok((flags, payload)) = read_packet(&mut sock, &stop) {
                    if flags & FLAG_CONFIG != 0 {
                        continue;
                    }
                    pcm.clear();
                    pcm.extend(
                        payload
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]])),
                    );
                    engine.push_interleaved_i16(&source, &pcm, 48_000, 2);
                }
                engine.remove(&source);
            }));
        }

        if let Ok(mut s) = shared.lock() {
            if !s.android.connected.iter().any(|c| c == serial) {
                s.android.connected.push(serial.to_string());
            }
        }

        Ok(Self {
            serial: serial.to_string(),
            adb: adb_bin,
            forward_port,
            server: server_child,
            stop,
            sockets,
            threads,
            audio,
            shared,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.threads.first().map(|t| t.is_finished()).unwrap_or(true)
    }
}

impl Drop for AndroidSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for s in &self.sockets {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if let Some(mut child) = self.server.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = adb(
            &self.adb,
            Some(&self.serial),
            &["forward", "--remove", &format!("tcp:{}", self.forward_port)],
        );
        if let Some(a) = &self.audio {
            a.remove(&SourceId::Android(self.serial.clone()));
        }
        if let Ok(mut s) = self.shared.lock() {
            s.android.connected.retain(|c| c != &self.serial);
        }
        log_event(&self.shared, format!("Android: stopped mirroring {}", self.serial));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_device_listing() {
        let text = "List of devices attached\nR58M1234ABC    device usb:1-1 product:beyond1 model:SM_G973F device:beyond1 transport_id:3\n192.168.1.20:5555 unauthorized transport_id:4\n\n";
        let devices = parse_adb_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].serial, "R58M1234ABC");
        assert_eq!(devices[0].state, "device");
        assert_eq!(devices[0].model, "SM G973F");
        assert_eq!(devices[1].state, "unauthorized");
        assert_eq!(devices[1].model, "192.168.1.20:5555");
    }

    #[test]
    fn reads_version_from_homebrew_cellar_path() {
        let dir = std::env::temp_dir().join(format!("scrcpy-test-{}", std::process::id()));
        let server_dir = dir.join("Cellar/scrcpy/3.3.1/share/scrcpy");
        std::fs::create_dir_all(&server_dir).unwrap();
        let file = server_dir.join("scrcpy-server");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(version_from_path(&file).as_deref(), Some("3.3.1"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
