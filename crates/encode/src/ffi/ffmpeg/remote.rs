//! Warm replacement encoders on an owner thread. COM, VA surfaces and
//! `AVCodecContext` pointers never move across threads, including at handover.
use super::video::RawVideo;
use crate::options::Candidate;
use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError};
use skmix_core::{EncodedPacket, FrameRate, MediaError, VideoFrame};
use std::time::{Duration, Instant};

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
        // A failed driver must not keep this worker blocked indefinitely.
        *packets = self
            .out
            .recv_timeout(Duration::from_millis(250))
            .map_err(|e| {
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

impl Opening {
    pub fn start(candidate: Candidate, fps: FrameRate) -> Result<Self, MediaError> {
        let (ready, response) = bounded(1);
        std::thread::Builder::new()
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
        Ok(Self {
            response,
            began: Instant::now(),
        })
    }

    pub fn poll(&self) -> Option<Result<Prepared, MediaError>> {
        match self.response.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) if self.began.elapsed() < Duration::from_secs(4) => None,
            Err(TryRecvError::Empty) => Some(Err(MediaError::Timeout)),
            Err(TryRecvError::Disconnected) => Some(Err(MediaError::Disconnected)),
        }
    }
}
