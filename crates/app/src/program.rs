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
        let engine = MixerEngine::new(&config.project, choice, pools.program.clone(), false)?;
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
        let worker = thread::Builder::new()
            .name("skmix-program".into())
            .spawn(move || {
                let result = run(&mut session, &mut sink, &running, &updates, &rx, limit);
                let final_audio = session.finish(&mut sink);
                result.and(final_audio.map(|_| ()))
            })?;
        Ok(Self {
            telemetry,
            commands,
            changes,
            #[cfg(feature = "gui")]
            views,
            live,
            worker: Some(worker),
        })
    }
    pub fn finished(&self) -> bool {
        self.worker.as_ref().is_some_and(JoinHandle::is_finished)
    }
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.live.store(false, Ordering::Release);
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
