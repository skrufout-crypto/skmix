//! A single thread owns up to three AAC codecs, shared even when the
//! recorder uses its own H.264 profile. Control and PCM use the same FIFO:
//! a switch takes effect between complete access units.
use super::{Lane, Work, MAX_PENDING};
use crate::AudioEncoder;
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::RwLock;
use skmix_core::{AudioBusId, AudioFrame, EncodedPacket, MediaError, OutputId};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const HISTORY: usize = 6;
const CONTROL_TIMEOUT: Duration = Duration::from_millis(200);
type Mix = [AudioFrame; 3];
type Lanes = [Arc<Lane>; 2];

pub(super) struct Unit {
    pub packet: Arc<EncodedPacket>,
    pub recipients: [u64; 4],
}

pub(super) struct Header {
    pub name: &'static str,
    pub bitrate: u32,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) struct Route {
    pub bus: AudioBusId,
    pub lane: usize,
    pub token: u64,
}

enum Message {
    Samples(Mix),
    Subscribe(OutputId, Route, u32, Sender<Result<Header, MediaError>>),
    Remove(OutputId, Sender<Result<(), MediaError>>),
}

#[derive(Default)]
pub(super) struct Port {
    tx: RwLock<Option<Sender<Message>>>,
    count: Arc<AtomicU8>,
}

impl Port {
    pub fn count(&self) -> u8 {
        self.count.load(Ordering::Acquire)
    }

    pub fn submit(&self, mix: &Mix, lanes: &Lanes) -> Result<(), MediaError> {
        if self.count() == 0 {
            return Ok(());
        }
        let tx = self.tx.read();
        let Some(tx) = tx.as_ref() else { return Ok(()) };
        tx.try_send(Message::Samples(mix.clone())).map_err(|error| {
            for lane in lanes {
                if lane.tx.read().is_some() {
                    lane.lost_a.fetch_add(1, Ordering::Relaxed);
                }
            }
            match error {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            }
        })
    }

    fn send(&self, msg: Message) -> Result<(), MediaError> {
        let tx = self.tx.read().clone().ok_or(MediaError::Disconnected)?;
        tx.send_timeout(msg, CONTROL_TIMEOUT)
            .map_err(|_| MediaError::Disconnected)
    }

    pub fn subscribe(&self, id: OutputId, route: Route, kbps: u32) -> Result<Header, MediaError> {
        let (reply, result) = bounded(1);
        self.send(Message::Subscribe(id, route, kbps, reply))?;
        result
            .recv_timeout(CONTROL_TIMEOUT)
            .map_err(|_| MediaError::Timeout)?
    }

    pub fn remove(&self, id: OutputId) -> Result<(), MediaError> {
        let (reply, result) = bounded(1);
        self.send(Message::Remove(id, reply))?;
        result
            .recv_timeout(CONTROL_TIMEOUT)
            .map_err(|_| MediaError::Timeout)?
    }
}

