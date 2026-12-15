use crate::{AudioProcessor, AudioStats};
#[cfg(feature = "cpal")]
use crate::{CpalInput, CpalStats};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use skmix_core::{
    AudioFrame, AudioSourceSelect, ClockTick, ControlCommand, FramePool, FrameRate, MediaError,
};
use std::{
    sync::Arc,
    thread::{self, JoinHandle},
};

enum Request {
    Command(ControlCommand),
    Tick(ClockTick, [bool; 4]),
}

type Receivers = [Receiver<AudioFrame>; 4];

/// One FIFO for commands and clock requests. Submit the same Cut to the
/// video and audio engines before ticking them, even if audio is on a fixed route.
pub struct AudioEngine {
    requests: Option<Sender<Request>>,
    output: Receiver<AudioFrame>,
    worker: Option<JoinHandle<Result<(), MediaError>>>,
    stats: Arc<Mutex<AudioStats>>,
    #[cfg(feature = "cpal")]
    external: Arc<Mutex<Option<CpalInput>>>,
}

impl AudioEngine {
    /// Camera receivers must be consumed exclusively by this worker.
    /// # Errors
    /// Returns initialization or OS thread creation errors.
    pub fn start(fps: FrameRate, inputs: Receivers, pool: FramePool) -> Result<Self, MediaError> {
        Self::spawn(
            fps,
            inputs,
            pool,
            #[cfg(feature = "cpal")]
            None,
        )
    }

    /// Attach the exact named device or, for None, the default capture device.
    /// The external route stays silent during asynchronous startup and reconnects.
    /// # Errors
    /// Returns initialization or OS thread creation errors.
    #[cfg(feature = "cpal")]
    pub fn start_with_cpal(
        fps: FrameRate,
        inputs: Receivers,
        pool: FramePool,
        name: Option<String>,
    ) -> Result<Self, MediaError> {
        Self::spawn(fps, inputs, pool, Some(CpalInput::start(fps, name)?))
    }

    fn spawn(
        fps: FrameRate,
        inputs: Receivers,
        pool: FramePool,
        #[cfg(feature = "cpal")] external: Option<CpalInput>,
    ) -> Result<Self, MediaError> {
        let mut processor = AudioProcessor::new(fps, pool)?;
        let (tx, rx) = bounded(32);
        let (output_tx, output) = bounded(8);
        let stats = Arc::new(Mutex::new(processor.stats()));
        let snapshot = Arc::clone(&stats);
        #[cfg(feature = "cpal")]
        let mut reader = external.as_ref().map(CpalInput::reader);
        #[cfg(feature = "cpal")]
        let external = Arc::new(Mutex::new(external));
        #[cfg(feature = "cpal")]
        let owner = Arc::clone(&external);
        let worker = thread::Builder::new()
            .name("skmix-audio".into())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    match request {
                        Request::Command(cmd) => {
                            #[cfg(feature = "cpal")]
                            if reader.is_none()
                                && matches!(
                                    cmd,
                                    ControlCommand::SetAudioSource(AudioSourceSelect::ExternalCpal)
                                )
                            {
                                // This explicit selection is the only lazy start. The
                                // supervisor opens the device off both real-time paths.
                                let input = CpalInput::start(fps, None)?;
                                reader = Some(input.reader());
                                *owner.lock() = Some(input);
                            }
                            processor.command(cmd);
                        }
                        Request::Tick(tick, active) => {
                            for (i, input) in inputs.iter().enumerate() {
                                // Bound the drain even when a producer is flooding.
                                for frame in input.try_iter().take(input.len()) {
                                    if active[i] {
                                        processor.lanes[i].push_frame(&frame)?;
                                    }
                                }
                            }
                            #[cfg(feature = "cpal")]
                            if let Some(reader) = &mut reader {
                                reader.drain(&mut processor.lanes[4]);
                            }
                            let frame = processor.render(tick, active);
                            let mut current = snapshot.lock();
                            match frame {
                                Ok(audio) => {
                                    if output_tx.try_send(audio).is_err() {
                                        processor.stats.output_drops += 1;
                                    }
                                }
                                Err(MediaError::PoolExhausted) => processor.stats.output_drops += 1,
                                Err(error) => return Err(error),
                            }
                            *current = processor.stats();
                        }
                    }
                }
                Ok(())
            })?;
        Ok(Self {
            requests: Some(tx),
            output,
            worker: Some(worker),
            stats,
            #[cfg(feature = "cpal")]
            external,
        })
    }

    fn send(&self, request: Request) -> Result<(), MediaError> {
        self.requests
            .as_ref()
            .ok_or(MediaError::Disconnected)?
            .try_send(request)
            .map_err(|e| match e {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            })
    }

    /// Selecting external audio opens the default device asynchronously
    /// unless already attached. The device stays warm until stop.
    /// # Errors
    /// Returns a full queue or disconnected worker without blocking. External
    /// selection requires the cpal feature.
    pub fn command(&self, cmd: ControlCommand) -> Result<(), MediaError> {
        #[cfg(not(feature = "cpal"))]
        if matches!(
            cmd,
            ControlCommand::SetAudioSource(AudioSourceSelect::ExternalCpal)
        ) {
            return Err(MediaError::UnsupportedFormat);
        }
        self.send(Request::Command(cmd))
    }

    /// Set active to false for channels on a loss slate.
    /// # Errors
    /// Returns a full queue or disconnected worker without blocking.
    pub fn tick(&self, tick: ClockTick, active: [bool; 4]) -> Result<(), MediaError> {
        self.send(Request::Tick(tick, active))
    }

    #[must_use]
    pub fn output(&self) -> &Receiver<AudioFrame> {
        &self.output
    }

    #[must_use]
    pub fn stats(&self) -> AudioStats {
        *self.stats.lock()
    }

    #[cfg(feature = "cpal")]
    #[must_use]
    pub fn cpal_stats(&self) -> Option<CpalStats> {
        self.external.lock().as_ref().map(CpalInput::stats)
    }

    /// Finish accepted requests. Already published blocks remain available.
    /// # Errors
    /// Propagates processing failures and worker panics.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.requests.take();
        let result = self.worker.take().map_or(Ok(()), |worker| {
            worker
                .join()
                .map_err(|_| MediaError::Fatal("audio worker panicked".into()))?
        });
        #[cfg(feature = "cpal")]
        if let Some(external) = self.external.lock().as_mut() {
            external.stop()?;
        }
        result
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
