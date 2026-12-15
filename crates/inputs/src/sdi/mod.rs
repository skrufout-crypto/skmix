//! SDI capture sessions. A missing SDK enables explicitly selected test
//! devices only. Production constructors never substitute generated pictures.
pub(crate) mod abi;
mod transfer;

use crate::{
    worker::{StopToken, Worker},
    InputPools,
};
use crossbeam_queue::ArrayQueue;
use skmix_config::InputSourceConfig;
use skmix_core::{
    ChannelId, InputSender, InputStatus, MediaError, VideoFormat, VideoInput, SIGNAL_LOSS_TIMEOUT,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Instant,
};

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent flags reported by the driver.
pub struct SdiDevice {
    pub index: u32,
    pub name: String,
    pub model: String,
    pub serial: String,
    pub persistent_id: i64,
    pub channels: u32,
    /// Optional `DeckLink` status mask. Bits 0,1,2 mean capture, playback and serial.
    pub busy: Option<u32>,
    pub signal_locked: bool,
    pub full_duplex: bool,
    pub inactive: bool,
    pub mock: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SdiStats {
    pub callbacks: u64,
    pub no_signal: u64,
    pub rejected: u64,
    pub audio_errors: u64,
    pub video_gaps: u64,
    pub callbacks_over_2ms: u64,
    pub max_callback_ns: u64,
    /// Only the pixel copy, excluding pool acquisition and SDK access.
    pub max_copy_ns: u64,
    pub max_audio_ns: u64,
    /// Rounded up to the nearest 10 us, saturated at 10 ms.
    pub p99_callback_us: u64,
}

#[derive(Default)]
struct Counters {
    no_signal: AtomicU64,
    rejected: AtomicU64,
    audio_errors: AtomicU64,
    gaps: AtomicU64,
    over: AtomicU64,
    max: AtomicU64,
    copy: AtomicU64,
    audio: AtomicU64,
    histogram: Vec<AtomicU64>,
}
impl Counters {
    fn new() -> Self {
        Self {
            histogram: (0..=1000).map(|_| AtomicU64::default()).collect(),
            ..Self::default()
        }
    }
    fn snapshot(&self) -> SdiStats {
        let callbacks = self.histogram.iter().map(|n| n.load(Relaxed)).sum::<u64>();
        let mut rank = callbacks - callbacks / 100;
        let mut p99 = 0;
        for bin in &self.histogram {
            rank = rank.saturating_sub(bin.load(Relaxed));
            if rank == 0 {
                break;
            }
            p99 += 10;
        }
        SdiStats {
            callbacks,
            no_signal: self.no_signal.load(Relaxed),
            rejected: self.rejected.load(Relaxed),
            audio_errors: self.audio_errors.load(Relaxed),
            video_gaps: self.gaps.load(Relaxed),
            callbacks_over_2ms: self.over.load(Relaxed),
            max_callback_ns: self.max.load(Relaxed),
            max_copy_ns: self.copy.load(Relaxed),
            max_audio_ns: self.audio.load(Relaxed),
            p99_callback_us: p99,
        }
    }
}

struct DeviceInput {
    worker: Worker,
    pools: InputPools,
    config: abi::Config,
    pair: u8,
    metrics: Arc<Counters>,
}

impl DeviceInput {
    fn start(
        &mut self,
        sender: InputSender,
        run: fn(&abi::Config, &Session) -> Result<(), MediaError>,
    ) -> Result<(), MediaError> {
        let pools = self.pools.clone();
        let metrics = Arc::new(Counters::new());
        let observer = metrics.clone();
        let config = self.config;
        let pair = self.pair;
        self.worker.start(sender, move |sender, stop| {
            let session = Session {
                pools,
                sender,
                stop,
                pair: usize::from(pair),
                expected: config.pixel_format,
                metrics: observer,
                stream: Mutex::default(),
                notices: ArrayQueue::new(8),
                failure: ArrayQueue::new(1),
                health: Mutex::new((Instant::now(), None, false)),
            };
            run(&config, &session)?;
            session.failure.pop().map_or(Ok(()), Err)
        })?;
        self.metrics = metrics;
        Ok(())
    }
}

macro_rules! input {
    ($name:ident,$driver:ident,$variant:ident,$mock:meta) => {
        pub struct $name(DeviceInput);

        impl $name {
            pub const IS_MOCK: bool = cfg!($mock);

            /// Enumerate endpoints. Mock entries are explicitly marked.
            /// # Errors
            /// Returns the native discovery diagnostic on failure.
            pub fn enumerate() -> Result<Vec<SdiDevice>, MediaError> {
                crate::ffi::$driver::enumerate()
            }

            /// Create a physical input. The supplied identity takes precedence over index.
            /// # Errors
            /// Rejects mock builds, invalid channel selections or the wrong source type.
            pub fn new(
                id: ChannelId,
                pools: InputPools,
                source: &InputSourceConfig,
                pair: u8,
            ) -> Result<Self, MediaError> {
                if Self::IS_MOCK {
                    return Err(MediaError::DeviceUnavailable);
                }
                Self::configured(id, pools, source, pair)
            }

            /// Explicit opt-in to a synthetic native driver in SDK-free builds.
            /// # Errors
            /// Rejects physical builds or invalid selections.
            pub fn new_mock(
                id: ChannelId,
                pools: InputPools,
                source: &InputSourceConfig,
                pair: u8,
            ) -> Result<Self, MediaError> {
                if !Self::IS_MOCK {
                    return Err(MediaError::DeviceUnavailable);
                }
                Self::configured(id, pools, source, pair)
            }

            fn configured(
                id: ChannelId,
                pools: InputPools,
                source: &InputSourceConfig,
                pair: u8,
            ) -> Result<Self, MediaError> {
                if !matches!(source, InputSourceConfig::$variant { .. }) || pair > 7 {
                    return Err(MediaError::InvalidConfig(
                        "incorrect SDI adapter or audio pair".into(),
                    ));
                }
                Ok(Self(DeviceInput {
                    worker: Worker::new(id),
                    pools,
                    config: abi::Config::from_source(source)?,
                    pair,
                    metrics: Arc::default(),
                }))
            }

            #[must_use]
            pub fn stats(&self) -> SdiStats {
                self.0.metrics.snapshot()
            }
        }
        impl VideoInput for $name {
            fn channel(&self) -> ChannelId {
                self.0.worker.channel()
            }
            fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
                self.0.start(sender, crate::ffi::$driver::run)
            }
            fn stop(&mut self) -> Result<(), MediaError> {
                self.0.worker.stop()
            }
        }
    };
}

