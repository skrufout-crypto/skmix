//! Warm replacement encoders on an owner thread. COM, VA surfaces and
//! `AVCodecContext` pointers never move across threads, including at handover.
use super::video::RawVideo;
use crate::options::Candidate;
use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError};
use skmix_core::{EncodedPacket, FrameRate, MediaError, VideoFrame};
use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};

type Batch = Vec<EncodedPacket>;
struct Work {
    frame: Option<VideoFrame>,
    key: bool,
    packets: Batch,
}
pub(super) struct Remote {
    send: Sender<Work>,
    out: Receiver<Result<Batch, MediaError>>,
}

impl Remote {
    pub fn submit(
        &mut self,
        frame: Option<&VideoFrame>,
        key: bool,
        packets: &mut Batch,
    ) -> Result<(), MediaError> {
        let job = Work {
            frame: frame.cloned(),
            key,
            packets: std::mem::take(packets),
        };
        self.send.send(job).map_err(|_| MediaError::Disconnected)?;
        // A final flush can take longer than a single submission. A shorter
        // nested timeout would discard the entire batch after a hot swap.
        let timeout = if frame.is_none() {
            crate::pipeline::DRAIN_LIMIT
        } else {
            Duration::from_millis(250)
        };
        *packets = self.out.recv_timeout(timeout).map_err(|e| {
            if e.is_timeout() {
                MediaError::Timeout
            } else {
                MediaError::Disconnected
            }
        })??;
        Ok(())
    }
}

pub(super) struct Prepared {
    pub remote: Remote,
    pub candidate: Candidate,
    pub header: Vec<u8>,
}
pub(super) struct Opening {
    response: Receiver<Result<Prepared, MediaError>>,
    began: Instant,
}

/// A successful final reply only transfers packets. Codec destruction and
/// native worker shutdown still run on the replacement thread. Keep the
/// joins with the video owner even for rejected or cancelled candidates.
#[derive(Default)]
pub(super) struct Replacements(Vec<JoinHandle<()>>);

impl Replacements {
    fn join(worker: JoinHandle<()>) {
        if worker.join().is_err() {
            tracing::error!("H.264 replacement thread panicked");
        }
    }

    pub fn start(&mut self, candidate: Candidate, fps: FrameRate) -> Result<Opening, MediaError> {
        // Never block a running stream waiting for a retired device.
        for i in (0..self.0.len()).rev() {
            if self.0[i].is_finished() {
                Self::join(self.0.swap_remove(i));
            }
        }
        let (ready, response) = bounded(1);
        let worker = std::thread::Builder::new()
            .name("h264-replacement".into())
            .spawn(move || {
                let mut raw = match RawVideo::open(candidate, fps) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                let (send, input) = bounded::<Work>(1);
                let (done, out) = bounded(1);
                let info = Prepared {
                    remote: Remote { send, out },
                    candidate: raw.candidate.clone(),
                    header: raw.extradata().to_vec(),
                };
                if ready.send(Ok(info)).is_err() {
                    return;
                }
                drop(ready);
                for work in input {
                    let mut packets = work.packets;
                    let draining = work.frame.is_none();
                    let result = if let Some(frame) = work.frame {
                        raw.encode(&frame, work.key, |p| packets.push(p))
                    } else {
                        raw.flush(|p| packets.push(p))
                    };
                    if done.send(result.map(|()| packets)).is_err() || draining {
                        return;
                    }
                }
            })?;
        self.0.push(worker);
        Ok(Opening {
            response,
            began: Instant::now(),
        })
    }
}

impl Drop for Replacements {
    fn drop(&mut self) {
        for worker in self.0.drain(..) {
            Self::join(worker);
        }
    }
}

impl Opening {
    pub fn poll(&self) -> Option<Result<Prepared, MediaError>> {
        match self.response.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) if self.began.elapsed() < Duration::from_secs(4) => None,
            Err(TryRecvError::Empty) => Some(Err(MediaError::Timeout)),
            Err(TryRecvError::Disconnected) => Some(Err(MediaError::Disconnected)),
        }
    }
}
