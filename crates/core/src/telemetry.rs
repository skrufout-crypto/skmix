//! Engine to GUI telemetry. No callbacks or I/O while holding a lock.

use std::{mem, sync::Arc};

use parking_lot::RwLock;

use crate::{
    clock::ClockStats,
    media::{ChannelId, FrameRate, VideoFormat},
    pipeline::SlotStats,
    pool::PoolStats,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputStatus {
    Idle,
    Connecting,
    Active { format: VideoFormat },
    SignalLost,
    Reconnecting { attempt: u32 },
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputId {
    Rtmp1,
    Rtmp2,
    Recorder,
    Srt,
    Ndi,
    Sdi,
    Hdmi,
}

impl OutputId {
    pub const ALL: [Self; 7] = [
        Self::Rtmp1,
        Self::Rtmp2,
        Self::Recorder,
        Self::Srt,
        Self::Ndi,
        Self::Sdi,
        Self::Hdmi,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputStatus {
    Stopped,
    Starting,
    Running,
    Reconnecting { attempt: u32 },
    Error(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct InputMetrics {
    pub fps: f64,
    pub video: SlotStats,
    pub audio_drops: u64,
    pub reconnects: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputMetrics {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub bitrate_bps: u64,
    pub queued: usize,
    pub dropped_count: u64,
    pub reconnects: u64,
}

/// Both arrays are ordered left, right. Negative infinity represents silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioLevels {
    pub peak_dbfs: [f32; 2],
    pub rms_dbfs: [f32; 2],
}

impl Default for AudioLevels {
    fn default() -> Self {
        Self {
            peak_dbfs: [f32::NEG_INFINITY; 2],
            rms_dbfs: [f32::NEG_INFINITY; 2],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolMetrics {
    pub inputs: [PoolStats; 4],
    pub v210_inputs: [PoolStats; 4],
    pub program_v210: PoolStats,
    pub program_nv12: PoolStats,
    pub program_uyvy: PoolStats,
    pub audio: PoolStats,
}

/// CPU wall time covers the nonblocking render step and readback of earlier
/// submissions. GPU elapsed time is optional on devices without timestamp queries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MixerMetrics {
    pub cpu_ns: u64,
    pub gpu_ns: Option<u64>,
    pub cpu_p99_ns: u64,
    pub gpu_p99_ns: Option<u64>,
    pub program_drops: u64,
    pub audio_output_drops: u64,
    pub slates: [bool; 4],
    pub uploads: [u64; 4],
    pub repeats: [u64; 4],
    pub input_gaps: [u64; 4],
    pub slot_contention: [u64; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySnapshot {
    pub mixer: MixerMetrics,
    pub program: ChannelId,
    pub clock: ClockStats,
    pub actual_fps: f64,
    pub jitter_p99_us: u64,
    pub inputs: [(InputStatus, InputMetrics); 4],
    pub outputs: [(OutputStatus, OutputMetrics); 7],
    pub audio: AudioLevels,
    pub pools: PoolMetrics,
}

impl TelemetrySnapshot {
    #[must_use]
    pub fn new(program: ChannelId, fps: FrameRate) -> Self {
        Self {
            mixer: MixerMetrics::default(),
            program,
            clock: ClockStats::new(fps),
            actual_fps: 0.0,
            jitter_p99_us: 0,
            inputs: ChannelId::ALL.map(|_| (InputStatus::Idle, InputMetrics::default())),
            outputs: OutputId::ALL.map(|_| (OutputStatus::Stopped, OutputMetrics::default())),
            audio: AudioLevels::default(),
            pools: PoolMetrics::default(),
        }
    }
}

/// Engine publishes by moving a whole value. GUI clones a snapshot before drawing.
#[derive(Debug, Clone)]
pub struct Telemetry(Arc<RwLock<TelemetrySnapshot>>);

impl Telemetry {
    #[must_use]
    pub fn new(initial: TelemetrySnapshot) -> Self {
        Self(Arc::new(RwLock::new(initial)))
    }

    pub fn publish(&self, next: TelemetrySnapshot) {
        let old = mem::replace(&mut *self.0.write(), next);
        drop(old);
    }

    #[must_use]
    pub fn snapshot(&self) -> TelemetrySnapshot {
        self.0.read().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_values_are_consistent_and_independent() {
        let initial = TelemetrySnapshot::new(ChannelId::ALL[0], FrameRate::Fps60);
        let gui = Telemetry::new(initial.clone());
        let engine = gui.clone();
        let mut next = initial.clone();
        next.program = ChannelId::ALL[2];
        next.inputs[next.program.index()].0 = InputStatus::SignalLost;
        for (index, id) in OutputId::ALL.into_iter().enumerate() {
            assert_eq!(id.index(), index);
            next.outputs[id.index()].0 = OutputStatus::Running;
        }
        let expected = next.clone();
        let before = gui.snapshot();
        std::thread::spawn(move || engine.publish(next))
            .join()
            .unwrap();
        assert_eq!(before, initial);
        assert_eq!(gui.snapshot(), expected);
    }
}