#[cfg(feature = "decklink")]
input!(DeckLinkInput, decklink, DeckLink, skmix_decklink_mock);
#[cfg(feature = "aja-ntv2")]
input!(AjaCorvidInput, aja, AjaCorvid, skmix_aja_mock);

pub(crate) struct Session {
    sender: InputSender,
    pools: InputPools,
    stop: StopToken,
    pair: usize,
    expected: u32,
    metrics: Arc<Counters>,
    // Only the serialized native frame callback touches stream. The control
    // worker exclusively handles status locks, including the silent timeout.
    stream: Mutex<transfer::Stream>,
    notices: ArrayQueue<(Instant, Option<VideoFormat>)>,
    failure: ArrayQueue<MediaError>,
    health: Mutex<(Instant, Option<VideoFormat>, bool)>,
}

impl Session {
    fn time_phase(start: Instant, maximum: &AtomicU64) {
        let value = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        maximum.fetch_max(value, Relaxed);
    }

    pub(crate) fn elapsed(&self, nanos: u64) {
        self.metrics.max.fetch_max(nanos, Relaxed);
        if nanos > 2_000_000 {
            self.metrics.over.fetch_add(1, Relaxed);
        }
        self.metrics.histogram[nanos.div_ceil(10_000).min(1000) as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn invalid(&self) {
        self.metrics.rejected.fetch_add(1, Relaxed);
        let _ = self.failure.push(MediaError::UnsupportedFormat);
    }

    fn handle_error(&self, error: MediaError) {
        // Keep the first permanent error for reporting on the worker. A
        // temporary shortage of pool buffers must not close the device.
        if !matches!(error, MediaError::QueueFull | MediaError::PoolExhausted) {
            let _ = self.failure.push(error);
        }
    }

    pub(crate) fn service(&self) -> bool {
        if self.stop.is_stopped() || !self.failure.is_empty() {
            return true;
        }
        let Ok(mut health) = self.health.lock() else {
            return true;
        };
        let (arrival, current, lost) = &mut *health;
        while let Some((at, next)) = self.notices.pop() {
            *arrival = at;
            if let Some(format) = next {
                if *lost || *current != next {
                    self.sender.set_status(InputStatus::Active { format });
                }
                *lost = false;
            } else if !*lost {
                self.sender.set_status(InputStatus::SignalLost);
                *lost = true;
            }
            *current = next;
        }
        if !*lost && arrival.elapsed() > SIGNAL_LOSS_TIMEOUT {
            self.sender.set_status(InputStatus::SignalLost);
            *lost = true;
        }
        self.stop.is_stopped()
    }

    pub(crate) fn frame(&self, f: &abi::Frame, video: &[u8], audio: &[u8]) {
        let now = Instant::now();
        let Ok(mut stream) = self.stream.try_lock() else {
            self.invalid();
            return;
        };
        if f.no_signal != 0 {
            self.metrics.no_signal.fetch_add(1, Relaxed);
            stream.reset();
            self.notices.force_push((now, None));
            return;
        }
        if !video.is_empty() {
            match stream.video(self, f, video, now) {
                Ok(format) => {
                    self.notices.force_push((now, Some(format)));
                }
                Err(error) => {
                    self.metrics.rejected.fetch_add(1, Relaxed);
                    self.handle_error(error);
                }
            }
        }
        if !audio.is_empty() {
            let started = Instant::now();
            if let Err(error) = stream.audio(self, f, audio, now) {
                self.metrics.audio_errors.fetch_add(1, Relaxed);
                self.handle_error(error);
            }
            Self::time_phase(started, &self.metrics.audio);
        }
    }
}
