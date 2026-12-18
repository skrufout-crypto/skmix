//! Finite, instrumented SKMIX session driven by `scripts/bench_encode.py`.
//! No capture device, display, network, muxer, or packet observer on the hot path.
#![forbid(unsafe_code)]

#[cfg(not(all(feature = "gpu", feature = "gpl-codecs")))]
fn main() {
    eprintln!("Build the encode_bench example with --features gpu,gpl-codecs");
    std::process::exit(2)
}

#[cfg(all(feature = "gpu", feature = "gpl-codecs"))]
fn main() {
    bench::run();
}

#[cfg(all(feature = "gpu", feature = "gpl-codecs"))]
mod bench {
    use crossbeam_channel::{bounded, Receiver, Sender};
    use encode::VideoEncoder;
    use mixer::{
        BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools, RenderJob,
        HEIGHT, WIDTH,
    };
    use skmix_config::{AppConfig, EncodeConfig, VideoEncodeProfile};
    use skmix_core::{
        AudioFrame, ClockTick, ColorMatrix, ColorRange, EncodedPacket, FramePool, FrameRate,
        InputSender, InputStatus, PixelFormat, Pts90k, TelemetrySnapshot, VideoFormat, VideoFrame,
    };
    use std::{
        collections::BTreeMap,
        fs::File,
        io::{self, BufWriter, Read, Write},
        path::Path,
        thread,
        time::Instant,
    };

    const RATE: FrameRate = FrameRate::Fps60;
    const SIZE: usize = WIDTH as usize * HEIGHT as usize * 3 / 2;

    struct Inbox {
        tx: Sender<VideoFrame>,
        ticks: Vec<ClockTick>,
        pressure: usize,
        max_queue: usize,
    }

    impl MixerSink for Inbox {
        fn audio(&mut self, _: AudioFrame) {}

        fn nv12_lanes(&self) -> [bool; 2] {
            [true, false]
        }

        fn video(&mut self, frame: ProgramFrame) {
            assert_eq!(frame.job.source(), 0);
            // Preserve every picture for objective scoring, but explicitly
            // flag a run that could not keep up with the live queue limit.
            if let Err(full) = self.tx.try_send(frame.nv12) {
                self.pressure += 1;
                self.tx.send(full.into_inner()).unwrap();
            }
            self.max_queue = self.max_queue.max(self.tx.len());
        }

        fn tick(&mut self, tick: ClockTick, job: Option<RenderJob>, stats: &TelemetrySnapshot) {
            assert_eq!(job.unwrap().source(), 0);
            assert_eq!(stats.mixer.program_drops, 0);
            assert_eq!(stats.mixer.uploads[0], self.ticks.len() as u64 + 1);
            self.ticks.push(tick);
        }
    }

    struct Stream {
        header: Vec<u8>,
        // Decode order. The packet callback stamps time before any disk I/O.
        packets: Vec<(Instant, EncodedPacket)>,
    }

    fn worker(
        profile: &VideoEncodeProfile,
        count: usize,
        rx: &Receiver<VideoFrame>,
        ready: &Sender<()>,
        result: &Sender<Stream>,
    ) {
        let mut codec = VideoEncoder::new(profile, RATE).expect("encoder not available");
        assert!(!codec.degraded(), "refusing to report a fallback profile");
        let mut stream = Stream {
            header: codec.extradata().to_vec(),
            packets: Vec::with_capacity(count),
        };
        let mut emit = |packet| stream.packets.push((Instant::now(), packet));
        ready.send(()).unwrap();
        for _ in 0..count {
            let video = rx.recv().unwrap();
            codec.encode(&video, false, &mut emit).unwrap();
        }
        codec.flush(emit).unwrap();
        assert_eq!(stream.packets.len(), count);
        // Stop counters after the delayed packets, before codec teardown or file I/O.
        signal("done");
        result.send(stream).unwrap();
    }

    fn preload(path: &Path) -> Vec<VideoFrame> {
        let format = VideoFormat {
            width: WIDTH,
            height: HEIGHT,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(60.0),
        };
        let mut raw = File::open(path).unwrap();
        let size = usize::try_from(raw.metadata().unwrap().len()).unwrap();
        assert!(size % SIZE == 0 && (1..=600).contains(&(size / SIZE)));
        let pool = FramePool::new("bench", size / SIZE, SIZE);
        (0..size / SIZE)
            .map(|i| {
                let mut buffer = pool.try_acquire().unwrap();
                raw.read_exact(buffer.as_mut_slice()).unwrap();
                let pts = Pts90k(i64::try_from(i).unwrap() * RATE.pts_increment_90khz());
                VideoFrame::new(
                    buffer.into_shared(),
                    format,
                    1,
                    pts,
                    Instant::now(),
                    i as u64,
                )
                .unwrap()
            })
            .collect()
    }

