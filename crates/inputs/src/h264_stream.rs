//! H.264 elementary or transport streams, with one native session per attempt.
use skmix_core::{ChannelId, InputSender, InputStatus, MediaError, ReconnectBackoff, VideoInput};
use std::time::{Duration, Instant};

use crate::{
    ffi::ffmpeg::Decoder,
    playback::{Mode, Playback},
    worker::Worker,
    InputPools,
};

pub struct H264StreamInput {
    worker: Worker,
    pools: InputPools,
    url: String,
    timeout: Duration,
    hw_decode: bool,
    mode: Mode,
}

impl H264StreamInput {
    #[must_use]
    pub fn new(
        id: ChannelId,
        pools: InputPools,
        url: String,
        rw_timeout_ms: u64,
        hw_decode: bool,
    ) -> Self {
        Self {
            worker: Worker::new(id),
            pools,
            url,
            timeout: Duration::from_millis(rw_timeout_ms),
            hw_decode,
            mode: Mode::default(),
        }
    }

    #[must_use]
    pub fn decode_mode(&self) -> &'static str {
        self.mode.name()
    }
}

impl VideoInput for H264StreamInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        let url = self.url.clone();
        let pools = self.pools.clone();
        let mode = self.mode.clone();
        let hardware = self.hw_decode;
        let timeout = self.timeout;
        let backoff = ReconnectBackoff::new(u64::from(self.channel().get()));
        self.worker.start(sender, move |sender, stop| {
            mode.reset();
            let mut session = Playback::new(sender, stop, mode, pools);
            run(&mut session, &url, hardware, timeout, backoff)
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

fn run(
    session: &mut Playback,
    url: &str,
    mut hardware: bool,
    timeout: Duration,
    mut backoff: ReconnectBackoff,
) -> Result<(), MediaError> {
    if timeout.is_zero() {
        return Err(MediaError::InvalidConfig(
            "rw_timeout_ms must be positive".into(),
        ));
    }
    while !session.stop.is_stopped() {
        let before = session.videos();
        // This scope closes the socket and frees all frame references before
        // advertising a loss or waiting for the next connection attempt.
        let result = Decoder::open(url, false, hardware, timeout, session.stop.0.clone())
            .and_then(|mut decoder| session.play(&mut decoder, None));
        if session.stop.is_stopped() {
            break;
        }
        if session.videos() != before {
            backoff.reset();
        }
        session.reconnect();
        match result {
            Err(MediaError::DeviceUnavailable) if hardware => {
                tracing::warn!("reopening stream in software after GPU failure");
                hardware = false;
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
        if !session.stop.wait_until(now + delay) {
            break;
        }
    }
    Ok(())
}
