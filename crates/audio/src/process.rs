use crate::lane::{Lane, LaneStats, Stereo};
use crate::loudness::Loudness;
use skmix_config::AudioConfig;
use skmix_core::{
    AudioBusMetrics, AudioFormat, AudioFrame, AudioInputId, AudioInputMetrics, AudioLevels,
    ChannelId, ChannelMatrix2x2, ClockTick, ControlCommand, FramePool, FrameRate, MediaError,
    PooledBuffer, TelemetrySnapshot,
};

/// Exactly 5 ms at 48 kHz, independent of the selected project frame rate.
pub const RAMP_SAMPLES: usize = 240;

#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStats {
    pub ticks: u64,
    pub output_drops: u64,
    pub levels: AudioLevels,
    pub sources: [AudioInputMetrics; 5],
    pub buses: [AudioBusMetrics; 3],
    pub process_ns: u64,
    /// Camera lanes 0–3 followed by the external audio device.
    pub inputs: [LaneStats; 5],
    /// The audible route before mute, or None if priming or lost.
    pub selected: Option<usize>,
}

impl AudioStats {
    pub fn write_telemetry(&self, snapshot: &mut TelemetrySnapshot) {
        snapshot.audio = self.levels;
        snapshot.audio_inputs = self.sources;
        snapshot.audio_buses = self.buses;
        snapshot.audio_process_ns = self.process_ns;
    }
}

#[derive(Default)]
struct Meter {
    peaks: Stereo,
    power: [f64; 2],
}

impl Meter {
    fn sample(&mut self, values: Stereo) {
        for (i, value) in values.into_iter().enumerate() {
            self.peaks[i] = self.peaks[i].max(value.abs());
            self.power[i] += f64::from(value) * f64::from(value);
        }
    }

