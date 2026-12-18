//! Clock-owned work only. No driver starts, file saves or UI locks.
use crate::channels::Pools;
use crossbeam_channel::{bounded, Receiver, Sender};
use mixer::{BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame};
use skmix_config::AppConfig;
use skmix_core::{AudioFrame, ChannelId, ControlCommand, InputReceiver, MediaError, Telemetry};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};

#[cfg(feature = "gui")]
pub(crate) type Views = Arc<parking_lot::Mutex<Option<mixer::GpuViews>>>;

pub(crate) enum Change {
    Input(ChannelId, InputReceiver),
    #[cfg(feature = "gui")]
    Hdmi(Option<outputs::hdmi_out::HdmiFeed>),
}
pub(crate) struct Program {
    pub telemetry: Telemetry,
    pub commands: Sender<ControlCommand>,
    pub changes: Sender<Change>,
    #[cfg(feature = "gui")]
    pub views: Views,
    gate: Option<Sender<()>>,
    live: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(), MediaError>>>,
}
pub(crate) struct Sink {
    #[cfg(feature = "ffmpeg")]
    pub output: outputs::live::ProgramSink,
    #[cfg(feature = "gpu")]
    pub cpu: bool,
    #[cfg(feature = "gui")]
    pub views: Views,
}

impl MixerSink for Sink {
    fn video(&mut self, frame: ProgramFrame) {
        #[cfg(feature = "ffmpeg")]
        self.output.video(frame);
        #[cfg(not(feature = "ffmpeg"))]
        drop(frame);
    }
    fn audio(&mut self, frame: AudioFrame) {
        #[cfg(feature = "ffmpeg")]
        self.output.audio(frame);
        #[cfg(not(feature = "ffmpeg"))]
        drop(frame);
    }
    fn audio_buses(&mut self, frames: [AudioFrame; 3]) {
        #[cfg(feature = "ffmpeg")]
        self.output.audio_buses(frames);
        #[cfg(not(feature = "ffmpeg"))]
        drop(frames);
    }
    fn wants_nv12(&self) -> bool {
        #[cfg(feature = "gpu")]
        if !self.cpu {
            #[cfg(feature = "ffmpeg")]
            return self.output.wants_nv12();
            #[cfg(not(feature = "ffmpeg"))]
            return false;
        }
        true
    }
    #[cfg(all(feature = "gpu", feature = "ffmpeg"))]
    fn nv12_lanes(&self) -> [bool; 2] {
        if self.cpu {
            [true; 2]
        } else {
            self.output.nv12_lanes()
        }
    }
    #[cfg(feature = "ffmpeg")]
    fn wants_uyvy(&self) -> Option<bool> {
        self.output.wants_uyvy()
    }
    #[cfg(feature = "ffmpeg")]
    fn early_delivery(&self) -> bool {
        self.output.early_delivery()
    }
    #[cfg(feature = "gui")]
    fn views(&mut self, v: mixer::GpuViews) {
        if let Some(mut slot) = self.views.try_lock() {
            *slot = Some(v.clone());
        }
        self.output.views(v);
    }
}

impl Program {
    pub fn spawn(
        config: &AppConfig,
        choice: BackendChoice,
        inputs: [InputReceiver; 4],
        pools: &Pools,
        seconds: Option<u64>,
        #[cfg(feature = "ffmpeg")] output: outputs::live::ProgramSink,
    ) -> Result<Self, MediaError> {
        let engine = MixerEngine::new(&config.project, choice, pools.program.clone(), false)?
            .with_encode(&config.encode)?;
        #[cfg(feature = "gpu")]
        let cpu = engine.initial_views().is_none();
        #[cfg(feature = "gui")]
        let views = Arc::new(parking_lot::Mutex::new(engine.initial_views()));
        let mut session = MixerSession::new(engine, inputs, pools.audio.clone(), &config.audio)?;
        let telemetry = session.telemetry();
        let mut sink = Sink {
            #[cfg(feature = "ffmpeg")]
            output,
            #[cfg(feature = "gpu")]
            cpu,
            #[cfg(feature = "gui")]
            views: views.clone(),
        };
        let limit = seconds.map(|s| s.saturating_mul(u64::from(config.project.fps.fps_num())));
        let (commands, rx) = bounded(128);
        let (changes, updates) = bounded(12);
        let live = Arc::new(AtomicBool::new(true));
        let running = live.clone();
        let (ready, prepared) = bounded(1);
        let (gate, start) = bounded(1);
        let worker = thread::Builder::new()
            .name("skmix-program".into())
            .spawn(move || {
                let _priority = skmix_platform::ProAudio::master_clock();
                session.warm_up(&mut sink)?;
                ready.send(()).map_err(|_| MediaError::Disconnected)?;
                if start.recv().is_err() {
                    return Ok(());
                }
                let result = run(&mut session, &mut sink, &running, &updates, &rx, limit);
                // The controller samples the last live frame before stop() releases
                // the session. Otherwise the final second can already show a partly
                // destroyed GPU, an artificially low RSS and missing device handles.
                if result.is_ok() && limit.is_some() {
                    let hold = if cfg!(all(windows, feature = "mem-diag")) {
                        2200
                    } else {
                        150
                    };
                    let until = std::time::Instant::now() + std::time::Duration::from_millis(hold);
                    while running.load(Ordering::Acquire) && std::time::Instant::now() < until {
                        thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                let final_audio = session.finish(&mut sink);
                result.and(final_audio.map(|_| ()))
            })?;
        if prepared.recv().is_err() {
            return Err(worker
                .join()
                .ok()
                .and_then(Result::err)
                .unwrap_or(MediaError::Disconnected));
        }
        Ok(Self {
            gate: Some(gate),
            telemetry,
            commands,
            changes,
            #[cfg(feature = "gui")]
            views,
            live,
            worker: Some(worker),
        })
    }
    pub fn start_clock(&mut self) -> bool {
        self.gate.take().is_some_and(|gate| gate.send(()).is_ok())
    }
    pub fn finished(&self) -> bool {
        self.worker.as_ref().is_some_and(JoinHandle::is_finished)
    }
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.live.store(false, Ordering::Release);
        self.gate.take();
        if let Some(worker) = self.worker.take() {
            return worker
                .join()
                .map_err(|_| MediaError::Fatal("program worker failed".into()))?;
        }
        Ok(())
    }
}
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
fn run(
    session: &mut MixerSession,
    sink: &mut Sink,
    live: &AtomicBool,
    updates: &Receiver<Change>,
    rx: &Receiver<ControlCommand>,
    limit: Option<u64>,
) -> Result<(), MediaError> {
    // Count here, before the next tick can be produced. A controller polling
    // telemetry can overshoot by a frame and force a padded final AAC packet.
    let mut ticks = 0;
    while live.load(Ordering::Acquire) && limit.is_none_or(|n| ticks < n) {
        for update in updates.try_iter().take(4) {
            match update {
                Change::Input(id, receiver) => session.replace_input(id, receiver)?,
                #[cfg(feature = "gui")]
                Change::Hdmi(feed) => sink.output.set_hdmi(feed),
            }
        }
        session.step(rx.try_iter().take(8), sink)?;
        ticks += 1;
    }
    Ok(())
}
