use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};

use crate::state::SourceId;

struct ActiveRecording {
    source: SourceId,
    path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    saw_keyframe: bool,
}

#[derive(Clone, Default)]
pub struct RecorderHub {
    inner: Arc<Mutex<Option<ActiveRecording>>>,
}

fn contains_idr_or_sps(data: &[u8]) -> bool {
    openh264::nal_units(data).any(|nal| {
        let header = nal
            .iter()
            .skip_while(|b| **b == 0)
            .nth(1)
            .copied()
            .unwrap_or(0);
        matches!(header & 0x1F, 5 | 7)
    })
}

impl RecorderHub {
    pub fn start(&self, source: SourceId, dir: &Path, label: &str) -> Result<PathBuf> {
        self.stop();
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let safe: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = dir.join(format!("{}-{}.mp4", safe, stamp));
        let mut child = Command::new(ffmpeg_path())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-use_wallclock_as_timestamps",
                "1",
                "-fflags",
                "+genpts",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-c:v",
                "copy",
                "-movflags",
                "+faststart",
            ])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("could not start ffmpeg; install it with `brew install ffmpeg`")?;
        let stdin = child.stdin.take();
        *self.inner.lock().unwrap() = Some(ActiveRecording {
            source,
            path: path.clone(),
            child,
            stdin,
            saw_keyframe: false,
        });
        Ok(path)
    }

    pub fn write_video(&self, source: &SourceId, data: &[u8]) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let failed = match guard.as_mut() {
            Some(rec) if &rec.source == source => {
                if !rec.saw_keyframe {
                    rec.saw_keyframe = contains_idr_or_sps(data);
                }
                if !rec.saw_keyframe {
                    return;
                }
                rec.stdin
                    .as_mut()
                    .map(|s| s.write_all(data).is_err())
                    .unwrap_or(true)
            }
            _ => return,
        };
        if failed {
            if let Some(rec) = guard.take() {
                finish(rec);
            }
        }
    }

    pub fn stop(&self) -> Option<PathBuf> {
        let rec = self.inner.lock().ok()?.take()?;
        Some(finish(rec))
    }

    pub fn active(&self) -> Option<(SourceId, PathBuf)> {
        self.inner
            .lock()
            .ok()?
            .as_ref()
            .map(|r| (r.source.clone(), r.path.clone()))
    }
}

fn finish(mut rec: ActiveRecording) -> PathBuf {
    drop(rec.stdin.take());
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match rec.child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            _ => {
                let _ = rec.child.kill();
                let _ = rec.child.wait();
                break;
            }
        }
    }
    rec.path
}

pub fn ffmpeg_path() -> String {
    find_tool("ffmpeg").unwrap_or_else(|| "ffmpeg".to_string())
}

pub fn find_tool(name: &str) -> Option<String> {
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join(name)).collect())
        .unwrap_or_default();
    for prefix in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        candidates.push(Path::new(prefix).join(name));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}
