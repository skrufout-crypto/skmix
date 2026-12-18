//! Windows suspends winit's `about_to_wait` during the modal move/size
//! loop, even if the border is held perfectly still. Posted messages
//! still get dispatched. Only wake the UI here, never touch the GPU.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use winit::event_loop::EventLoopProxy;

use super::{Wake, PERIOD};

#[derive(Default)]
struct State {
    pending: AtomicBool,
    stop: AtomicBool,
}

pub(super) struct Clock {
    state: Arc<State>,
    worker: Option<JoinHandle<()>>,
}

impl Clock {
    pub(super) fn start(proxy: EventLoopProxy<Wake>) -> Result<Self, String> {
        let state = Arc::new(State::default());
        let shared = state.clone();
        let worker = thread::Builder::new()
            .name("skmix-repaint".into())
            .spawn(move || {
                let mut next = Instant::now();
                while !shared.stop.load(Ordering::Acquire) {
                    // One outstanding wake at most, including during startup,
                    // display changes and driver stalls. Never queue catch-up bursts.
                    if !shared.pending.swap(true, Ordering::AcqRel)
                        && proxy.send_event(Wake::Repaint).is_err()
                    {
                        break;
                    }
                    next += PERIOD;
                    let now = Instant::now();
                    if next <= now {
                        next = now + PERIOD;
                    }
                    thread::sleep(next - now);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            state,
            worker: Some(worker),
        })
    }

    pub(super) fn received(&self) {
        self.state.pending.store(false, Ordering::Release);
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
