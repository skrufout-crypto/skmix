//! Real-time local H.264 playback with a continuous 90 kHz timeline.
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use skmix_core::{ChannelId, InputSender, MediaError, VideoInput};

use crate::{
    ffi::ffmpeg::Decoder,
    playback::{Mode, Playback},
    worker::Worker,
    InputPools,
};

pub struct Mp4LoopInput {
    worker: Worker,
    pools: InputPools,
    path: PathBuf,
    hw_decode: bool,
    mode: Mode,
    loops: Arc<AtomicU64>,
}

impl Mp4LoopInput {
    #[must_use]
    pub fn new(id: ChannelId, pools: InputPools, path: PathBuf, hw_decode: bool) -> Self {
        Self {
            worker: Worker::new(id),
            pools,
            path,
            hw_decode,
            mode: Mode::default(),
            loops: Arc::default(),
        }
    }

    /// Backend of the last decoded frame, or Pending before first decode.
    #[must_use]
    pub fn decode_mode(&self) -> &'static str {
        self.mode.name()
    }

    /// Number of completed passes followed by a successful seek.
    #[must_use]
    pub fn loops(&self) -> u64 {
        self.loops.load(Ordering::Acquire)
    }
}

impl VideoInput for Mp4LoopInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        let path = self.path.clone();
        let pools = self.pools.clone();
        let hardware = self.hw_decode;
        let mode = self.mode.clone();
        let loops = self.loops.clone();
        self.worker.start(sender, move |sender, stop| {
            let path = path
                .to_str()
                .ok_or_else(|| MediaError::InvalidConfig("non-UTF8 MP4 path".into()))?;
            loops.store(0, Ordering::Release);
            mode.reset();
            let mut session = Playback::new(sender, stop, mode, pools);
            let result = run(&mut session, path, hardware, &loops);
            if hardware
                && matches!(result, Err(MediaError::DeviceUnavailable))
                && !session.stop.is_stopped()
            {
                tracing::warn!("reopening MP4 in software after GPU failure");
                return run(&mut session, path, false, &loops);
            }
            result
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

fn run(
    session: &mut Playback,
    path: &str,
    hardware: bool,
    loops: &AtomicU64,
) -> Result<(), MediaError> {
    let mut decoder = Decoder::open(
        path,
        true,
        hardware,
        Duration::from_secs(5),
        session.stop.0.clone(),
    )?;
    let duration = decoder
        .duration_90k()
        .filter(|d| *d > 0)
        .ok_or(MediaError::UnsupportedFormat)?;
    while !session.stop.is_stopped() {
        let before = session.videos();
        session.play(&mut decoder, Some(duration))?;
        if session.stop.is_stopped() {
            break;
        }
        if session.videos() == before {
            return Err(MediaError::UnsupportedFormat);
        }
        decoder.rewind()?;
        session.advance(duration)?;
        loops.fetch_add(1, Ordering::Release);
    }
    Ok(())
}
