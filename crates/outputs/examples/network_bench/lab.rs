use std::{
    env,
    fs::File,
    io::{BufReader, Read},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[path = "srt.rs"]
mod srt;

use encode::{CodecConfig, PacketQueue};
use outputs::OutputWorker;
use skmix_config::{AppConfig, OutputsConfig};
use skmix_core::{AudioBusId, EncodedPacket, FrameRate, OutputId, Pts90k, StreamKind};

const FPS: FrameRate = FrameRate::Fps60;
const CLOCK: u64 = 90_000;
const VIDEO: u64 = 1_500;
const AUDIO: u64 = 1_920;

struct Clip {
    codec: CodecConfig,
    video: Vec<Arc<Vec<u8>>>,
    audio: Vec<Arc<Vec<u8>>>,
}

fn unit(input: &mut BufReader<File>) -> Vec<u8> {
    let mut size = [0; 4];
    input.read_exact(&mut size).unwrap();
    let len = u32::from_le_bytes(size);
    assert!((1..=4_000_000).contains(&len));
    let mut data = vec![0; usize::try_from(len).unwrap()];
    input.read_exact(&mut data).unwrap();
    data
}

impl Clip {
    fn new(dir: &Path) -> Self {
        let mut v = BufReader::new(File::open(dir.join("video.bin")).unwrap());
        let mut a = BufReader::new(File::open(dir.join("audio.bin")).unwrap());
        let codec = CodecConfig {
            fps: FPS,
            video_extradata: unit(&mut v),
            audio_extradata: vec![0x11, 0x90],
            video_kbps: 8000,
            audio_kbps: 192,
        };
        Self {
            codec,
            video: (0..480).map(|_| Arc::new(unit(&mut v))).collect(),
            audio: (0..375).map(|_| Arc::new(unit(&mut a))).collect(),
        }
    }

    fn send(&self, seconds: u64, mut send: impl FnMut(u64, Arc<EncodedPacket>)) {
        let now = Instant::now();
        let (mut video, mut audio) = (0, 0);
        while video.min(audio) < seconds * CLOCK {
            let frame = video <= audio;
            let (kind, seq, step, data) = if frame {
                (StreamKind::VideoH264, &mut video, VIDEO, &self.video)
            } else {
                (StreamKind::AudioAac, &mut audio, AUDIO, &self.audio)
            };
            let pts = Pts90k(i64::try_from(*seq).unwrap());
            let sequence = *seq / step;
            let index = usize::try_from(sequence).unwrap() % data.len();
            let packet = EncodedPacket {
                audio_bus: AudioBusId::Master,
                kind,
                data: data[index].clone(),
                pts,
                dts: pts,
                duration_90k: i64::try_from(step).unwrap(),
                is_keyframe: frame && index % 60 == 0,
                sequence,
            };
            let target = Duration::from_nanos(*seq * 1_000_000_000 / CLOCK);
            thread::sleep(target.saturating_sub(now.elapsed()));
            send(*seq, Arc::new(packet));
            *seq += step;
        }
        thread::sleep(Duration::from_secs(seconds).saturating_sub(now.elapsed()));
    }
}

fn output(id: OutputId, cfg: &OutputsConfig, clip: &Clip) -> (OutputWorker, PacketQueue) {
    let q = PacketQueue::new(192);
    let worker = OutputWorker::start(id, cfg, clip.codec.clone(), q.clone()).unwrap();
    (worker, q)
}

fn finish(label: &str, w: &mut OutputWorker, seconds: u64) {
    let t = Instant::now();
    w.stop().unwrap();
    let elapsed = t.elapsed().as_micros();
    let s = w.stats();
    println!("{label} sec={seconds} video={} audio={} drops={} skipped={} reconnects={} queued={} stop_us={elapsed}", s.video, s.audio, s.dropped, s.skipped, s.reconnects, s.queued);
    assert_eq!((s.video, s.audio), (seconds * 60, seconds * 375 / 8));
    assert_eq!((s.dropped, s.skipped, s.reconnects, s.queued), (0, 0, 0, 0));
}

fn rtmp(clip: &Clip, seconds: u64, plain: u16, tls: u16, tls_seconds: u64) {
    assert!(tls_seconds <= seconds && tls_seconds % 8 == 0);
    let mut cfg = AppConfig::sports(FPS).outputs;
    for (out, (protocol, port)) in cfg.rtmp.iter_mut().zip([("rtmp", plain), ("rtmps", tls)]) {
        out.url = format!("{protocol}://127.0.0.1:{port}/live");
        out.stream_key = String::from("probe").into();
        out.enabled = true;
    }
    let (mut a, qa) = output(OutputId::Rtmp1, &cfg, clip);
    let (mut b, qb) = output(OutputId::Rtmp2, &cfg, clip);
    let mut peak = [0; 2];
    let mut max_gap = Duration::ZERO;
    let mut last = Instant::now();
    clip.send(seconds, |t, p| {
        let now = Instant::now();
        max_gap = max_gap.max(now.duration_since(last));
        last = now;
        if t < tls_seconds * CLOCK {
            assert!(qb.try_push(p.clone()).is_ok());
        }
        assert!(qa.try_push(p.clone()).is_ok());
        if t == tls_seconds * CLOCK && p.kind == StreamKind::VideoH264 {
            finish("rtmps", &mut b, tls_seconds);
        }
        peak[0] = peak[0].max(qa.len());
        peak[1] = peak[1].max(qb.len());
    });
    if tls_seconds == seconds {
        finish("rtmps", &mut b, tls_seconds);
    }
    finish("rtmp", &mut a, seconds);
    println!(
        "producer_max_gap_us={} peak_queues={peak:?}",
        max_gap.as_micros()
    );
}

pub(super) fn run() {
    let args: Vec<_> = env::args().collect();
    assert_eq!(args.len(), 7, "use scripts/network_lab.py");
    let clip = Clip::new(Path::new(&args[2]));
    let seconds = args[3].parse().unwrap();
    assert!((1..=86400).contains(&seconds) && seconds % 8 == 0);
    let port = args[4].parse().unwrap();
    let peer = args[5].parse().unwrap();
    match args[1].as_str() {
        "rtmp" => rtmp(&clip, seconds, port, peer, args[6].parse().unwrap()),
        "srt" => srt::run(&clip, seconds, port, peer, args[6].parse().unwrap()),
        _ => panic!("use scripts/network_lab.py"),
    }
}