    fn levels(self, count: usize) -> AudioLevels {
        let count = u32::try_from(count).expect("at most 1920 stereo samples per tick");
        #[allow(clippy::cast_possible_truncation)]
        let rms = self
            .power
            .map(|sum| (10.0 * (sum / f64::from(count)).log10()) as f32);
        AudioLevels {
            peak_dbfs: self.peaks.map(|v| 20.0 * v.log10()),
            rms_dbfs: rms,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
struct Route {
    matrix: ChannelMatrix2x2,
    gain: f32,
    sends: [bool; 3],
}

impl Route {
    fn apply(self, sample: Stereo) -> Stereo {
        self.matrix.apply(sample).map(|s| s * self.gain)
    }
}

fn gain(db: f32, enabled: bool) -> f32 {
    if enabled {
        10.0_f32.powf(db / 20.0)
    } else {
        0.0
    }
}

#[allow(clippy::cast_precision_loss)]
fn ramp(i: usize) -> f32 {
    // All supported blocks are >= 800 samples, any change settles in one block.
    ((i + 1).min(RAMP_SAMPLES) as f32) / 240.0
}

struct Source {
    previous: Route,
    held: Stereo,
}

impl Source {
    fn mix(&mut self, lane: &Lane, target: Route, mixes: &mut [Vec<Stereo>]) -> AudioLevels {
        let mut meter = Meter::default();
        let prior = self.previous;
        self.previous = target;
        if !lane.stats.ready && !prior.sends.contains(&true) {
            return AudioLevels::default();
        }
        let count = mixes[0].len();
        let mut held = [0.0; 2];
        for i in 0..count {
            let raw = if lane.stats.ready {
                lane.sample(i)
            } else {
                self.held
            };
            held = raw;
            let sample = target.apply(raw);
            meter.sample(sample);
            if i < RAMP_SAMPLES && prior != target {
                let t = ramp(i);
                let old = prior.apply(raw);
                for (b, mix) in mixes.iter_mut().enumerate() {
                    let from = if prior.sends[b] { 1.0 - t } else { 0.0 };
                    let to = if target.sends[b] { t } else { 0.0 };
                    mix[i][0] += old[0] * from + sample[0] * to;
                    mix[i][1] += old[1] * from + sample[1] * to;
                }
            } else {
                for (b, mix) in mixes.iter_mut().enumerate() {
                    if target.sends[b] {
                        mix[i][0] += sample[0];
                        mix[i][1] += sample[1];
                    }
                }
            }
        }
        self.held = held;
        meter.levels(count)
    }
}

struct Bus {
    meter: Loudness,
    gain: f32,
}

/// Synchronous signal path shared by the OS worker and deterministic offline runs.
pub struct AudioProcessor {
    pub(crate) lanes: [Lane; 5],
    pool: FramePool,
    fps: FrameRate,
    config: AudioConfig,
    program: ChannelId,
    sources: [Source; 5],
    mixes: [Vec<Stereo>; 3],
    buses: [Bus; 3],
    pub(crate) stats: AudioStats,
    previous_index: Option<u64>,
}

impl AudioProcessor {
    /// # Errors
    /// Returns an error if the fixed-size sinc resampler cannot be prepared.
    pub fn new(fps: FrameRate, pool: FramePool) -> Result<Self, MediaError> {
        let lane = || Lane::new(fps, 48_000);
        Ok(Self {
            lanes: [lane()?, lane()?, lane()?, lane()?, lane()?],
            pool,
            fps,
            config: AudioConfig::default(),
            program: ChannelId::ALL[0],
            sources: std::array::from_fn(|_| Source {
                previous: Route::default(),
                held: [0.0; 2],
            }),
            mixes: std::array::from_fn(|_| vec![[0.0; 2]; fps.samples_per_frame_48k()]),
            buses: std::array::from_fn(|_| Bus {
                gain: 1.0,
                meter: Loudness::new(),
            }),
            stats: AudioStats::default(),
            previous_index: None,
        })
    }

    pub fn configure(&mut self, config: AudioConfig) {
        self.config = config;
    }

    #[must_use]
    pub fn stats(&self) -> AudioStats {
        self.stats
    }

    pub fn command(&mut self, cmd: ControlCommand) {
        match cmd {
            ControlCommand::Cut(id) => self.program = id,
            ControlCommand::ResetBusIntegratedLufs(id) => {
                self.buses[id.index()].meter.reset();
                self.stats.buses[id.index()].integrated_lufs = f32::NEG_INFINITY;
            }
            command => self.config.apply_command(&command),
        }
    }

    /// Feed an input clock nominally running at 48 kHz.
    pub fn push_stereo(&mut self, channel: ChannelId, frames: &[[f32; 2]]) {
        self.push_input(AudioInputId::Channel(channel), frames);
    }

    /// Feed a camera or a 48 kHz external source in synchronous sessions.
    pub fn push_input(&mut self, input: AudioInputId, frames: &[[f32; 2]]) {
        self.lanes[input.index()].push_samples(frames);
    }

    fn mix(&mut self, tick: ClockTick, active: [bool; 4], buses: usize) -> Result<(), MediaError> {
        let pts = i64::try_from(tick.frame_index)
            .ok()
            .and_then(|i| i.checked_mul(self.fps.pts_increment_90khz()));
        if pts != Some(tick.pts.0) || self.previous_index.is_some_and(|i| i >= tick.frame_index) {
            return Err(MediaError::InvalidConfig(
                "inconsistent audio clock tick".into(),
            ));
        }
        self.previous_index = Some(tick.frame_index);
        for mix in &mut self.mixes[..buses] {
            mix.fill([0.0; 2]);
        }
        self.stats.selected = None;
        for (index, lane) in self.lanes.iter_mut().enumerate() {
            if active.get(index).copied().unwrap_or(true) {
                lane.render()?;
            } else {
                lane.clear();
            }
            self.stats.inputs[index] = lane.stats;
            let cfg = self.config.inputs[index];
            let afv = cfg.afv && index < 4;
            let open = lane.stats.ready && (!afv || index == self.program.index());
            let route = Route {
                matrix: cfg.channel_matrix,
                gain: gain(cfg.gain_db, lane.stats.ready && !cfg.muted),
                sends: cfg.sends().map(|send| send && open),
            };
            if route.sends[0] && self.stats.selected.is_none() {
                self.stats.selected = Some(index);
            }
            let levels = self.sources[index].mix(lane, route, &mut self.mixes[..buses]);
            self.stats.sources[index] = AudioInputMetrics {
                levels,
                afv,
                sends: cfg.sends(),
            };
        }
        self.stats.ticks += 1;
        Ok(())
    }

    fn acquire(&self) -> Result<PooledBuffer, MediaError> {
        let required = self.fps.samples_per_frame_48k() * 8;
        let lease = self.pool.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let available = lease.len();
        if required > available {
            return Err(MediaError::BufferTooSmall {
                required,
                available,
            });
        }
        Ok(lease)
    }

    fn publish(
        &mut self,
        b: usize,
        tick: ClockTick,
        mut lease: PooledBuffer,
        loudness: bool,
    ) -> Result<AudioFrame, MediaError> {
        let cfg = self.config.buses[b];
        let mix = &mut self.mixes[b];
        let state = &mut self.buses[b];
        let target = gain(cfg.gain_db, !cfg.muted);
        let mut meter = Meter::default();
        for (i, (sample, bytes)) in mix
            .iter_mut()
            .zip(lease.as_mut_slice().chunks_exact_mut(8))
            .enumerate()
        {
            let t = ramp(i);
            let scale = state.gain * (1.0 - t) + target * t;
            for x in &mut *sample {
                *x = if scale == 0.0 || !x.is_finite() {
                    0.0
                } else {
                    *x * scale
                };
            }
            meter.sample(*sample);
            bytes[..4].copy_from_slice(&sample[0].to_le_bytes());
            bytes[4..].copy_from_slice(&sample[1].to_le_bytes());
        }
        state.gain = target;
        let levels = meter.levels(mix.len());
        self.stats.buses[b].levels = levels;
        if loudness {
            state.meter.process(mix, &mut self.stats.buses[b]);
        }
        if b == 0 {
            self.stats.levels = levels;
        }
        AudioFrame::new(
            lease.into_shared(),
            AudioFormat::STEREO_48K,
            mix.len(),
            tick.pts,
            tick.target_instant,
            tick.frame_index,
        )
    }

    /// Master-only compatibility mode for callers with single-frame pools.
    /// # Errors
    /// Rejects inconsistent clocks, invalid input and insufficient storage.
    pub fn render(&mut self, tick: ClockTick, active: [bool; 4]) -> Result<AudioFrame, MediaError> {
        self.mix(tick, active, 1)?;
        self.publish(0, tick, self.acquire()?, false)
    }

    /// Render synchronized Master, Bus A and Bus B on the same resampled grid.
    /// # Errors
    /// Rejects inconsistent clocks, invalid input and insufficient storage.
    pub fn render_buses(
        &mut self,
        tick: ClockTick,
        active: [bool; 4],
    ) -> Result<[AudioFrame; 3], MediaError> {
        self.mix(tick, active, 3)?;
        let leases = [self.acquire()?, self.acquire()?, self.acquire()?];
        let [m, a, b] = leases;
        Ok([
            self.publish(0, tick, m, true)?,
            self.publish(1, tick, a, true)?,
            self.publish(2, tick, b, true)?,
        ])
    }
}
