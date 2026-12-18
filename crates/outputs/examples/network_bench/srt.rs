use std::{
    env, thread,
    time::{Duration, Instant, SystemTime},
};

use serde_json::json;
use skmix_config::{AppConfig, OutputsConfig, SrtMode};
use skmix_core::{
    ChannelId, FramePool, InputReceiver, InputSender, InputStatus, OutputId, VideoInput,
};
use skmix_inputs::{InputPools, SrtConfig, SrtInput};

use super::{output, Clip, FPS};

fn input(peer: u16, cfg: &OutputsConfig, pools: &InputPools) -> (SrtInput, InputReceiver) {
    let source = SrtConfig {
        mode: SrtMode::Listener,
        address: cfg.srt.address.clone(),
        port: peer,
        latency_ms: cfg.srt.latency_ms,
        stream_id: None,
        passphrase: cfg.srt.passphrase.clone(),
    };
    let mut input = SrtInput::new(ChannelId::ALL[0], pools.clone(), source).with_hw_decode(false);
    let (tx, rx) = InputSender::new(32);
    input.start(tx).unwrap();
    (input, rx)
}

fn observe(input: &SrtInput, rx: &InputReceiver, duration: Duration) {
    let start = Instant::now();
    let mut mark = 0;
    let mut active = false;
    let mut frames = Vec::with_capacity(15_000);
    let mut samples = Vec::with_capacity(600);
    let mut poll_us = 0;
    let mut max_gap_us = 0;
    let mut peak = 0.0_f32;
    while start.elapsed() < duration {
        let us = start.elapsed().as_micros();
        max_gap_us = max_gap_us.max(us - poll_us);
        poll_us = us;
        let live = matches!(rx.status(), InputStatus::Active { .. });
        if us >= mark || live != active {
            samples.push((us, live, input.stats()));
            active = live;
            mark = us + 250_000;
        }
        if let Some(frame) = rx.video.take() {
            assert_eq!((frame.format.width, frame.format.height), (1920, 1080));
            frames.push((us, 'v', frame.pts.0, frame.sequence));
        }
        for a in rx.audio.try_iter() {
            for s in a.buffer.as_slice()[..a.num_samples_per_channel * 8].chunks_exact(4) {
                peak = peak.max(f32::from_le_bytes(s.try_into().unwrap()).abs());
            }
            frames.push((us, 'a', a.pts.0, a.sequence));
        }
        thread::sleep(Duration::from_millis(1));
    }
    for (us, live, s) in samples {
        println!(
            "{}",
            json!({
                "rx": us, "live": live, "packets": s.packets, "reported": s.loss_total,
                "received_retx": s.retransmitted_total, "late": s.late_drop_total, "rtt":s.rtt_ms
            })
        );
    }
    println!(
        "{}",
        json!({"max_poll_gap_us":max_gap_us,"observer_drops":rx.video.stats().overwritten_drops,
                         "audio_drops":rx.audio_drops(), "peak":peak, "frames":frames})
    );
    assert!(peak > 0.01);
}

pub(super) fn run(clip: &Clip, seconds: u64, port: u16, peer: u16, latency: u32) {
    assert!(seconds <= 120);
    let mut cfg = AppConfig::sports(FPS).outputs;
    cfg.srt.mode = SrtMode::Caller;
    cfg.srt.enabled = true;
    cfg.srt.address = "127.0.0.1".to_string();
    cfg.srt.port = port;
    cfg.srt.latency_ms = latency;
    cfg.srt.stream_id = None;
    cfg.srt.passphrase = Some(env::var("SKMIX_LAB_PASSPHRASE").unwrap().into());
    let pools = InputPools {
        video: FramePool::new("network-video", 12, 2048 * 1080 * 3 / 2),
        audio: FramePool::new("network-audio", 48, 65536),
    };
    let (mut input, rx) = input(peer, &cfg, &pools);
    thread::sleep(Duration::from_millis(160));
    let (mut worker, queue) = output(OutputId::Srt, &cfg, clip);
    thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let mut snapshots = Vec::with_capacity(300);
            clip.send(seconds, |t, p| {
                if t % 45_000 == 0 && p.kind == skmix_core::StreamKind::VideoH264 {
                    snapshots.push((t, worker.stats()));
                }
                let _ = queue.try_push(p);
            });
            for (t,s) in snapshots {
                    println!("{}", json!({"tx":t,"sent":s.srt_sent,"reported":s.srt_loss_reports,
                              "retransmitted":s.srt_retransmitted,"late":s.srt_late_drops,"retries":s.reconnects}));
            }
        });
        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        println!("{}", json!({"epoch_us":epoch.as_micros()}));
        observe(
            &input,
            &rx,
            Duration::from_secs(seconds) + Duration::from_millis(180),
        );
        sender.join().unwrap();
    });
    let t = Instant::now();
    worker.stop().unwrap();
    let tx_us = t.elapsed().as_micros();
    let s = worker.stats();
    let t = Instant::now();
    input.stop().unwrap();
    let rx_us = t.elapsed().as_micros();
    drop((input, rx));
    let in_use = pools.video.stats().in_use + pools.audio.stats().in_use;
    println!(
        "{}",
        json!({"tx_video":s.video,"tx_audio":s.audio,"tx_drops":s.dropped,
          "tx_skipped":s.skipped,"retries":s.reconnects,"tx_stop_us":tx_us,"rx_stop_us":rx_us,"in_use":in_use})
    );
    assert_eq!(in_use, 0);
}
