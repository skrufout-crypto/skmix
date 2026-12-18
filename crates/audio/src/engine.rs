use crate::{AudioProcessor, AudioStats};
#[cfg(feature = "cpal")]
use crate::{CpalInput, CpalStats};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use skmix_config::AudioConfig;
use skmix_core::{
    AudioFrame, AudioInputId, AudioSourceSelect, ChannelId, ClockTick, ControlCommand, FramePool,
    FrameRate, MediaError,
};
use std::{
    sync::Arc,
    thread::{self, JoinHandle},
};

#[cfg(feature = "cpal")]
fn device_name(config: &AudioConfig) -> Option<String> {
    config
        .external_device_name
        .clone()
        .or_else(|| match &config.source {
            skmix_config::AudioSource::ExternalCpal { device_name } if !device_name.is_empty() => {
                Some(device_name.clone())
            }
            _ => None,
        })
}

enum Request {
    Command(ControlCommand),
    Replace(ChannelId, Receiver<AudioFrame>),
    Tick(ClockTick, [bool; 4]),
}

type Receivers = [Receiver<AudioFrame>; 4];

/// One FIFO for commands and clock requests. Submit the same Cut to the
/// video and audio engines before ticking them, even if audio is on a fixed route.
pub struct AudioEngine {
    requests: Option<Sender<Request>>,
    output: Receiver<AudioFrame>,
    buses: Receiver<[AudioFrame; 3]>,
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
            None,
            #[cfg(feature = "cpal")]
            None,
        )
    }

    /// Start a three-bus session. Each output message contains one complete
    /// synchronous triplet, so pressure cannot drop only one mix.
    ///
    /// # Errors
    /// Returns device, filter, or thread initialization errors.
    pub fn start_buses(
        fps: FrameRate,
        inputs: Receivers,
        pool: FramePool,
        config: AudioConfig,
    ) -> Result<Self, MediaError> {
        #[cfg(feature = "cpal")]
        let external = if config.inputs[4].sends().contains(&true) {
            CpalInput::start(fps, device_name(&config))?.into()
        } else {
            None
        };
        #[cfg(not(feature = "cpal"))]
        if config.inputs[4].sends().contains(&true) {
            return Err(MediaError::UnsupportedFormat);
        }
        Self::spawn(
            fps,
            inputs,
            pool,
            Some(config),
            #[cfg(feature = "cpal")]
            external,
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
        Self::spawn(fps, inputs, pool, None, Some(CpalInput::start(fps, name)?))
    }

    fn spawn(
        fps: FrameRate,
        mut inputs: Receivers,
        pool: FramePool,
        config: Option<AudioConfig>,
        #[cfg(feature = "cpal")] external: Option<CpalInput>,
    ) -> Result<Self, MediaError> {
        let mut processor = AudioProcessor::new(fps, pool)?;
        let multibus = config.is_some();
        #[cfg(feature = "cpal")]
        let mut name = config.as_ref().and_then(device_name);
        if let Some(config) = config {
            processor.configure(config);
        }
        let (tx, rx) = bounded(128);
        let (buses_tx, buses) = bounded(8);
        let (output_tx, output) = bounded(8);
        let stats = Arc::new(Mutex::new(processor.stats()));
        let snapshot = Arc::clone(&stats);
        #[cfg(feature = "cpal")]
        let mut reader = external.as_ref().map(CpalInput::reader);
        #[cfg(feature = "cpal")]
        let external = Arc::new(Mutex::new(external));
        #[cfg(feature = "cpal")]
        let owner = Arc::clone(&external);
        let (ready, barrier) = bounded(1);
        let worker = thread::Builder::new()
            .name("skmix-audio".into())
            .spawn(move || {
                let _priority = skmix_platform::ProAudio::enter();
                ready.send(()).map_err(|_| MediaError::Disconnected)?;
                while let Ok(request) = rx.recv() {
                    match request {
                        Request::Replace(id, rx) => {
                            inputs[id.index()] = rx;
                            processor.lanes[id.index()].clear();
                        }
                        Request::Command(cmd) => {
                            #[cfg(feature = "cpal")]
                            if reader.is_none()
                                && matches!(
                                    cmd,
                                    ControlCommand::SetAudioSource(AudioSourceSelect::ExternalCpal)
                                        | ControlCommand::SetInputBusSend(
                                            AudioInputId::ExternalCpal,
                                            _,
                                            true
                                        )
                                )
                            {
                                // This explicit selection is the only lazy start. The
                                // supervisor opens the device off both real-time paths.
                                let input = CpalInput::start(fps, name.take())?;
                                reader = Some(input.reader());
                                *owner.lock() = Some(input);
                            }
                            processor.command(cmd);
                        }
                        Request::Tick(tick, active) => {
                            let started = std::time::Instant::now();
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
                            // A receiver may call stats() as soon as it sees the new frame.
                            // Lock only across the nonblocking send and snapshot update, never
                            // while mixing. Readers then see the corresponding tick or a newer one.
                            let mut published;
                            let sent = if multibus {
                                let audio = processor.render_buses(tick, active);
                                published = snapshot.lock();
                                audio.map(|a| buses_tx.try_send(a).is_ok())
                            } else {
                                let audio = processor.render(tick, active);
                                published = snapshot.lock();
                                audio.map(|a| output_tx.try_send(a).is_ok())
                            };
                            match sent {
                                Ok(true) => {}
                                Ok(false) | Err(MediaError::PoolExhausted) => {
                                    processor.stats.output_drops += 1;
                                }
                                Err(error) => return Err(error),
                            }
                            processor.stats.process_ns =
                                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                            *published = processor.stats();
                        }
                    }
                }
                Ok(())
            })?;
        barrier.recv().map_err(|_| MediaError::Disconnected)?;
        Ok(Self {
            requests: Some(tx),
            output,
            buses,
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
                | ControlCommand::SetInputBusSend(AudioInputId::ExternalCpal, _, true)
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

    /// Replace one source without affecting the other four PLLs.
    /// # Errors
    /// Returns backpressure or a disconnected audio worker.
    pub fn replace_input(&self, id: ChannelId, rx: Receiver<AudioFrame>) -> Result<(), MediaError> {
        self.send(Request::Replace(id, rx))
    }

    #[must_use]
    pub fn buses(&self) -> &Receiver<[AudioFrame; 3]> {
        &self.buses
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
