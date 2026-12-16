//! Per-output PCM routing. A route change borrows just one block from a
//! preallocated pool. Stable routes forward the original shared frame.
use skmix_config::OutputsConfig;
use skmix_core::{AudioBusId, AudioFrame, FramePool, MediaError, OutputId};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

#[derive(Clone)]
pub(super) struct Routes(Arc<[AtomicU8; 7]>);
impl Routes {
    pub fn new(cfg: &OutputsConfig) -> Self {
        Self(Arc::new(
            OutputId::ALL.map(|id| AtomicU8::new(cfg.audio_bus(id) as u8)),
        ))
    }
    pub fn set(&self, id: OutputId, bus: AudioBusId) {
        self.0[id.index()].store(bus as u8, Ordering::Release);
    }
    fn get(&self, id: OutputId) -> AudioBusId {
        AudioBusId::ALL[usize::from(self.0[id.index()].load(Ordering::Acquire))]
    }
}

pub(super) struct Ramp {
    pool: FramePool,
    current: Option<AudioBusId>,
    routes: Routes,
    id: OutputId,
}

impl Ramp {
    pub fn new(id: OutputId, routes: &Routes) -> Self {
        Self {
            pool: FramePool::new("output-bus-ramp", 16, 1920 * 8),
            current: None,
            routes: routes.clone(),
            id,
        }
    }

    pub fn reset(&mut self) {
        self.current = None;
    }

    pub fn select(&mut self, mix: &[AudioFrame; 3]) -> Result<AudioFrame, MediaError> {
        let bus = self.routes.get(self.id);
        let frame = &mix[bus.index()];
        let previous = self.current.unwrap_or(bus);
        if previous == bus {
            self.current = Some(bus);
            return Ok(frame.clone());
        }
        let old = &mix[previous.index()];
        let size = frame
            .num_samples_per_channel
            .checked_mul(8)
            .ok_or(MediaError::InvalidAudioFormat)?;
        if old.pts != frame.pts
            || frame.num_samples_per_channel < 240
            || old.num_samples_per_channel != frame.num_samples_per_channel
        {
            return Err(MediaError::InvalidAudioFormat);
        }
        let mut lease = self.pool.try_acquire().ok_or(MediaError::QueueFull)?;
        let samples = lease
            .as_mut_slice()
            .get_mut(..size)
            .ok_or(MediaError::InvalidAudioFormat)?;
        let a = old
            .buffer
            .as_slice()
            .get(..size)
            .ok_or(MediaError::InvalidAudioFormat)?;
        let b = frame
            .buffer
            .as_slice()
            .get(..size)
            .ok_or(MediaError::InvalidAudioFormat)?;
        crossfade(samples, a, b);
        let mut block = frame.clone();
        block.buffer = lease.into_shared();
        self.current = Some(bus);
        Ok(block)
    }
}

