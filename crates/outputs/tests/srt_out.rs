//! Exercise the real transport in both directions. The optional end-to-end
//! test requires ffmpeg with libx264. No credentials enter subprocess arguments.
#![cfg(feature = "srt")]
#![forbid(unsafe_code)]
use std::{
    net::UdpSocket,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use outputs::SrtOutput;
use skmix_config::{SecretString, SrtMode, SrtOutputConfig};
use skmix_core::{
    AudioFormat, ChannelId, FramePool, InputReceiver, InputSender, MediaError, VideoInput,
};
use skmix_inputs::{InputPools, SrtConfig, SrtInput};

fn config(mode: SrtMode) -> SrtOutputConfig {
    let port = UdpSocket::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    SrtOutputConfig {
        audio_bus: skmix_core::AudioBusId::Master,
        enabled: true,
        mode,
        address: "127.0.0.1".into(),
        port,
        latency_ms: 120,
        passphrase: Some(SecretString::new(format!(
            "loop-{}-{port}",
            std::process::id()
        ))),
        stream_id: Some(format!("test-{port}")),
    }
}

#[test]
fn invalid_options_never_echo_secrets() {
    let mut cfg = config(SrtMode::Caller);
    let cancel = Arc::new(AtomicBool::new(false));
    cfg.passphrase = Some(SecretString::new("x".repeat(80)));
    let secret = cfg.passphrase.as_ref().unwrap().expose_secret();
    assert!(!format!("{cfg:?}").contains(secret));
    let err = SrtOutput::connect(&cfg, &cancel).err().unwrap();
    assert!(matches!(err, MediaError::InvalidConfig(_)));
    assert!(!format!("{err:?} {err}").contains(secret));
    cfg.port = 0;
    assert!(matches!(
        SrtOutput::connect(&cfg, &cancel),
        Err(MediaError::InvalidConfig(_))
    ));
}

fn generate_ts() -> Vec<u8> {
    let mut ffmpeg = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        ffmpeg.creation_flags(0x0800_0000);
    }
    let run = ffmpeg
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=523:sample_rate=48000",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-bf",
            "2",
            "-g",
            "25",
            "-t",
            "4",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(run.status.success() && run.stdout.len() > 1316 && run.stdout.len() % 188 == 0);
    run.stdout
}

fn start_peer(cfg: &SrtOutputConfig) -> (SrtInput, InputReceiver, InputPools) {
    let mode = match cfg.mode {
        SrtMode::Caller => SrtMode::Listener,
        SrtMode::Listener => SrtMode::Caller,
    };
    let config = SrtConfig {
        mode,
        address: cfg.address.clone(),
        port: cfg.port,
        latency_ms: cfg.latency_ms,
        stream_id: cfg.stream_id.clone(),
        passphrase: cfg.passphrase.clone(),
    };
    let pools = InputPools {
        video: FramePool::new("rx-video", 8, 512 * 180 * 3 / 2),
        audio: FramePool::new("rx-audio", 24, 65536),
    };
    let mut input = SrtInput::new(ChannelId::ALL[0], pools.clone(), config).with_hw_decode(false);
    let (tx, rx) = InputSender::new(16);
    input.start(tx).unwrap();
    (input, rx, pools)
}

fn pump(cfg: &SrtOutputConfig, ts: &[u8], cancel: &Arc<AtomicBool>) {
    let mut socket = SrtOutput::connect(cfg, cancel).unwrap();
    // A publisher joining mid-GOP can wait for the next IDR before sending
    // any TS. The receiver's 400 ms steady-state timeout must not apply here.
    if cfg.mode == SrtMode::Caller {
        thread::sleep(Duration::from_millis(650));
    }
    let start = Instant::now();
    for (i, chunk) in ts.chunks(1316).enumerate() {
        let target = Duration::from_secs(4) * u32::try_from(i).unwrap()
            / u32::try_from(ts.len().div_ceil(1316)).unwrap();
        thread::sleep(target.saturating_sub(start.elapsed()));
        socket.send(chunk).unwrap();
    }
    let encrypted = socket.aes128_active();
    let (rtt, loss, mbps) = socket.stats();
    let end = Instant::now();
    drop(socket);
    let elapsed = end.elapsed();
    println!("SRT {:?} aes128_active={encrypted} latency_ms=120 ts_bytes={} messages={} max_payload=1316 rtt_ms={rtt:.3} loss_pct={loss:.3} mbps={mbps:.3} close={elapsed:?}",cfg.mode,ts.len(),ts.len().div_ceil(1316));
    assert!(encrypted && rtt.is_finite() && loss >= 0.0 && mbps > 0.0);
    assert!(elapsed <= Duration::from_millis(500));
}

fn loopback(mode: SrtMode, ts: &[u8]) {
    let cfg = config(mode);
    let cancel = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            if mode == SrtMode::Caller {
                thread::sleep(Duration::from_millis(140));
            }
            pump(&cfg, ts, &cancel);
        });
        if mode == SrtMode::Listener {
            thread::sleep(Duration::from_millis(140));
        }
        let (mut input, rx, pools) = start_peer(&cfg);
        let mut images = 0;
        let mut blocks = 0;
        let mut peak = 0.0_f32;
        let mut pts = None;
        let start = Instant::now();
        while !worker.is_finished() && start.elapsed() < Duration::from_secs(9) {
            if let Some(frame) = rx.video.take() {
                assert_eq!((frame.format.width, frame.format.height), (320, 180));
                assert!(pts.is_none_or(|t| t < frame.pts.0));
                pts = Some(frame.pts.0);
                images += 1;
            }
            for frame in rx.audio.try_iter() {
                assert_eq!(frame.format, AudioFormat::STEREO_48K);
                for b in
                    frame.buffer.as_slice()[..frame.num_samples_per_channel * 8].chunks_exact(4)
                {
                    peak = peak.max(f32::from_le_bytes(b.try_into().unwrap()).abs());
                }
                blocks += 1;
            }
            thread::sleep(Duration::from_millis(1));
        }
        cancel.store(true, Ordering::Release);
        worker.join().unwrap();
        let before = Instant::now();
        input.stop().unwrap();
        println!("SRT paired input {:?} decoded_video={images} decoded_audio={blocks} peak={peak} input_stop={:?}",mode,before.elapsed());
        assert!(images >= 50 && blocks > 80 && peak > 0.01);
        drop((input, rx));
        for pool in [pools.video, pools.audio] {
            assert_eq!(pool.stats().in_use, 0);
            assert_eq!(pool.stats().acquire_failures, 0);
        }
    });
}

#[test]
#[ignore = "Requires ffmpeg/libx264 and two free temporary localhost ports."]
fn aes128_both_roles_real_transport() {
    let ts = generate_ts();
    loopback(SrtMode::Caller, &ts);
    loopback(SrtMode::Listener, &ts);
}
