use crate::lane::{Lane, LaneStats, Stereo};
use skmix_core::{
    AudioFormat, AudioFrame, AudioLevels, AudioSourceSelect, ChannelId, ClockTick, ControlCommand,
    FramePool, FrameRate, MediaError, TelemetrySnapshot,
};

/// Exactly 5 ms at 48 kHz, independent of the selected project frame rate.
pub const RAMP_SAMPLES: usize = 240;

#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStats {
    pub ticks: u64,
    pub output_drops: u64,
    pub levels: AudioLevels,
    /// Camera lanes 0–3 followed by the external audio device.
    pub inputs: [LaneStats; 5],
    /// The audible route before mute, or None if priming or lost.
    pub selected: Option<usize>,
}

impl AudioStats {
    pub fn write_telemetry(&self, snapshot: &mut TelemetrySnapshot) {
        snapshot.audio = self.levels;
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

struct Selector {
    program: ChannelId,
    source: AudioSourceSelect,
    gain: f32,
    mute: bool,
    previous_gain: f32,
    previous_source: Option<usize>,
    held: Stereo,
}

impl Default for Selector {
    fn default() -> Self {
        Self {
            program: ChannelId::ALL[0],
            source: AudioSourceSelect::AudioFollowVideo,
            gain: 1.0,
            mute: false,
            previous_gain: 1.0,
            previous_source: None,
            held: [0.0; 2],
        }
    }
}

impl Selector {
    fn index(&self) -> usize {
        match self.source {
            AudioSourceSelect::AudioFollowVideo => self.program.index(),
            AudioSourceSelect::Channel(id) => id.index(),
            AudioSourceSelect::ExternalCpal => 4,
        }
    }

    fn command(&mut self, cmd: ControlCommand) {
        match cmd {
            ControlCommand::Cut(id) => self.program = id,
            ControlCommand::SetAudioSource(source) => self.source = source,
            ControlCommand::SetAudioMute(mute) => self.mute = mute,
            ControlCommand::SetAudioGainDb(db) if db.is_finite() => {
                self.gain = 10.0_f32.powf(db.clamp(-60.0, 12.0) / 20.0);
            }
            _ => {}
        }
    }

    fn write(&mut self, output: &mut [u8], lanes: &[Lane; 5], selected: Option<usize>) -> Meter {
        let mut meter = Meter::default();
        let final_gain = if self.mute { 0.0 } else { self.gain };
        let held = self.held;
        for (i, bytes) in output.chunks_exact_mut(8).enumerate() {
            let mut stereo = selected.map_or([0.0; 2], |index| lanes[index].sample(i));
            let gain = if i < RAMP_SAMPLES {
                let t = f32::from(u16::try_from(i + 1).expect("5 ms ramp")) / 240.0;
                if self.previous_source != selected {
                    // A lost source has no next samples. Decay the last
                    // observed value instead of replaying stale audio.
                    let old = match self.previous_source {
                        Some(id) if lanes[id].stats.ready => lanes[id].sample(i),
                        Some(_) => held,
                        None => [0.0; 2],
                    };
                    for ch in 0..2 {
                        stereo[ch] = old[ch] * (1.0 - t) + stereo[ch] * t;
                    }
                }
                self.previous_gain * (1.0 - t) + final_gain * t
            } else {
                final_gain
            };
            self.held = stereo;
            let values = if gain == 0.0 {
                [0.0; 2]
            } else {
                stereo.map(|s| s * gain)
            };
            meter.sample(values);
            bytes[..4].copy_from_slice(&values[0].to_le_bytes());
            bytes[4..].copy_from_slice(&values[1].to_le_bytes());
        }
        self.previous_source = selected;
        self.previous_gain = final_gain;
        meter
    }
}

/// Synchronous signal path shared by the OS worker and deterministic offline runs.
pub struct AudioProcessor {
    pub(crate) lanes: [Lane; 5],
    pool: FramePool,
    fps: FrameRate,
    selector: Selector,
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
            selector: Selector::default(),
            stats: AudioStats::default(),
            previous_index: None,
        })
    }

    #[must_use]
    pub fn stats(&self) -> AudioStats {
        self.stats
    }

    pub fn command(&mut self, cmd: ControlCommand) {
        self.selector.command(cmd);
    }

    /// Feed an input clock nominally running at 48 kHz.
    pub fn push_stereo(&mut self, channel: ChannelId, frames: &[[f32; 2]]) {
        self.lanes[channel.index()].push_samples(frames);
    }

    /// # Errors
    /// Rejects inconsistent or non-monotonic clock ticks, invalid input,
    /// an exhausted pool or a pool too small for one complete project block.
    pub fn render(&mut self, tick: ClockTick, active: [bool; 4]) -> Result<AudioFrame, MediaError> {
        let pts = i64::try_from(tick.frame_index)
            .ok()
            .and_then(|i| i.checked_mul(self.fps.pts_increment_90khz()));
        if pts != Some(tick.pts.0) || self.previous_index.is_some_and(|i| i >= tick.frame_index) {
            return Err(MediaError::InvalidConfig(
                "inconsistent audio clock tick".into(),
            ));
        }
        self.previous_index = Some(tick.frame_index);
        for (index, lane) in self.lanes.iter_mut().enumerate() {
            if active.get(index).copied().unwrap_or(true) {
                lane.render()?;
            } else {
                lane.clear();
            }
            self.stats.inputs[index] = lane.stats;
        }
        let index = self.selector.index();
        self.stats.selected = self.lanes[index].stats.ready.then_some(index);
        self.stats.ticks += 1;
        let count = self.fps.samples_per_frame_48k();
        let required = count * 8;
        let mut lease = self.pool.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let available = lease.len();
        let bytes = lease
            .as_mut_slice()
            .get_mut(..required)
            .ok_or(MediaError::BufferTooSmall {
                required,
                available,
            })?;
        self.stats.levels = self
            .selector
            .write(bytes, &self.lanes, self.stats.selected)
            .levels(count);
        AudioFrame::new(
            lease.into_shared(),
            AudioFormat::STEREO_48K,
            count,
            tick.pts,
            tick.target_instant,
            tick.frame_index,
        )
    }
}