fn crossfade(out: &mut [u8], from: &[u8], to: &[u8]) {
    const RAMP: u16 = 240;
    let end = usize::from(RAMP) * 8;
    for ((a, b), (dst, n)) in from
        .chunks_exact(4)
        .zip(to.chunks_exact(4))
        .zip(out.chunks_exact_mut(4).zip(0..RAMP * 2))
    {
        let read = |v: &[u8]| f32::from_le_bytes([v[0], v[1], v[2], v[3]]);
        let weight = f32::from(n / 2) / f32::from(RAMP - 1);
        let value = read(a) * (1.0 - weight) + read(b) * weight;
        dst.copy_from_slice(&value.to_le_bytes());
    }
    out[end..].copy_from_slice(&to[end..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::{AudioFormat, Pts90k};
    use std::time::Instant;

    #[test]
    fn raw_switch_uses_one_block_with_smooth_endpoints_and_no_crossfeed() {
        let pool = FramePool::new("mix", 3, 800 * 8);
        let routes = Routes::new(&skmix_config::AppConfig::default().outputs);
        let [mut ndi, mut sdi, mut hdmi] =
            [OutputId::Ndi, OutputId::Sdi, OutputId::Hdmi].map(|id| Ramp::new(id, &routes));
        let mix = [-0.8_f32, 0.8, 0.2].map(|value| {
            let mut lease = pool.try_acquire().unwrap();
            for dst in lease.as_mut_slice().chunks_exact_mut(4) {
                dst.copy_from_slice(&value.to_le_bytes());
            }
            AudioFrame::new(
                lease.into_shared(),
                AudioFormat::STEREO_48K,
                800,
                Pts90k(3000),
                Instant::now(),
                2,
            )
            .unwrap()
        });
        routes.set(OutputId::Hdmi, AudioBusId::BusB);
        assert!(Arc::ptr_eq(
            &ndi.select(&mix).unwrap().buffer,
            &mix[0].buffer
        ));
        routes.set(OutputId::Ndi, AudioBusId::BusA);
        {
            let frame = ndi.select(&mix).unwrap();
            assert_eq!(frame.pts, mix[0].pts);
            let samples: Vec<_> = frame.buffer.as_slice()[..6400]
                .chunks_exact(4)
                .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
                .collect();
            assert!((samples[0] + 0.8).abs() < f32::EPSILON);
            assert!(samples[478..]
                .iter()
                .all(|v| (*v - 0.8).abs() < f32::EPSILON));
            assert!(samples.windows(3).all(|s| (s[2] - s[0]).abs() < 0.007));
            assert!(samples
                .chunks_exact(2)
                .all(|s| s[0].to_bits() == s[1].to_bits()));
        }
        assert_eq!(ndi.pool.stats().in_use, 0);
        for (r, expected) in [(&mut ndi, 1), (&mut sdi, 0), (&mut hdmi, 2)] {
            assert!(Arc::ptr_eq(
                &r.select(&mix).unwrap().buffer,
                &mix[expected].buffer
            ));
        }
    }

    fn tone(hz: f64, index: u16) -> f64 {
        std::f64::consts::TAU * hz * f64::from(index) / 48_000.0
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn simultaneous_raw_outputs_isolate_three_stereo_tones() {
        let routes = Routes::new(&skmix_config::AppConfig::default().outputs);
        let mut sinks =
            [OutputId::Ndi, OutputId::Sdi, OutputId::Hdmi].map(|id| Ramp::new(id, &routes));
        for (r, bus) in sinks.iter().zip(AudioBusId::ALL) {
            routes.set(r.id, bus);
        }
        let pool = FramePool::new("tones", 3, 800 * 8);
        let hz = [1000.0, 440.0, 2000.0];
        let mut projection = [[[[0.0_f64; 2]; 3]; 2]; 3];
        // Six 60p blocks = 100 ms, an integral number of cycles at each frequency.
        for n in 0u16..6 {
            let mix = hz.map(|freq| {
                let mut pcm = pool.try_acquire().unwrap();
                for (p, i) in pcm.as_mut_slice().chunks_exact_mut(8).zip(0..800) {
                    let sample = (tone(freq, n * 800 + i).sin() * 0.5) as f32;
                    p[..4].copy_from_slice(&sample.to_le_bytes());
                    p[4..].copy_from_slice(&(-sample).to_le_bytes());
                }
                AudioFrame::new(
                    pcm.into_shared(),
                    AudioFormat::STEREO_48K,
                    800,
                    Pts90k(i64::from(n) * 1500),
                    Instant::now(),
                    u64::from(n),
                )
                .unwrap()
            });
            for (sink, channels) in sinks.iter_mut().zip(&mut projection) {
                let frame = sink.select(&mix).unwrap();
                for (pair, i) in frame.buffer.as_slice().chunks_exact(8).zip(0..800) {
                    for (ch, bytes) in channels.iter_mut().zip(pair.chunks_exact(4)) {
                        let value = f64::from(f32::from_le_bytes(bytes.try_into().unwrap()));
                        for ([s, c], freq) in ch.iter_mut().zip(hz) {
                            let (sin, cos) = tone(freq, n * 800 + i).sin_cos();
                            *s += value * sin;
                            *c += value * cos;
                        }
                    }
                }
            }
        }
        for (target, signal) in projection.into_iter().enumerate() {
            for (side, ch) in signal.into_iter().enumerate() {
                let [sin, cos] = ch[target];
                assert!((sin - [1200.0, -1200.0][side]).abs() < 0.001 && cos.abs() < 0.001);
                for (other, [s, c]) in ch.into_iter().enumerate() {
                    if other != target {
                        let db = 20.0 * (s.hypot(c) / sin.hypot(cos)).log10();
                        println!(
                            "bus={target} channel={side} rejected={}Hz leak={db:.2}dB",
                            hz[other]
                        );
                        assert!(db < -90.0);
                    }
                }
            }
        }
    }
}
