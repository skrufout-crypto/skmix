//! One asynchronous clock domain. The FIFO is counted in stereo frames,
//! never bytes. The controller samples its residual fill after each pull.
use rubato::{
    Resampler, SincFixedOut, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use skmix_core::{AudioFormat, AudioFrame, FrameRate, MediaError};
use std::collections::VecDeque;

pub const TARGET_MS: f64 = 36.0;
const TAPS: usize = 128;
const MAX_CORRECTION: f64 = 0.002;
const SLEW_PER_SECOND: f64 = 600.0e-6;
pub(crate) type Stereo = [f32; 2];

#[derive(Debug, Clone, Copy, Default)]
pub struct LaneStats {
    /// Input clock frequency before conversion.
    pub input_hz: u32,
    /// Remaining FIFO, excluding the current output block and FIR history.
    pub buffered_ms: f64,
    /// Actual output/input sample ratio commanded for the end of the block.
    pub ratio: f64,
    pub underruns: u64,
    pub overruns: u64,
    pub consumed: u64,
    pub ready: bool,
}

#[derive(Default)]
struct Controller {
    filtered: f64,
    integral: f64,
    correction: f64,
}

impl Controller {
    fn update(&mut self, error_seconds: f64, dt: f64) {
        // A fuller FIFO requires MORE input per output. Low-pass packet
        // boundaries before the PI loop. Prevent windup at BOTH the amplitude
        // and slew limits, especially after a 40 ms packet arrives early.
        self.filtered += dt / (0.25 + dt) * (error_seconds - self.filtered);
        let p = 0.65 * self.filtered;
        let step = SLEW_PER_SECOND * dt;
        let wanted = self.integral + 0.12 * dt * self.filtered;
        let allowed =
            (p + wanted).abs() <= MAX_CORRECTION && (p + wanted - self.correction).abs() <= step;
        if allowed || wanted.abs() < self.integral.abs() {
            self.integral = wanted;
        }
        let delta = (p + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION) - self.correction;
        // Rubato additionally ramps between ratios across the entire block.
        self.correction += delta.clamp(-step, step);
    }
}

pub(crate) struct Lane {
    fifo: VecDeque<Stereo>,
    resampler: SincFixedOut<f32>,
    input: [Vec<f32>; 2],
    output: [Vec<f32>; 2],
    control: Controller,
    target: usize,
    dt: f64,
    pub(crate) stats: LaneStats,
}

impl Lane {
    pub(crate) fn new(fps: FrameRate, rate: u32) -> Result<Self, MediaError> {
        if !(8_000..=384_000).contains(&rate) {
            return Err(MediaError::InvalidAudioFormat);
        }
        let nominal = 48_000.0 / f64::from(rate);
        let n = fps.samples_per_frame_48k();
        let params = SincInterpolationParameters {
            sinc_len: TAPS,
            f_cutoff: 0.94,
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        // Ratio limits in rubato are reciprocal. Reserve slightly more
        // workspace than needed to accommodate the full negative excursion.
        let resampler = SincFixedOut::new(nominal, 1.003, params, n, 2)
            .map_err(|_| MediaError::InvalidAudioFormat)?;
        Ok(Self {
            fifo: VecDeque::with_capacity(rate as usize / 4),
            input: std::array::from_fn(|_| vec![0.0; resampler.input_frames_max()]),
            output: std::array::from_fn(|_| vec![0.0; n]),
            resampler,
            control: Controller::default(),
            target: (rate as usize * 36 + 500) / 1000,
            dt: 1.0 / f64::from(fps.fps_num()),
            stats: LaneStats {
                ratio: nominal,
                input_hz: rate,
                ..LaneStats::default()
            },
        })
    }

    fn push(&mut self, sample: Stereo) {
        if self.fifo.len() == self.fifo.capacity() {
            self.stats.overruns += 1;
            self.clear();
        }
        self.fifo
            .push_back(sample.map(|v| if v.is_finite() { v } else { 0.0 }));
    }

    pub(crate) fn push_samples(&mut self, data: &[Stereo]) {
        for &sample in data {
            self.push(sample);
        }
    }

    pub(crate) fn push_frame(&mut self, frame: &AudioFrame) -> Result<(), MediaError> {
        if frame.format != AudioFormat::STEREO_48K {
            return Err(MediaError::InvalidAudioFormat);
        }
        let bytes = frame
            .num_samples_per_channel
            .checked_mul(8)
            .ok_or(MediaError::SizeOverflow)?;
        let data = frame
            .buffer
            .as_slice()
            .get(..bytes)
            .ok_or(MediaError::InvalidAudioFormat)?;
        for pair in data.chunks_exact(8) {
            self.push([
                f32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]),
                f32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]),
            ]);
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        if self.stats.ready {
            self.resampler.reset();
        }
        self.fifo.clear();
        self.stats.ready = false;
        self.stats.buffered_ms = 0.0;
        self.stats.ratio = 48_000.0 / f64::from(self.stats.input_hz);
        self.control = Controller::default();
    }

    fn fill_ms(&self) -> f64 {
        let samples = u32::try_from(self.fifo.len()).expect("FIFO bounded to 250 ms");
        f64::from(samples) * 1000.0 / f64::from(self.stats.input_hz)
    }

    pub(crate) fn render(&mut self) -> Result<(), MediaError> {
        if !self.stats.ready {
            self.stats.buffered_ms = self.fill_ms();
            if self.fifo.len() < self.target + self.resampler.input_frames_next() {
                return Ok(());
            }
        }
        let nominal = 48_000.0 / f64::from(self.stats.input_hz);
        let ratio = nominal * (1.0 - self.control.correction);
        self.resampler
            .set_resample_ratio(ratio, true)
            .map_err(|_| MediaError::InvalidAudioFormat)?;
        let need = self.resampler.input_frames_next();
        if self.fifo.len() < need {
            self.stats.underruns += 1;
            self.clear();
            return Ok(());
        }
        for (i, [left, right]) in self.fifo.drain(..need).enumerate() {
            self.input[0][i] = left;
            self.input[1][i] = right;
        }
        let (used, _) = self
            .resampler
            .process_into_buffer(&self.input, &mut self.output, None)
            .map_err(|_| MediaError::InvalidAudioFormat)?;
        self.stats.ready = true;
        self.stats.consumed += used as u64;
        self.stats.ratio = ratio;
        self.stats.buffered_ms = self.fill_ms();
        self.control
            .update((self.stats.buffered_ms - TARGET_MS) * 0.001, self.dt);
        Ok(())
    }

    pub(crate) fn sample(&self, index: usize) -> Stereo {
        [self.output[0][index], self.output[1][index]]
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_recovers_after_a_whole_packet_phase_step() {
        for fps in FrameRate::ALL {
            let dt = 1.0 / f64::from(fps.fps_num());
            for mut error in [0.040, -0.020] {
                let mut control = Controller::default();
                for _ in 0..(90 * fps.fps_num()) {
                    let before = control.correction;
                    control.update(error, dt);
                    assert!(
                        (before - control.correction).abs() <= dt * SLEW_PER_SECOND + f64::EPSILON
                    );
                    assert!(control.correction.abs() <= MAX_CORRECTION);
                    error += dt * (100.0e-6 - control.correction);
                }
                assert!(error.abs() < 1e-5, "phase: {error}");
                assert!((control.correction - 100.0e-6).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn count_only_real_underflows_and_reprime_cleanly_after_an_overrun() {
        let mut lane = Lane::new(FrameRate::Fps50, 48_000).unwrap();
        lane.render().unwrap();
        assert_eq!(lane.stats.underruns, 0);
        lane.push_samples(&vec![[0.25; 2]; 2752]);
        lane.render().unwrap();
        assert!(lane.stats.ready);
        lane.render().unwrap();
        lane.render().unwrap();
        assert_eq!(lane.stats.underruns, 1);
        assert!(!lane.stats.ready);
        let capacity = lane.fifo.capacity();
        for _ in 0..capacity {
            lane.push([0.75; 2]);
        }
        lane.push_samples(&vec![[0.0; 2]; 2752]);
        lane.render().unwrap();
        assert_eq!(lane.stats.overruns, 1);
        assert!(lane.stats.ready);
        assert!(lane.output.iter().flatten().all(|s| s.abs() < f32::EPSILON));
    }
}