#[derive(Default)]
pub(super) struct Owner(Option<JoinHandle<Result<(), MediaError>>>);
impl Owner {
    pub fn start(&mut self, port: &Port, lanes: &Lanes) -> Result<(), MediaError> {
        if self.failed() {
            // service() retires failed destinations one by one. Do not lose
            // that failure or reuse their tokens during a manual restart.
            if lanes
                .iter()
                .any(|lane| lane.outputs.read().iter().any(Option::is_some))
            {
                return Err(MediaError::Disconnected);
            }
            if self.stop(port, Instant::now()).is_err() {
                tracing::warn!("restarting failed AAC worker after its last subscriber detached");
            }
        }
        if self.0.is_none() {
            let (tx, rx) = bounded(MAX_PENDING);
            let lanes = lanes.clone();
            let count = port.count.clone();
            self.0 = Some(
                thread::Builder::new()
                    .name("bus-aac".into())
                    .spawn(move || {
                        let result = Router::default().run(&rx, &lanes, &count);
                        count.store(0, Ordering::Release);
                        result
                    })?,
            );
            *port.tx.write() = Some(tx);
        }
        Ok(())
    }
    pub fn failed(&self) -> bool {
        self.0.as_ref().is_some_and(JoinHandle::is_finished)
    }
    pub fn stop(&mut self, port: &Port, deadline: Instant) -> Result<(), MediaError> {
        port.tx.write().take();
        let Some(join) = self.0.take() else {
            return Ok(());
        };
        while !join.is_finished() {
            if Instant::now() >= deadline {
                self.0 = Some(join);
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
        join.join().map_err(|_| MediaError::Disconnected)?
    }
}

struct Track {
    encoder: AudioEncoder,
    clips: u64,
}

#[derive(Default)]
struct Router {
    tracks: [Option<Track>; 3],
    routes: [Option<Route>; 4],
    kbps: u32,
    origin: Option<i64>,
    history: VecDeque<Mix>,
}

impl Router {
    fn run(
        &mut self,
        rx: &Receiver<Message>,
        lanes: &Lanes,
        count: &AtomicU8,
    ) -> Result<(), MediaError> {
        self.history.reserve(HISTORY);
        for event in rx {
            match event {
                Message::Samples(mix) => self.encode(mix, lanes)?,
                Message::Subscribe(id, route, kbps, reply) => {
                    let result = self.subscribe(id, route, kbps);
                    self.publish(count);
                    let _ = reply.send(result);
                }
                Message::Remove(id, reply) => {
                    let result = self.remove(id, lanes);
                    self.publish(count);
                    let _ = reply.send(result);
                }
            }
        }
        for bus in AudioBusId::ALL {
            self.flush(bus, lanes)?;
        }
        Ok(())
    }

    fn publish(&self, count: &AtomicU8) {
        count.store(
            self.tracks.iter().map(|t| u8::from(t.is_some())).sum(),
            Ordering::Release,
        );
    }

    fn used(&self, bus: AudioBusId) -> bool {
        self.routes.iter().flatten().any(|r| r.bus == bus)
    }

    fn subscribe(&mut self, id: OutputId, route: Route, kbps: u32) -> Result<Header, MediaError> {
        if self.routes.iter().all(Option::is_none) {
            self.kbps = kbps;
        }
        let index = route.bus.index();
        if self.tracks[index].is_none() {
            let mut encoder = AudioEncoder::new(self.kbps)?;
            // A cold bus starts on the same 1024-sample grid as the running
            // buses. Replay bounded PCM history to warm the analysis window
            // and delay line. Never publish priming, replay or padded tails.
            if let Some(origin) = self.origin {
                encoder.align_grid(
                    origin,
                    self.history.front().ok_or(MediaError::Disconnected)?[index]
                        .pts
                        .0,
                );
                for frame in &self.history {
                    encoder.encode(&frame[index], |_| {})?;
                }
            }
            let clips = encoder.clipped_samples();
            self.tracks[index] = Some(Track { encoder, clips });
        }
        if let Some(old) = self.routes[id.index()].replace(route) {
            if !self.used(old.bus) {
                self.tracks[old.bus.index()] = None;
            }
        }
        let encoder = &self.tracks[index]
            .as_ref()
            .ok_or(MediaError::Disconnected)?
            .encoder;
        Ok(Header {
            name: encoder.name(),
            bitrate: self.kbps,
            data: encoder.extradata().to_vec(),
        })
    }

    fn remove(&mut self, id: OutputId, lanes: &Lanes) -> Result<(), MediaError> {
        let Some(old) = self.routes[id.index()] else {
            return Ok(());
        };
        let last = self
            .routes
            .iter()
            .flatten()
            .filter(|r| r.bus == old.bus)
            .count()
            == 1;
        let result = if last {
            self.flush(old.bus, lanes)
        } else {
            Ok(())
        };
        self.routes[id.index()] = None;
        if self.routes.iter().all(Option::is_none) {
            self.history.clear();
            self.origin = None;
        }
        result
    }

    fn flush(&mut self, bus: AudioBusId, lanes: &Lanes) -> Result<(), MediaError> {
        if let Some(mut track) = self.tracks[bus.index()].take() {
            track
                .encoder
                .flush(|p| Self::emit(lanes, &self.routes, bus, p))?;
        }
        Ok(())
    }

    fn encode(&mut self, mix: Mix, lanes: &Lanes) -> Result<(), MediaError> {
        if self.routes.iter().all(Option::is_none) {
            return Ok(());
        }
        self.origin.get_or_insert(mix[0].pts.0);
        for bus in AudioBusId::ALL {
            let index = bus.index();
            if let Some(track) = &mut self.tracks[index] {
                track
                    .encoder
                    .encode(&mix[index], |p| Self::emit(lanes, &self.routes, bus, p))?;
                let now = track.encoder.clipped_samples();
                if now > track.clips {
                    for (i, lane) in lanes.iter().enumerate() {
                        if self
                            .routes
                            .iter()
                            .flatten()
                            .any(|r| r.lane == i && r.bus == bus)
                        {
                            lane.clips.fetch_add(now - track.clips, Ordering::Relaxed);
                        }
                    }
                    track.clips = now;
                }
            }
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(mix);
        Ok(())
    }

    fn emit(
        lanes: &Lanes,
        routes: &[Option<Route>; 4],
        bus: AudioBusId,
        mut packet: EncodedPacket,
    ) {
        packet.audio_bus = bus;
        let packet = Arc::new(packet);
        for (index, lane) in lanes.iter().enumerate() {
            let recipients = std::array::from_fn(|i| {
                routes[i]
                    .filter(|r| r.lane == index && r.bus == bus)
                    .map_or(0, |r| r.token)
            });
            if recipients != [0; 4] {
                let _ = lane.send(
                    |_| {
                        Ok(Some(Work::Audio(Unit {
                            packet: packet.clone(),
                            recipients,
                        })))
                    },
                    &lane.lost_a,
                );
            }
        }
    }
}
