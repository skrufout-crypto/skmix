use std::{
    fs::File,
    io::Write,
    net::UdpSocket,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use skmix_config::SrtMode;
use skmix_core::InputStatus;

use super::{check_status, idle_stop, monitor::Monitor, peer, Lane, Peer, POLL, STOP};

struct Report {
    file: File,
    path: PathBuf,
    monitor: Monitor,
    mode: SrtMode,
    port: u16,
}

impl Report {
    fn line(&mut self, text: &str) {
        peer::verify_text(text);
        writeln!(self.file, "{text}").unwrap();
        println!("{text}");
    }

    fn new(mode: SrtMode, long: bool, folder: &Path) -> Self {
        let (name, port) = match mode {
            SrtMode::Caller => ("caller", 9001),
            SrtMode::Listener => ("listener", 9000),
        };
        let suffix = if long { "" } else { "_preflight" };
        let path = folder.join(format!("srt_{name}{suffix}.log"));
        let file = File::create(&path).unwrap();
        let mut monitor = Monitor::new();
        let warm = monitor.sample();
        let mut this = Self {
            file,
            path,
            monitor,
            mode,
            port,
        };
        this.line(&format!(
            "{mode:?} 127.0.0.1:{port} latency_ms=120 AES128 H264/AAC 1080p60 CBR10M \
             native_NV12 stereo48k pid={} cold_idle={warm:?}",
            std::process::id()
        ));
        this
    }
}

#[derive(Default)]
struct Measurements {
    growth: i64,
    worst_loss: Duration,
    worst_recovery: Duration,
    worst_av: Duration,
    steady_drops: u64,
    steady_video_steps: u64,
    steady_audio_steps: u64,
    handles: Vec<usize>,
}

fn steady(lane: &Lane, long: bool, report: &mut Report, results: &mut Measurements) {
    let origin = lane.reader.read().first_video.unwrap();
    let mut baseline = None;
    let checkpoints = if long { 10 } else { 2 };
    let period = if long { 60 } else { 4 };
    for index in 1..=checkpoints {
        let seconds = index * period;
        loop {
            let counts = lane.reader.read();
            if counts.video.frames > seconds * 60
                && origin.elapsed() >= Duration::from_secs(seconds)
            {
                break;
            }
            assert!(
                origin.elapsed() < Duration::from_secs(seconds + 10),
                "insufficient video frames"
            );
            assert!(
                matches!(check_status(&lane.rx), InputStatus::Active { .. }),
                "unexpected loss"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let current = report.monitor.sample();
        results.growth = current.rss_bytes - *baseline.get_or_insert(current.rss_bytes);
        results.handles.push(current.handles);
        let stats = lane.input.stats();
        let counts = lane.reader.read();
        let slot = lane.rx.video.stats();
        let audio_drops = lane.rx.audio_drops();
        let span = counts.last_video.unwrap().duration_since(origin);
        results.steady_drops = slot.overwritten_drops + audio_drops;
        results.steady_video_steps = counts.video.bad_steps;
        results.steady_audio_steps = counts.audio.bad_steps;
        report.line(&format!(
            "steady={seconds}s capture_span_ms={} mode={} rss_bytes={} growth_bytes={} handles={} \
             packets={} rtt_ms={:.4} loss_pct={:.6} mbps={:.3} video={:?} audio={:?} samples={} \
             overwritten={} audio_drops={} pool_in_use={}/{} max_observer_gap_us={}",
            span.as_millis(),
            lane.input.decode_mode(),
            current.rss_bytes,
            results.growth,
            current.handles,
            stats.packets,
            stats.rtt_ms,
            stats.loss_pct,
            stats.mbps,
            counts.video,
            counts.audio,
            counts.samples,
            slot.overwritten_drops,
            audio_drops,
            lane.pools.video.stats().in_use,
            lane.pools.audio.stats().in_use,
            counts.max_poll.as_micros()
        ));
        assert!(counts.audible);
        assert!(stats.packets > 0 && stats.mbps.is_finite() && stats.mbps > 0.0);
        assert!(stats.rtt_ms.is_finite() && stats.rtt_ms >= 0.0);
        assert!((0.0..=100.0).contains(&stats.loss_pct));
    }
}

fn restart(
    lane: &Lane,
    peer: Peer,
    path: &Path,
    report: &mut Report,
    results: &mut Measurements,
) -> Peer {
    let pid = peer.pid();
    let killed = Instant::now();
    peer.kill();
    let lost = loop {
        if matches!(
            check_status(&lane.rx),
            InputStatus::SignalLost | InputStatus::Reconnecting { .. }
        ) {
            break killed.elapsed();
        }
        assert!(
            killed.elapsed() < Duration::from_secs(8),
            "missing SignalLost or Reconnecting"
        );
        thread::sleep(POLL);
    };
    thread::sleep(Duration::from_millis(250));
    let prior = lane.reader.read();
    let relaunched = Instant::now();
    let mut next = Peer::spawn(report.mode, report.port, path);
    let (active, av) = lane.wait_active(&mut next, relaunched, prior);
    // Let decoder/device setup and native socket garbage collection settle.
    thread::sleep(Duration::from_millis(1500));
    next.check();
    assert!(matches!(check_status(&lane.rx), InputStatus::Active { .. }));
    let stats = lane.input.stats();
    let handles = report.monitor.sample().handles;
    results.handles.push(handles);
    report.line(&format!(
        "killed_pid={pid} next_pid={} loss_us={} active_us={} fresh_av_us={} handles={handles} \
         packets={} rtt_ms={:.4} loss_pct={:.6} mbps={:.3}",
        next.pid(),
        lost.as_micros(),
        active.as_micros(),
        av.as_micros(),
        stats.packets,
        stats.rtt_ms,
        stats.loss_pct,
        stats.mbps,
    ));
    results.worst_loss = results.worst_loss.max(lost);
    results.worst_recovery = results.worst_recovery.max(active);
    results.worst_av = results.worst_av.max(av);
    next
}

pub fn run(mode: SrtMode, long: bool) {
    let folder =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/Stage_03_Inputs_NDI_SRT");
    let path = folder.join("media/test_1080p60_10m.mp4");
    assert!(path.is_file(), "missing 1080p60 fixture");
    peer::enable_scan();
    let mut report = Report::new(mode, long, &folder);
    let idle = idle_stop(mode);
    report.line(&format!("{mode:?} idle_stop_us={}", idle.as_micros()));
    // Sample both idle states after the process has loaded the GPU driver.
    // Use another port and an independent input, including a complete teardown.
    let (warmup, peer) = Lane::start(mode, super::free_port(), &path, (1920, 1080));
    thread::sleep(Duration::from_secs(1));
    let (warm_stop, _) = warmup.stop();
    drop(peer);
    assert!(warm_stop <= STOP);
    thread::sleep(Duration::from_millis(1750));
    let warm_idle = report.monitor.sample();
    report.line(&format!(
        "warm_idle={warm_idle:?} warm_stop_us={}",
        warm_stop.as_micros()
    ));
    let (lane, mut source) = Lane::start(mode, report.port, &path, (1920, 1080));
    let mut results = Measurements::default();
    steady(&lane, long, &mut report, &mut results);
    let cycles = if long { 5 } else { 1 };
    for _ in 0..cycles {
        source = restart(&lane, source, &path, &mut report, &mut results);
    }
    let (elapsed, counts) = lane.stop();
    drop(source);
    // This is a separate resource check after asynchronous native cleanup.
    // The stop timer above covers the synchronous call only.
    thread::sleep(Duration::from_millis(1750));
    let after = report.monitor.sample();
    let released = UdpSocket::bind(("127.0.0.1", report.port)).is_ok();
    report.line(&format!(
        "cycles={cycles} max_loss_us={} max_active_us={} max_fresh_av_us={} active_stop_us={} \
         rss_growth_bytes={} steady_drops={} steady_video_bad_steps={} steady_audio_bad_steps={} \
         final_video={:?} final_audio={:?} active_handles={:?} after_stop={after:?} \
         port_released={released} in_use=0/0 debug_bytes={} secret_matches=0",
        results.worst_loss.as_micros(),
        results.worst_recovery.as_micros(),
        results.worst_av.as_micros(),
        elapsed.as_micros(),
        results.growth,
        results.steady_drops,
        results.steady_video_steps,
        results.steady_audio_steps,
        counts.video,
        counts.audio,
        results.handles,
        peer::verify_scan(),
    ));
    peer::verify_text(&std::fs::read_to_string(&report.path).unwrap());
    assert!(elapsed <= STOP);
    assert!(released);
    assert!(after.handles <= *results.handles.iter().max().unwrap());
    assert!(results.growth <= 10 * 1024 * 1024);
    assert_eq!(results.steady_drops, 0);
    assert_eq!(results.steady_video_steps, 0);
    assert_eq!(results.steady_audio_steps, 0);
    assert_eq!(counts.video.non_monotonic + counts.audio.non_monotonic, 0);
    assert!(results.worst_loss <= Duration::from_millis(1500));
    assert!(results.worst_recovery <= Duration::from_secs(3));
    assert!(results.worst_av <= Duration::from_secs(3));
}