    fn signal(label: &str) {
        println!("{label}");
        io::stdout().flush().unwrap();
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "go", "observer disconnected");
    }

    fn save(dir: &Path, stream: Stream, ticks: &[ClockTick], input: &[Instant]) {
        let mut raw = BufWriter::new(File::create_new(dir.join("video.h264")).unwrap());
        let mut log = BufWriter::new(File::create_new(dir.join("frames.csv")).unwrap());
        writeln!(log, "frame,pts,dts,size,missed,ingress_us,tick_us").unwrap();
        let mut starts: BTreeMap<_, _> = ticks
            .iter()
            .zip(input)
            .enumerate()
            .map(|(i, (t, instant))| (t.pts.0, (i, t, instant)))
            .collect();
        assert_eq!(starts.len(), stream.packets.len());
        raw.write_all(&stream.header).unwrap();
        let mut previous = i64::MIN;
        for (now, packet) in stream.packets {
            let (i, t, instant) = starts
                .remove(&packet.pts.0)
                .expect("missing or duplicate PTS");
            assert!(packet.dts.0 > previous);
            previous = packet.dts.0;
            writeln!(
                log,
                "{i},{},{},{},{},{},{}",
                packet.pts.0,
                packet.dts.0,
                packet.data.len(),
                t.missed_ticks,
                now.duration_since(*instant).as_micros(),
                now.duration_since(t.actual_instant).as_micros()
            )
            .unwrap();
            raw.write_all(&packet.data).unwrap();
        }
        assert!(starts.is_empty());
        raw.flush().unwrap();
        log.flush().unwrap();
    }

    pub fn run() {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        if args.first().is_some_and(|s| s == "--probe") {
            println!("{:?}", encode::probe_available_encoders());
            return;
        }
        assert_eq!(
            args.len(),
            3,
            "bench input.nv12 profile.json empty_output_dir"
        );
        let params: EncodeConfig = serde_json::from_reader(File::open(&args[1]).unwrap()).unwrap();
        let frames = preload(Path::new(&args[0]));
        let count = frames.len();
        let mut cfg = AppConfig::sports(RATE);
        // This fixture always scores the native 60p stream, one frame per tick.
        cfg.encode.stream_dither = params.stream_dither;
        let engine = MixerEngine::new(
            &cfg.project,
            BackendChoice::Gpu,
            ProgramPools::new(22),
            false,
        )
        .unwrap()
        .with_encode(&cfg.encode)
        .unwrap();
        let (sources, inputs): (Vec<_>, Vec<_>) = (0..4).map(|_| InputSender::new(4)).unzip();
        let inputs = inputs.try_into().unwrap_or_else(|_| unreachable!());
        let mut session = MixerSession::new(
            engine,
            inputs,
            FramePool::new("pcm", 16, 16_384),
            &cfg.audio,
        )
        .unwrap();
        sources[0].set_status(InputStatus::Active {
            format: frames[0].format,
        });
        let (tx, rx) = bounded(16);
        let (ready, initialized) = bounded(0);
        let (results, stream) = bounded(0);
        let task = thread::spawn(move || worker(&params.stream, count, &rx, &ready, &results));
        initialized.recv().unwrap();
        let mut sink = Inbox {
            tx,
            ticks: Vec::with_capacity(count),
            pressure: 0,
            max_queue: 0,
        };
        let mut starts = Vec::with_capacity(count);
        {
            let _priority = skmix_platform::ProAudio::enter();
            signal("ready");
            // Preserve the original pool references until after measurement.
            for mut frame in frames.iter().cloned() {
                frame.capture_instant = Instant::now();
                starts.push(frame.capture_instant);
                sources[0].push_video(frame);
                session.step([], &mut sink).unwrap();
            }
            session.finish(&mut sink).unwrap();
        }
        assert_eq!(sink.ticks.len(), count);
        let packets = stream.recv().unwrap();
        task.join().unwrap();
        save(Path::new(&args[2]), packets, &sink.ticks, &starts);
        println!("{} {}", sink.pressure, sink.max_queue);
    }
}
