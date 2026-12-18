//! The session, not a capture driver or an encoder, owns the single clock.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use audio::{AudioEngine, AudioStats};
use crossbeam_channel::{bounded, Sender, TrySendError};
use skmix_config::{AudioConfig, AudioSource};
use skmix_core::{
    AudioFrame, AudioSourceSelect, ChannelId, ClockStats, ClockTick, ControlCommand, FramePool,
    InputReceiver, MasterClock, MediaError, Telemetry, TelemetrySnapshot,
};

use crate::{engine::Window, MixerEngine, ProgramFrame, RenderJob};

/// Hooks execute on the mixer thread. Pass leases through bounded queues;
/// do not perform I/O or wait for a consumer here.
pub trait MixerSink: Send {
    fn video(&mut self, frame: ProgramFrame);
    fn audio(&mut self, frame: AudioFrame);
    /// Atomically delivered, in Master / A / B order. Legacy sinks receive Master.
    fn audio_buses(&mut self, [master, _, _]: [AudioFrame; 3]) {
        self.audio(master);
    }
    /// Sampled immediately before submission. None preserves the configured
    /// format for a consumer that manages its own packing policy.
    fn wants_uyvy(&self) -> Option<bool> {
        None
    }
    /// GPU-only sinks can skip both packing and the host transfer when no
    /// downstream raw consumer is subscribed. Existing sinks keep NV12.
    fn wants_nv12(&self) -> bool {
        true
    }
    /// Separate demand for stream and independent REC, sampled at submission.
    fn nv12_lanes(&self) -> [bool; 2] {
        [self.wants_nv12(); 2]
    }
    /// Ask the session to use idle time for early delivery to a scheduled output.
    fn early_delivery(&self) -> bool {
        false
    }
    fn tick(&mut self, _tick: ClockTick, _job: Option<RenderJob>, _snapshot: &TelemetrySnapshot) {}
    /// Cut notification at the clock boundary. The aliases can be bound now;
    /// submit sampling work in `views()`, after this tick's GPU uploads.
    #[cfg(feature = "gpu")]
    fn routed(&mut self, _channel: ChannelId, _views: crate::gpu::GpuViews) {}
    #[cfg(feature = "gpu")]
    fn views(&mut self, _views: crate::gpu::GpuViews) {}
}

pub struct MixerSession {
    engine: MixerEngine,
    inputs: [InputReceiver; 4],
    audio: AudioEngine,
    audio_pool: FramePool,
    clock: Option<MasterClock>,
    telemetry: Telemetry,
    cpu_time: Window,
    jitter: Window,
    started: Option<Instant>,
    delivered_audio: Option<skmix_core::Pts90k>,
}

impl MixerSession {
    /// Assemble the two workers. Time zero is the first step, after initialization.
    ///
    /// # Errors
    /// Invalid audio selection or a failure to initialize the audio thread.
    pub fn new(
        engine: MixerEngine,
        inputs: [InputReceiver; 4],
        pool: FramePool,
        config: &AudioConfig,
    ) -> Result<Self, MediaError> {
        let fps = engine.fps();
        let receivers = std::array::from_fn(|i| inputs[i].audio.clone());
        if !cfg!(feature = "cpal")
            && (matches!(config.source, AudioSource::ExternalCpal { .. })
                || config.inputs[4].sends().contains(&true))
        {
            return Err(MediaError::UnsupportedFormat);
        }
        let audio = AudioEngine::start_buses(fps, receivers, pool.clone(), config.clone())?;
        audio.command(ControlCommand::Cut(engine.program()))?;
        let initial = TelemetrySnapshot::new(engine.program(), fps);
        for input in &inputs {
            input.video.set_consumer_rate(Some(fps));
        }
        Ok(Self {
            engine,
            inputs,
            audio,
            audio_pool: pool,
            clock: None,
            telemetry: Telemetry::new(initial),
            cpu_time: Window::new(),
            jitter: Window::new(),
            started: None,
            delivered_audio: None,
        })
    }

    #[must_use]
    pub fn telemetry(&self) -> Telemetry {
        self.telemetry.clone()
    }
    #[must_use]
    pub fn audio_stats(&self) -> AudioStats {
        self.audio.stats()
    }

    /// Replace a warmed lane at a tick boundary. Pending GPU work already
    /// references the previous texture contents and completes normally.
    ///
    /// # Errors
    /// Returns backpressure or a disconnected audio worker before swapping video.
    pub fn replace_input(&mut self, id: ChannelId, input: InputReceiver) -> Result<(), MediaError> {
        self.audio.replace_input(id, input.audio.clone())?;
        let i = id.index();
        self.inputs[i].video.set_consumer_rate(None);
        input.video.set_consumer_rate(Some(self.engine.fps()));
        self.engine.reset_input(id);
        self.inputs[i] = input;
        Ok(())
    }

