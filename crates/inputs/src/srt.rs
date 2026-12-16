//! Encrypted or clear MPEG-TS over Haivision SRT. The listener outlives
//! its clients. Each connection owns a fresh demuxer and decoder.
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use skmix_config::{SecretString, SrtMode};
use skmix_core::{ChannelId, InputSender, InputStatus, MediaError, ReconnectBackoff, VideoInput};

pub use crate::ffi::srt::{SrtRuntime, SrtStats};
use crate::{
    ffi::{
        ffmpeg::{DecodeDevice, Decoder},
        srt::{Listener, SrtSocket},
    },
    playback::{Mode, Playback},
    worker::Worker,
    InputPools,
};

/// No Debug implementation: stream IDs and connection settings stay private.
#[derive(Clone)]
pub struct SrtConfig {
    pub mode: SrtMode,
    pub address: String,
    pub port: u16,
    pub latency_ms: u32,
    pub passphrase: Option<SecretString>,
    pub stream_id: Option<String>,
}

pub struct SrtInput {
    worker: Worker,
    // Drop after the worker. Last-user cleanup can take longer than stop().
    runtime: Option<SrtRuntime>,
    pools: InputPools,
    config: SrtConfig,
    mode: Mode,
    stats: Arc<Mutex<SrtStats>>,
    hardware: bool,
}

impl SrtInput {
    #[must_use]
    pub fn new(id: ChannelId, pools: InputPools, config: SrtConfig) -> Self {
        Self {
            worker: Worker::new(id),
            runtime: None,
            pools,
            config,
            mode: Mode::default(),
            stats: Arc::default(),
            hardware: true,
        }
    }

    /// Request hardware decode (default) or explicitly use software.
    #[must_use]
    pub fn with_hw_decode(mut self, enabled: bool) -> Self {
        self.hardware = enabled;
        self
    }

    /// Latest native socket sample. Reset before each new connection.
    #[must_use]
    pub fn stats(&self) -> SrtStats {
        let sample = *self
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracing::debug!(
            rtt_ms = sample.rtt_ms,
            loss_pct = sample.loss_pct,
            mbps = sample.mbps,
            packets = sample.packets,
            "SRT receive statistics"
        );
        sample
    }

    #[must_use]
    pub fn decode_mode(&self) -> &'static str {
        self.mode.name()
    }
}

impl VideoInput for SrtInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        if self.runtime.is_none() {
            self.runtime = Some(SrtRuntime::acquire().inspect_err(|error| {
                sender.set_status(InputStatus::Error(error.to_string()));
            })?);
        }
        let config = self.config.clone();
        let stats = Arc::clone(&self.stats);
        let mode = self.mode.clone();
        let pools = self.pools.clone();
        let hardware = self.hardware;
        let backoff = ReconnectBackoff::new(u64::from(self.channel().get()));
        self.worker.start(sender, move |tx, stop| {
            mode.reset();
            let mut session = Playback::new(tx, stop, mode, pools);
            session.enable_live_pacing();
            run(&mut session, &config, &stats, hardware, backoff)
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

fn run(
    session: &mut Playback,
    config: &SrtConfig,
    stats: &Arc<Mutex<SrtStats>>,
    hardware: bool,
    mut backoff: ReconnectBackoff,
) -> Result<(), MediaError> {
    let mut device = hardware.then(DecodeDevice::default);
    let mut listener = match config.mode {
        SrtMode::Caller => None,
        SrtMode::Listener => Some(Listener::bind(config)?),
    };
    while !session.stop.is_stopped() {
        *stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SrtStats::default();
        let before = session.videos();
        let socket = match &mut listener {
            Some(server) => server.accept(&session.stop.0),
            None => SrtSocket::connect(config, &session.stop.0),
        };
        // Close the AVFormatContext and custom I/O before publishing the loss.
        let result = socket.and_then(|client| {
            let mut decoder = Decoder::open_srt(
                client,
                device.as_mut(),
                Arc::clone(&session.stop.0),
                Arc::clone(stats),
            )?;
            session.play(&mut decoder, None)
        });
        if session.stop.is_stopped() {
            break;
        }
        if session.videos() != before {
            backoff.reset();
        }
        session.reconnect();
        match result {
            Err(MediaError::DeviceUnavailable) if device.is_some() => {
                device = None;
                tracing::warn!("SRT hardware decode failed, reopening in software");
                continue;
            }
            Err(error) if !error.is_recoverable() => return Err(error),
            _ => {}
        }
        let now = Instant::now();
        if backoff.attempt() == 0 {
            session.sender.set_status(InputStatus::SignalLost);
            if !session.stop.wait_until(now + Duration::from_millis(100)) {
                break;
            }
        }
        let delay = backoff.next_delay();
        session.sender.set_status(InputStatus::Reconnecting {
            attempt: backoff.attempt(),
        });
        // accept already waits for the next peer. Only an outbound dial needs
        // a delay, so an arriving caller never has to wait for our retry timer.
        if listener.is_none() && !session.stop.wait_until(now + delay) {
            break;
        }
    }
    Ok(())
}
