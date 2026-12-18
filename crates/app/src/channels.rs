use inputs::InputPools;
use mixer::ProgramPools;
use skmix_config::{AppConfig, InputChannelConfig, InputSourceConfig};
use skmix_core::{
    ChannelId, FramePool, FrameRate, InputReceiver, InputSender, MediaError, PoolPresets,
    VideoInput,
};
use std::{
    array, thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(crate) struct Pools {
    pub sources: [InputPools; 4],
    pub program: ProgramPools,
    pub audio: FramePool,
}

impl Pools {
    pub fn new() -> Self {
        let sports = PoolPresets::for_sports_1080p();
        let mut audio = sports.audio;
        audio.capacity = 128;
        Self {
            sources: sports.inputs.map(|mut video| {
                video.capacity = 6;
                InputPools {
                    video: video.build(),
                    audio: FramePool::new("source-pcm", 32, 16384 * 8),
                }
            }),
            audio: audio.build(),
            program: ProgramPools::new(16),
        }
    }

    pub fn counts(&self) -> (usize, u64) {
        self.sources
            .iter()
            .flat_map(|p| [&p.video, &p.audio])
            .chain([&self.program.nv12, &self.program.uyvy, &self.audio])
            .chain(self.program.stream_nv12())
            .map(FramePool::stats)
            .fold((0, 0), |(n, f), p| (n + p.in_use, f + p.acquire_failures))
    }
}

/// Guards outlive every worker, including a source removed by a hot swap.
#[derive(Default)]
pub(crate) struct Runtimes {
    #[cfg(feature = "srt")]
    srt: Option<inputs::srt::SrtRuntime>,
    #[cfg(feature = "ndi")]
    ndi: Option<inputs::ndi::NdiLifecycle>,
    #[cfg(feature = "ffmpeg")]
    decode: Option<inputs::DecodeSession>,
}

impl Runtimes {
    #[cfg(feature = "ndi")]
    pub fn ndi(&mut self) -> Result<(), MediaError> {
        if self.ndi.is_none() {
            self.ndi = Some(inputs::ndi::NdiLifecycle::load()?);
        }
        Ok(())
    }
    #[cfg(feature = "srt")]
    pub fn srt(&mut self) -> Result<(), MediaError> {
        if self.srt.is_none() {
            self.srt = Some(inputs::srt::SrtRuntime::acquire()?);
        }
        Ok(())
    }
    // On the portable build all runtime adapters are compiled out.
    #[cfg_attr(
        not(any(feature = "srt", feature = "ndi")),
        allow(clippy::unnecessary_wraps)
    )]
    #[cfg_attr(
        not(any(feature = "srt", feature = "ndi", feature = "ffmpeg")),
        allow(clippy::unused_self)
    )]
    fn prepare(&mut self, src: &InputSourceConfig) -> Result<(), MediaError> {
        #[cfg(feature = "ffmpeg")]
        self.decode
            .get_or_insert_with(inputs::DecodeSession::retain);
        match src {
            #[cfg(feature = "ndi")]
            InputSourceConfig::Ndi { .. } => self.ndi(),
            #[cfg(feature = "srt")]
            InputSourceConfig::Srt { .. } => self.srt(),
            _ => Ok(()),
        }
    }
}

type Source = Option<Box<dyn VideoInput>>;

/// Building an adapter may fail before the live channel needs to be touched.
/// Only an activation must be added to the controller's rollback list.
pub(crate) struct PreparedInput {
    pub id: ChannelId,
    source: Source,
}

pub(crate) struct Channels {
    pub pools: Pools,
    sources: [Source; 4],
    pub runtimes: Runtimes,
    fps: FrameRate,
}
impl Channels {
    pub fn open(config: &AppConfig) -> Result<(Self, [InputReceiver; 4]), MediaError> {
        let mut this = Self {
            pools: Pools::new(),
            sources: array::from_fn(|_| None),
            runtimes: Runtimes::default(),
            fps: config.project.fps,
        };
        let mut receivers = Vec::with_capacity(4);
        for id in ChannelId::ALL {
            let input = &config.inputs[id.index()];
            let prepared = this.prepare_input(id, input);
            let rx = if let Ok(rx) = prepared.and_then(|candidate| this.activate(candidate)) {
                rx
            } else {
                tracing::warn!(channel = id.get() + 1, "Input unavailable at startup");
                let (tx, rx) = InputSender::new(24);
                tx.set_status(skmix_core::InputStatus::Error("Input unavailable".into()));
                rx
            };
            receivers.push(rx);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while receivers
            .iter()
            .zip(&this.sources)
            .any(|(r, s)| s.is_some() && r.video.last_push_instant().is_none())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let rx = receivers.try_into().map_err(|_| MediaError::Disconnected)?;
        Ok((this, rx))
    }
    pub fn attached(&self, id: ChannelId) -> bool {
        self.sources[id.index()].is_some()
    }

    pub fn prepare_input(
        &mut self,
        id: ChannelId,
        channel: &InputChannelConfig,
    ) -> Result<PreparedInput, MediaError> {
        self.runtimes.prepare(&channel.source)?;
        let source = inputs::from_channel_config(
            id,
            self.pools.sources[id.index()].clone(),
            channel,
            self.fps,
        )?;
        Ok(PreparedInput { id, source })
    }

    pub fn activate(&mut self, input: PreparedInput) -> Result<InputReceiver, MediaError> {
        let PreparedInput {
            id,
            source: mut next,
        } = input;
        let i = id.index();
        let (tx, rx) = InputSender::new(24);
        rx.video.set_consumer_rate(Some(self.fps));
        if let Some(old) = &mut self.sources[i] {
            old.stop()?;
        }
        self.sources[i] = None;
        if let Some(input) = next.as_mut() {
            input.start(tx)?;
        }
        self.sources[i] = next;
        Ok(rx)
    }

    /// Do not try to open hardware during rollback if it was unavailable
    /// before the edit. Preserve the error slate until the next explicit retry.
    pub fn restore(
        &mut self,
        id: ChannelId,
        channel: &InputChannelConfig,
        was_attached: bool,
    ) -> Result<InputReceiver, MediaError> {
        if was_attached {
            let input = self.prepare_input(id, channel)?;
            return self.activate(input);
        }
        if let Some(old) = &mut self.sources[id.index()] {
            old.stop()?;
        }
        self.sources[id.index()] = None;
        let (tx, rx) = InputSender::new(24);
        if !matches!(channel.source, InputSourceConfig::Disabled) {
            tx.set_status(skmix_core::InputStatus::Error("Input unavailable".into()));
        }
        Ok(rx)
    }
    pub fn stop(&mut self) -> Result<(), MediaError> {
        let mut result = Ok(());
        for s in &mut self.sources {
            if let Some(mut source) = s.take() {
                result = result.and(source.stop());
            }
        }
        result
    }
}
impl Drop for Channels {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