    // Other workspace consumers can enable audio/cpal independently of mixer/cpal.
    fn check_source(command: &ControlCommand) -> Result<(), MediaError> {
        if !cfg!(feature = "cpal")
            && matches!(
                command,
                ControlCommand::SetAudioSource(AudioSourceSelect::ExternalCpal)
                    | ControlCommand::SetInputBusSend(
                        skmix_core::AudioInputId::ExternalCpal,
                        _,
                        true
                    )
            )
        {
            return Err(MediaError::UnsupportedFormat);
        }
        Ok(())
    }

    fn forward(&mut self, command: ControlCommand) -> Result<(), MediaError> {
        Self::check_source(&command)?;
        match command {
            ControlCommand::Cut(id) => {
                self.audio.command(ControlCommand::Cut(id))?;
                self.engine.cut(id);
            }
            ControlCommand::SetOutputAudioBus(_, _)
            | ControlCommand::StartOutput(_)
            | ControlCommand::StopOutput(_)
            | ControlCommand::SetStreamBitrateKbps(_)
            | ControlCommand::SetRecordBitrateKbps(_)
            | ControlCommand::RequestEncoderKeyframe => return Err(MediaError::UnsupportedFormat),
            _ => self.audio.command(command)?,
        }
        Ok(())
    }

    fn collect(&mut self, sink: &mut impl MixerSink) -> Result<(), MediaError> {
        // A views-only slot retires without a ProgramFrame. Continue draining
        // ready slots after a delayed poll, but never spin on pending work.
        while self.engine.pending() != 0 {
            let before = self.engine.pending();
            if let Some(frame) = self.engine.poll()? {
                sink.video(frame);
            } else if before == self.engine.pending() {
                break;
            }
        }
        for frames in self.audio.buses().try_iter() {
            self.delivered_audio = Some(frames[0].pts);
            sink.audio_buses(frames);
        }
        Ok(())
    }

    /// Exercise the selected mixer and discard private pre-roll frames before time zero.
    /// # Errors
    /// Fails if streaming has begun or the backend cannot retire its pre-roll.
    pub fn warm_up(&mut self, sink: &mut impl MixerSink) -> Result<(), MediaError> {
        if self.clock.is_some() {
            return Err(MediaError::InvalidConfig("clock already started".into()));
        }
        if let Some(flag) = sink.wants_uyvy() {
            self.engine.set_uyvy(flag);
        }
        self.engine.prime(&self.inputs, sink.nv12_lanes())?;
        #[cfg(feature = "gpu")]
        if let Some(views) = self.engine.initial_views() {
            sink.views(views);
        }
        Ok(())
    }

    /// Drive one master deadline on the calling thread. This is the same step
    /// used by spawn, exposed to permit instrumented finite-duration sessions.
    ///
    /// # Errors
    /// Returns device, control FIFO or audio worker failures.
    pub fn step(
        &mut self,
        commands: impl IntoIterator<Item = ControlCommand>,
        sink: &mut impl MixerSink,
    ) -> Result<(), MediaError> {
        let clock = self
            .clock
            .get_or_insert_with(|| MasterClock::new(self.engine.fps()));
        let tick = clock.tick();
        let clock_stats = clock.stats();
        let start = Instant::now();
        for cmd in commands {
            self.forward(cmd.clone())?;
            #[cfg(feature = "gpu")]
            if let ControlCommand::Cut(channel) = cmd {
                if let Some(views) = self.engine.routed(&self.inputs, tick.actual_instant) {
                    sink.routed(channel, views);
                }
            }
        }
        self.collect(sink)?;
        if let Some(enabled) = sink.wants_uyvy() {
            self.engine.set_uyvy(enabled);
        }
        let job = self
            .engine
            .render_for(tick, &self.inputs, sink.nv12_lanes())?;
        self.audio
            .tick(tick, self.engine.metrics().slates.map(|lost| !lost))?;
        #[cfg(feature = "gpu")]
        if let Some(views) = self.engine.views() {
            sink.views(views);
        }
        let snapshot = self.snapshot(tick, clock_stats, start);
        sink.tick(tick, job, &snapshot);
        self.telemetry.publish(snapshot);
        // Retire the staging slot before the next tick for timed playout.
        // Always reserve the rest of the period for the clock. Each poll is
        // nonblocking and a missing PCM block cannot delay subsequent ticks.
        if sink.early_delivery() {
            let budget_ns = self.engine.fps().frame_duration_ns() * 3 / 4;
            let until = tick.target_instant + Duration::from_nanos(budget_ns);
            while Instant::now() < until {
                self.collect(sink)?;
                if self.engine.pending() == 0 && self.delivered_audio == Some(tick.pts) {
                    break;
                }
                thread::sleep(Duration::from_micros(250));
            }
        }
        Ok(())
    }

