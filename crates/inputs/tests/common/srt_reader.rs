use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use skmix_core::{AudioFormat, InputReceiver, PixelFormat};

#[derive(Clone, Copy, Default, Debug)]
pub struct Track {
    pub frames: u64,
    pub sequence_gaps: u64,
    pub non_monotonic: u64,
    pub bad_steps: u64,
    pub pts: i64,
    pub step: i64,
    pub max_step: i64,
    sequence: u64,
}

impl Track {
    fn record(&mut self, sequence: u64, pts: i64, nominal_step: i64) {
        if self.frames > 0 {
            self.sequence_gaps += u64::from(sequence != self.sequence + 1);
            self.step = pts - self.pts;
            self.max_step = self.max_step.max(self.step);
            self.non_monotonic += u64::from(self.step <= 0);
            self.bad_steps += u64::from(self.step != nominal_step);
        }
        self.frames += 1;
        self.sequence = sequence;
        self.pts = pts;
    }
}

#[derive(Clone, Copy, Default)]
pub struct Counts {
    pub video: Track,
    pub audio: Track,
    pub samples: u64,
    pub first_video: Option<Instant>,
    pub last_video: Option<Instant>,
    pub audible: bool,
    pub max_poll: Duration,
}

impl Counts {
    fn drain(&mut self, rx: &InputReceiver, dimensions: (u32, u32)) -> bool {
        let mut changed = false;
        if let Some(frame) = rx.video.take() {
            let format = frame.format;
            assert_eq!(format.pixel_format, PixelFormat::Nv12);
            assert_eq!((format.width, format.height), dimensions);
            assert_eq!(frame.strides[0] % 256, 0);
            self.video.record(frame.sequence, frame.pts.0, 1500);
            self.first_video.get_or_insert(frame.capture_instant);
            self.last_video = Some(frame.capture_instant);
            changed = true;
        }
        for audio in rx.audio.try_iter() {
            assert_eq!(audio.format, AudioFormat::STEREO_48K);
            let samples = audio.num_samples_per_channel;
            assert_eq!(samples, 1024);
            self.samples += u64::try_from(samples).unwrap();
            if !self.audible {
                self.audible = audio.buffer.as_slice()[..samples * 8]
                    .chunks_exact(4)
                    .map(|s| f32::from_le_bytes(s.try_into().unwrap()))
                    .any(|sample| sample.is_finite() && sample.abs() > 0.001);
            }
            self.audio.record(audio.sequence, audio.pts.0, 1920);
            changed = true;
        }
        changed
    }
}

// Keep slow OS queries, sender restarts and disk logging off the polling thread.
pub struct Reader {
    state: Arc<Mutex<Counts>>,
    done: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Reader {
    pub fn spawn(rx: Arc<InputReceiver>, dimensions: (u32, u32)) -> Self {
        let state = Arc::new(Mutex::new(Counts::default()));
        let done = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let exit = Arc::clone(&done);
        let worker = thread::spawn(move || {
            let mut counts = Counts::default();
            let mut last = Instant::now();
            while !exit.load(Ordering::Acquire) {
                let now = Instant::now();
                if counts.first_video.is_some() {
                    counts.max_poll = counts.max_poll.max(now.duration_since(last));
                }
                last = now;
                if counts.drain(&rx, dimensions) {
                    *shared.lock().unwrap() = counts;
                }
                if dimensions.0 == 1920 {
                    // Dedicate one test-only observer core. Sleeping here can
                    // overshoot a full frame on Windows under scheduler load.
                    while now.elapsed() < Duration::from_micros(100) {
                        std::hint::spin_loop();
                    }
                } else {
                    thread::sleep(Duration::from_micros(250));
                }
            }
            counts.drain(&rx, dimensions);
            *shared.lock().unwrap() = counts;
        });
        Self {
            state,
            done,
            worker: Some(worker),
        }
    }

    pub fn read(&self) -> Counts {
        assert!(
            !self.worker.as_ref().unwrap().is_finished(),
            "reader failed"
        );
        *self.state.lock().unwrap()
    }

    pub fn finish(mut self) -> Counts {
        self.done.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap();
        *self.state.lock().unwrap()
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
