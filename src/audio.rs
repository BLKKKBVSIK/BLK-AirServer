use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::state::SourceId;

const START_SECONDS: f32 = 0.06;
const TARGET_SECONDS: f32 = 0.08;
const MAX_QUEUE_SECONDS: f32 = 0.25;

struct SourceQueue {
    samples: VecDeque<f32>,
    volume: f32,
    resample_pos: f64,
    last: [f32; 2],
    primed: bool,
}

struct Mixer {
    sources: HashMap<SourceId, SourceQueue>,
    master_volume: f32,
}

#[derive(Clone)]
pub struct AudioEngine {
    mixer: Arc<Mutex<Mixer>>,
    output_rate: u32,
    _stream: Arc<Mutex<Option<StreamHolder>>>,
}

struct StreamHolder {
    _stream: cpal::Stream,
}
unsafe impl Send for StreamHolder {}

impl AudioEngine {
    pub fn start(master_volume: f32) -> Result<Self> {
        let mixer = Arc::new(Mutex::new(Mixer {
            sources: HashMap::new(),
            master_volume,
        }));
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("no audio output device"))?;
        let supported = device.default_output_config()?;
        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let output_rate = config.sample_rate as u32;
        let channels = config.channels as usize;

        let cb_mixer = Arc::clone(&mixer);
        let err_fn = |err: cpal::Error| tracing::warn!("audio output error: {}", err);
        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_output_stream(
                config.clone(),
                move |out: &mut [f32], _| fill(&cb_mixer, out, channels, |v| v),
                err_fn,
                None,
            )?,
            cpal::SampleFormat::I16 => device.build_output_stream(
                config.clone(),
                move |out: &mut [i16], _| {
                    fill(&cb_mixer, out, channels, |v| (v * i16::MAX as f32) as i16)
                },
                err_fn,
                None,
            )?,
            other => return Err(anyhow!("unsupported output sample format {:?}", other)),
        };
        stream.play()?;
        Ok(Self {
            mixer,
            output_rate,
            _stream: Arc::new(Mutex::new(Some(StreamHolder { _stream: stream }))),
        })
    }

    pub fn set_master_volume(&self, volume: f32) {
        if let Ok(mut m) = self.mixer.lock() {
            m.master_volume = volume.clamp(0.0, 1.5);
        }
    }

    pub fn set_source_volume(&self, source: &SourceId, volume: f32) {
        if let Ok(mut m) = self.mixer.lock() {
            queue_for(&mut m, source).volume = volume.clamp(0.0, 1.0);
        }
    }

    pub fn flush(&self, source: &SourceId) {
        if let Ok(mut m) = self.mixer.lock() {
            if let Some(q) = m.sources.get_mut(source) {
                q.samples.clear();
                q.primed = false;
            }
        }
    }

    pub fn remove(&self, source: &SourceId) {
        if let Ok(mut m) = self.mixer.lock() {
            m.sources.remove(source);
        }
    }

    pub fn push_interleaved_i16(&self, source: &SourceId, pcm: &[i16], rate: u32, channels: usize) {
        if pcm.is_empty() || channels == 0 || rate == 0 {
            return;
        }
        let out_rate = self.output_rate as f64;
        let step = rate as f64 / out_rate;
        let mut m = match self.mixer.lock() {
            Ok(m) => m,
            Err(_) => return,
        };
        let q = queue_for(&mut m, source);
        let frames = pcm.len() / channels;
        let frame_at = |i: usize| -> [f32; 2] {
            let base = i * channels;
            let l = pcm[base] as f32 / 32768.0;
            let r = if channels > 1 { pcm[base + 1] as f32 / 32768.0 } else { l };
            [l, r]
        };
        let mut pos = q.resample_pos;
        while pos < frames as f64 {
            let idx = pos.floor() as isize;
            let frac = (pos - idx as f64) as f32;
            let a = if idx < 0 { q.last } else { frame_at(idx as usize) };
            let b_idx = idx + 1;
            let b = if (b_idx as usize) < frames { frame_at(b_idx as usize) } else { a };
            q.samples.push_back(a[0] + (b[0] - a[0]) * frac);
            q.samples.push_back(a[1] + (b[1] - a[1]) * frac);
            pos += step;
        }
        q.resample_pos = pos - frames as f64;
        if frames > 0 {
            q.last = frame_at(frames - 1);
        }
        let max = (self.output_rate as f32 * MAX_QUEUE_SECONDS) as usize * 2;
        if q.samples.len() > max {
            let target = (self.output_rate as f32 * TARGET_SECONDS) as usize * 2;
            let excess = q.samples.len() - target;
            q.samples.drain(..excess);
        }
        if !q.primed && q.samples.len() >= (self.output_rate as f32 * START_SECONDS) as usize * 2 {
            q.primed = true;
        }
    }
}

