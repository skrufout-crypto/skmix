//! Adapter boundaries. Run blocking device and output calls on their own OS threads.

use std::{
    mem,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::RwLock;

use crate::{
    error::MediaError,
    media::{AudioFrame, ChannelId, EncodedPacket, VideoFrame},
    pipeline::LatestFrameSlot,
    telemetry::{InputStatus, OutputId},
    AudioBusId, AudioInputId, ChannelMatrix2x2,
};

#[derive(Debug, Clone)]
pub enum AudioSourceSelect {
    Channel(ChannelId),
    AudioFollowVideo,
    ExternalCpal,
}

#[derive(Debug, Clone)]
pub enum ControlCommand {
    Cut(ChannelId),
    SetAudioSource(AudioSourceSelect),
    SetAudioGainDb(f32),
    SetAudioMute(bool),
    SetInputChannelMatrix(AudioInputId, ChannelMatrix2x2),
    SetInputBusSend(AudioInputId, AudioBusId, bool),
    SetInputGainDb(AudioInputId, f32),
    SetInputMute(AudioInputId, bool),
    SetInputAfv(AudioInputId, bool),
    SetBusGainDb(AudioBusId, f32),
    SetBusMute(AudioBusId, bool),
    ResetBusIntegratedLufs(AudioBusId),
    SetOutputAudioBus(OutputId, AudioBusId),
    StartOutput(OutputId),
    StopOutput(OutputId),
    RequestEncoderKeyframe,
    /// Reconfigure the shared video lane only. Audio and output routes stay live.
    SetStreamBitrateKbps(u32),
    /// Change the independent recorder. Shared recording follows the stream.
    SetRecordBitrateKbps(u32),
}

#[derive(Debug, Clone)]
pub struct InputSender {
    video: LatestFrameSlot<VideoFrame>,
    audio: Sender<AudioFrame>,
    status: Arc<RwLock<InputStatus>>,
    audio_drops: Arc<AtomicU64>,
}

/// Stop the worker and release all senders at shutdown. A disconnected
/// bounded FIFO can retain unread audio until both endpoints are dropped.
#[derive(Debug)]
pub struct InputReceiver {
    pub video: LatestFrameSlot<VideoFrame>,
    pub audio: Receiver<AudioFrame>,
    status: Arc<RwLock<InputStatus>>,
    audio_drops: Arc<AtomicU64>,
}

impl InputSender {
    /// Create one independent lane per capture device.
    ///
    /// # Panics
    /// The audio FIFO must hold at least one frame.
    #[must_use]
    pub fn new(audio_capacity: usize) -> (Self, InputReceiver) {
        assert!(audio_capacity > 0);
        let (tx, rx) = bounded(audio_capacity);
        let sender = Self {
            video: LatestFrameSlot::new(),
            audio: tx,
            status: Arc::new(RwLock::new(InputStatus::Idle)),
            audio_drops: Arc::new(AtomicU64::new(0)),
        };
        let receiver = InputReceiver {
            video: sender.video.clone(),
            audio: rx,
            status: Arc::clone(&sender.status),
            audio_drops: Arc::clone(&sender.audio_drops),
        };
        (sender, receiver)
    }

    pub fn push_video(&self, frame: VideoFrame) {
        self.video.push(frame);
    }

    /// File workers only. A matching or faster mixer may consume a pending
    /// frame for at most two project intervals. Never use on a capture callback.
    pub fn push_file_video(&self, frame: VideoFrame) {
        let rate = frame.format.source_fps;
        self.video.push_file(frame, rate);
    }

    /// Nonblocking publication for real-time device callbacks.
    /// Returns false and releases the frame if the slot is being read.
    #[must_use]
    pub fn try_push_video(&self, frame: VideoFrame) -> bool {
        self.video.try_push(frame)
    }

    /// # Errors
    /// Drops the new audio block if full or disconnected. Never waits for space.
    pub fn try_push_audio(&self, frame: AudioFrame) -> Result<(), MediaError> {
        self.audio.try_send(frame).map_err(|error| {
            self.audio_drops.fetch_add(1, Ordering::Relaxed);
            match error {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            }
        })
    }

    pub fn set_status(&self, status: InputStatus) {
        let old = mem::replace(&mut *self.status.write(), status);
        drop(old);
    }
}

impl InputReceiver {
    #[must_use]
    pub fn status(&self) -> InputStatus {
        self.status.read().clone()
    }

    #[must_use]
    pub fn audio_drops(&self) -> u64 {
        self.audio_drops.load(Ordering::Relaxed)
    }
}

pub trait VideoInput: Send {
    fn channel(&self) -> ChannelId;

    /// Start capture and return once the worker owns its sender.
    /// # Errors
    /// Returns startup or configuration errors.
    fn start(&mut self, sender: InputSender) -> Result<(), MediaError>;

    /// Stop callbacks and join the worker before releasing its buffers.
    /// # Errors
    /// Returns shutdown or device errors.
    fn stop(&mut self) -> Result<(), MediaError>;
}

pub trait EncodedOutput: Send {
    fn id(&self) -> OutputId;
    /// # Errors
    /// Returns connection or muxer initialization errors.
    fn start(&mut self) -> Result<(), MediaError>;
    /// # Errors
    /// Returns transport or muxing errors. Called on this output's worker only.
    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<(), MediaError>;
    /// # Errors
    /// Returns flush or finalization errors.
    fn stop(&mut self) -> Result<(), MediaError>;
}

pub trait RawVideoOutput: Send {
    fn id(&self) -> OutputId;
    /// # Errors
    /// Returns connection or device initialization errors.
    fn start(&mut self) -> Result<(), MediaError>;
    /// # Errors
    /// Returns format or device errors. Both frames refer to the same program tick.
    fn write_frame(&mut self, video: &VideoFrame, audio: &AudioFrame) -> Result<(), MediaError>;
    /// # Errors
    /// Returns flush or shutdown errors.
    fn stop(&mut self) -> Result<(), MediaError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioFormat, FramePool, Pts90k};
    use std::time::Instant;

    #[test]
    fn audio_pressure_does_not_block_status_or_hold_failed_blocks() {
        let pool = FramePool::new("audio", 2, 8);
        let block = || {
            AudioFrame::new(
                pool.try_acquire_shared().unwrap(),
                AudioFormat::STEREO_48K,
                1,
                Pts90k(0),
                Instant::now(),
                0,
            )
            .unwrap()
        };
        let (tx, rx) = InputSender::new(1);
        assert_eq!(rx.status(), InputStatus::Idle);
        tx.try_push_audio(block()).unwrap();
        assert!(matches!(
            tx.try_push_audio(block()),
            Err(MediaError::QueueFull)
        ));
        tx.set_status(InputStatus::SignalLost);
        assert_eq!(rx.audio_drops(), 1);
        assert_eq!(rx.status(), InputStatus::SignalLost);
        assert_eq!(pool.stats().in_use, 1);
        drop(rx.audio.try_recv().unwrap());
        assert_eq!(pool.stats().in_use, 0);
        drop(rx);
        assert!(matches!(
            tx.try_push_audio(block()),
            Err(MediaError::Disconnected)
        ));
        assert_eq!(pool.stats().in_use, 0);

        // Shutdown with unread audio also returns every lease once both
        // endpoints are released, independent of their destruction order.
        let (tx, rx) = InputSender::new(1);
        tx.try_push_audio(block()).unwrap();
        drop(rx);
        drop(tx);
        assert_eq!(pool.stats().in_use, 0);
    }
}
