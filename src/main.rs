mod airplay;
mod android;
#[cfg(not(target_os = "macos"))]
mod avdec;
mod audio;
mod config;
mod firewall;
mod recorder;
mod state;
mod ui;
mod video;
#[cfg(target_os = "macos")]
mod vt;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::config::{CliArgs, Settings};
use crate::state::new_shared_state;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let args = CliArgs::parse();
    let mut settings = Settings::load();
    args.apply(&mut settings);
    let settings = Arc::new(Mutex::new(settings));
    let shared = new_shared_state();

    if args.headless {
        let audio = audio::AudioEngine::start(settings.lock().unwrap().master_volume).ok();
        let recorder = recorder::RecorderHub::default();
        let _server = airplay::AirPlayServer::start(
            Arc::clone(&settings),
            Arc::clone(&shared),
            audio,
            recorder,
            config::hardware_address(),
        )?;
        tracing::info!("running headless; press Ctrl-C to stop");
        loop {
            std::thread::park();
        }
    }

    ui::run_gui(settings, shared)
}