fn queue_for<'a>(m: &'a mut Mixer, source: &SourceId) -> &'a mut SourceQueue {
    m.sources.entry(source.clone()).or_insert_with(|| SourceQueue {
        samples: VecDeque::new(),
        volume: 1.0,
        resample_pos: 0.0,
        last: [0.0, 0.0],
        primed: false,
    })
}

fn fill<T: Copy>(mixer: &Arc<Mutex<Mixer>>, out: &mut [T], channels: usize, conv: impl Fn(f32) -> T) {
    let mut m = match mixer.try_lock() {
        Ok(m) => m,
        Err(_) => {
            for s in out.iter_mut() {
                *s = conv(0.0);
            }
            return;
        }
    };
    let master = m.master_volume;
    for frame in out.chunks_mut(channels) {
        let mut l = 0.0f32;
        let mut r = 0.0f32;
        for q in m.sources.values_mut() {
            if !q.primed {
                continue;
            }
            if q.samples.len() >= 2 {
                l += q.samples.pop_front().unwrap_or(0.0) * q.volume;
                r += q.samples.pop_front().unwrap_or(0.0) * q.volume;
            } else {
                q.primed = false;
            }
        }
        l = (l * master).clamp(-1.0, 1.0);
        r = (r * master).clamp(-1.0, 1.0);
        for (i, s) in frame.iter_mut().enumerate() {
            *s = conv(if i % 2 == 0 { l } else { r });
        }
    }
}

pub fn airplay_db_to_linear(db: f32) -> f32 {
    if db <= -30.0 || db == -144.0 {
        0.0
    } else if db >= 0.0 {
        1.0
    } else {
        let frac = (30.0 + db) / 30.0;
        let gain_db = 10.0 * frac.log2();
        10f32.powf(gain_db.max(-60.0) / 20.0)
    }
}

const ALAC_COOKIE: [u8; 24] = [
    0x00, 0x00, 0x01, 0x60, 0x00, 0x10, 0x28, 0x0a, 0x0e, 0x02, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xac, 0x44,
];
const AAC_ELD_CONFIG: [u8; 4] = [0xf8, 0xe8, 0x50, 0x00];
const AAC_LC_CONFIG: [u8; 2] = [0x12, 0x10];

enum Inner {
    Alac(alac::Decoder, Vec<i16>),
    Aac(fdk_aac::dec::Decoder, Vec<i16>),
}

pub struct AirPlayAudioDecoder {
    pub ct: u8,
    inner: Inner,
}

impl AirPlayAudioDecoder {
    pub fn new(ct: u8) -> Result<Self> {
        let inner = match ct {
            2 => {
                let info = alac::StreamInfo::from_cookie(&ALAC_COOKIE)
                    .map_err(|_| anyhow!("bad ALAC configuration"))?;
                let max = info.max_samples_per_packet() as usize;
                Inner::Alac(alac::Decoder::new(info), vec![0i16; max])
            }
            4 | 8 => {
                let mut dec = fdk_aac::dec::Decoder::new(fdk_aac::dec::Transport::Raw);
                let cfg: &[u8] = if ct == 8 { &AAC_ELD_CONFIG } else { &AAC_LC_CONFIG };
                dec.config_raw(cfg)
                    .map_err(|e| anyhow!("AAC decoder config failed: {}", e.message()))?;
                Inner::Aac(dec, vec![0i16; 8192])
            }
            other => return Err(anyhow!("unsupported AirPlay audio type ct={}", other)),
        };
        Ok(Self { ct, inner })
    }

    pub fn label(ct: u8) -> &'static str {
        match ct {
            2 => "ALAC 44.1 kHz stereo",
            4 => "AAC-LC 44.1 kHz stereo",
            8 => "AAC-ELD 44.1 kHz stereo",
            _ => "unknown",
        }
    }

    pub fn decode(&mut self, packet: &[u8]) -> Option<&[i16]> {
        match &mut self.inner {
            Inner::Alac(dec, buf) => dec.decode_packet(packet, buf).ok().map(|s| &*s),
            Inner::Aac(dec, buf) => {
                dec.fill(packet).ok()?;
                dec.decode_frame(buf).ok()?;
                let n = dec.decoded_frame_size();
                Some(&buf[..n.min(buf.len())])
            }
        }
    }
}