    fn snapshot(
        &mut self,
        tick: ClockTick,
        clock: ClockStats,
        start: Instant,
    ) -> TelemetrySnapshot {
        let mut snapshot = TelemetrySnapshot::new(self.engine.program(), clock.fps);
        self.engine.snapshot(&mut snapshot);
        snapshot.clock = clock;
        let elapsed = tick
            .actual_instant
            .duration_since(*self.started.get_or_insert(tick.actual_instant));
        if !elapsed.is_zero() {
            snapshot.actual_fps = f64::from(u32::try_from(clock.ticks - 1).unwrap_or(u32::MAX))
                / elapsed.as_secs_f64();
        }
        snapshot.jitter_p99_us = self.jitter.insert(tick.lateness_us);
        let audio = self.audio.stats();
        audio.write_telemetry(&mut snapshot);
        snapshot.pools.audio = self.audio_pool.stats();
        snapshot.mixer.audio_output_drops = audio.output_drops;
        let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        snapshot.mixer.cpu_ns = ns;
        snapshot.mixer.cpu_p99_ns = self.cpu_time.insert(ns);
        snapshot
    }

    /// Stop at a frame boundary and retire the tail of the staging ring.
    /// Input owners should then stop their workers and drop their handles.
    ///
    /// # Errors
    /// Audio thread failure, device error or a two-second readback timeout.
    pub fn finish(mut self, sink: &mut impl MixerSink) -> Result<AudioStats, MediaError> {
        self.audio.stop()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            self.collect(sink)?;
            if self.engine.pending() == 0 {
                break;
            }
            if Instant::now() >= deadline {
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_micros(100));
        }
        let mut final_snapshot = self.telemetry.snapshot();
        let audio = self.audio.stats();
        let last = final_snapshot.mixer;
        self.engine.snapshot(&mut final_snapshot);
        final_snapshot.mixer.cpu_ns = last.cpu_ns;
        final_snapshot.mixer.cpu_p99_ns = last.cpu_p99_ns;
        final_snapshot.pools.audio = self.audio_pool.stats();
        final_snapshot.mixer.audio_output_drops = audio.output_drops;
        audio.write_telemetry(&mut final_snapshot);
        self.telemetry.publish(final_snapshot);
        Ok(audio)
    }

    /// # Errors
    /// Returns the OS error when the mixer worker cannot be started.
    pub fn spawn(mut self, mut sink: impl MixerSink + 'static) -> Result<MixerThread, MediaError> {
        let (commands, rx) = bounded(16);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let telemetry = self.telemetry();
        let worker = thread::Builder::new()
            .name("skmix-program".into())
            .spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    self.step(rx.try_iter().take(16), &mut sink)?;
                }
                self.finish(&mut sink)
            })?;
        Ok(MixerThread {
            commands,
            stop,
            telemetry,
            worker: Some(worker),
        })
    }
}

impl Drop for MixerSession {
    fn drop(&mut self) {
        for input in &self.inputs {
            input.video.set_consumer_rate(None);
        }
    }
}

/// A bounded control port plus a joinable OS thread. The engine is never
/// reconstructed by changing channels or toggling audio controls.
pub struct MixerThread {
    commands: Sender<ControlCommand>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<AudioStats, MediaError>>>,
    pub telemetry: Telemetry,
}

impl MixerThread {
    /// # Errors
    /// Rejects output commands and reports a busy or stopped worker.
    pub fn command(&self, command: ControlCommand) -> Result<(), MediaError> {
        MixerSession::check_source(&command)?;
        if matches!(
            command,
            ControlCommand::SetOutputAudioBus(_, _)
                | ControlCommand::StartOutput(_)
                | ControlCommand::StopOutput(_)
                | ControlCommand::SetStreamBitrateKbps(_)
                | ControlCommand::SetRecordBitrateKbps(_)
                | ControlCommand::RequestEncoderKeyframe
        ) {
            return Err(MediaError::UnsupportedFormat);
        }
        self.commands.try_send(command).map_err(|e| match e {
            TrySendError::Full(_) => MediaError::QueueFull,
            TrySendError::Disconnected(_) => MediaError::Disconnected,
        })
    }

    /// # Errors
    /// Returns the worker error or a shutdown failure.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| MediaError::Fatal("mixer thread panicked".into()))??;
        }
        Ok(())
    }
}

impl Drop for MixerThread {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
