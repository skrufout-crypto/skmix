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

/// Processing times exclude muxers and socket operations. The two lanes are
/// the shared live encoder and the optional independent recording encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EncodeMetrics {
    pub backend: Option<&'static str>,
    pub audio_codec: Option<&'static str>,
    pub avg_ms: f64,
    pub p99_ms: f64,
    pub bitrate_kbps: u64,
    pub dropped_video: u64,
    pub dropped_audio: u64,
    pub clipped_samples: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingMetrics {
    pub path: Option<std::path::PathBuf>,
    pub duration_ms: u64,
    pub bytes: u64,
    pub free_bytes: u64,
    pub low_space: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TransportMetrics {
    pub rtt_ms: f64,
    pub loss_pct: f64,
    pub mbps: f64,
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
    /// Number of GPU-to-host frame transfers submitted per format.
    pub nv12_readbacks: u64,
    pub uyvy_readbacks: u64,
    pub audio_output_drops: u64,
    pub slates: [bool; 4],
    pub uploads: [u64; 4],
    pub repeats: [u64; 4],
    pub input_gaps: [u64; 4],
    pub slot_contention: [u64; 4],
}

/// Only encoder flags can appear here. No destinations or credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectiveEncodeProfile {
    pub backend: &'static str,
    pub preset: String,
    pub downgraded: Vec<&'static str>,
    pub options: Vec<(&'static str, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitrateReconfigMode {
    InPlace,
    HotSwap,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySnapshot {
    pub target_stream_bitrate_kbps: u32,
    pub actual_stream_bitrate_kbps: u32,
    pub effective_stream_backend: Option<Arc<EffectiveEncodeProfile>>,
    pub bitrate_reconfig_mode: Option<BitrateReconfigMode>,
    pub bitrate_changes_count: u64,
    pub bitrate_reconfig_failures: u64,
    pub bitrate_reconfig_pending: bool,
    pub target_record_bitrate_kbps: u32,
    pub actual_record_bitrate_kbps: u32,
    pub effective_record_backend: Option<Arc<EffectiveEncodeProfile>>,
    pub record_bitrate_reconfig_mode: Option<BitrateReconfigMode>,
    pub record_bitrate_changes_count: u64,
    pub record_bitrate_reconfig_failures: u64,
    pub record_bitrate_reconfig_pending: bool,
    pub encoders: [EncodeMetrics; 2],
    pub recording: RecordingMetrics,
    pub srt: TransportMetrics,
    pub sdi_drift_corrections: u64,
    pub mixer: MixerMetrics,
    pub program: ChannelId,
    pub clock: ClockStats,
    pub actual_fps: f64,
    pub jitter_p99_us: u64,
    pub inputs: [(InputStatus, InputMetrics); 4],
    pub outputs: [(OutputStatus, OutputMetrics); 7],
    pub audio: AudioLevels,
    pub audio_inputs: [crate::AudioInputMetrics; 5],
    pub audio_buses: [crate::AudioBusMetrics; 3],
    pub active_video_encoders: u8,
    pub active_aac_encoders: u8,
    pub audio_process_ns: u64,
    pub pools: PoolMetrics,
}

impl TelemetrySnapshot {
    #[must_use]
    pub fn new(program: ChannelId, fps: FrameRate) -> Self {
        Self {
            target_stream_bitrate_kbps: 0,
            actual_stream_bitrate_kbps: 0,
            effective_stream_backend: None,
            bitrate_reconfig_mode: None,
            bitrate_changes_count: 0,
            bitrate_reconfig_failures: 0,
            bitrate_reconfig_pending: false,
            target_record_bitrate_kbps: 0,
            actual_record_bitrate_kbps: 0,
            effective_record_backend: None,
            record_bitrate_reconfig_mode: None,
            record_bitrate_changes_count: 0,
            record_bitrate_reconfig_failures: 0,
            record_bitrate_reconfig_pending: false,
            encoders: [EncodeMetrics::default(); 2],
            recording: RecordingMetrics::default(),
            srt: TransportMetrics::default(),
            sdi_drift_corrections: 0,
            mixer: MixerMetrics::default(),
            program,
            clock: ClockStats::new(fps),
            actual_fps: 0.0,
            jitter_p99_us: 0,
            inputs: ChannelId::ALL.map(|_| (InputStatus::Idle, InputMetrics::default())),
            outputs: OutputId::ALL.map(|_| (OutputStatus::Stopped, OutputMetrics::default())),
            audio: AudioLevels::default(),
            audio_inputs: [crate::AudioInputMetrics::default(); 5],
            audio_buses: [crate::AudioBusMetrics::default(); 3],
            active_video_encoders: 0,
            active_aac_encoders: 0,
            audio_process_ns: 0,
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
