use std::{
    fs::File,
    io::{ErrorKind, Write},
    net::{TcpListener, TcpStream},
    process::Child,
    thread,
    time::{Duration, Instant},
};

use inputs::H264StreamInput;
use skmix_core::{InputReceiver, InputStatus};

use super::{
    artifacts, begin, ffmpeg, fixture, monitor::Monitor, pools, stop, synthesize, verify_video, ID,
    POLL, STOP_LIMIT,
};

const LOSS_LIMIT: Duration = Duration::from_millis(1500);
const RECOVERY_LIMIT: Duration = Duration::from_secs(3);

fn endpoint() -> (String, TcpListener) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    (
        format!("tcp://{}", listener.local_addr().unwrap()),
        listener,
    )
}

fn accept(listener: &TcpListener) -> TcpStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((socket, _)) => return socket,
            Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(error) => panic!("local accept: {error}"),
        }
        assert!(start.elapsed() < Duration::from_secs(3), "not connected");
    }
}

pub fn check_stop(log: &mut impl Write) {
    check_stalled_read(log);
    let pools = pools();
    let (url, server) = endpoint();
    let mut silent = H264StreamInput::new(ID, pools.clone(), url, 5000, false);
    let rx = begin(&mut silent);
    let peer = accept(&server);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rx.status(), InputStatus::Connecting);
    let delay = stop(&mut silent, rx, &pools);
    writeln!(
        log,
        "silent TCP peer, rw_timeout_ms=5000 stop_us={}",
        delay.as_micros()
    )
    .unwrap();
    // Keep the accepted socket open until the interrupt has returned.
    drop(peer);
    assert!(delay <= STOP_LIMIT, "silent socket stop: {delay:?}");

    let (url, closed) = endpoint();
    drop(closed);
    let mut unavailable = H264StreamInput::new(ID, pools.clone(), url, 5000, false);
    let rx = begin(&mut unavailable);
    let initial = rx.status();
    thread::sleep(Duration::from_millis(15));
    let state = rx.status();
    let delay = stop(&mut unavailable, rx, &pools);
    writeln!(
        log,
        "unavailable TCP port initial={initial:?} before_stop={state:?} stop_us={}",
        delay.as_micros()
    )
    .unwrap();
    assert!(matches!(
        state,
        InputStatus::Connecting | InputStatus::SignalLost | InputStatus::Reconnecting { .. }
    ));
    assert!(delay <= STOP_LIMIT, "closed port stop: {delay:?}");

    let (url, server) = endpoint();
    let mut timeout = H264StreamInput::new(ID, pools.clone(), url, 350, false);
    let started = Instant::now();
    let rx = begin(&mut timeout);
    let peer = accept(&server);
    while !matches!(
        rx.status(),
        InputStatus::SignalLost | InputStatus::Reconnecting { .. }
    ) {
        assert!(
            started.elapsed() < LOSS_LIMIT,
            "rw_timeout_ms ignored: {:?}",
            rx.status()
        );
        thread::sleep(POLL);
    }
    let elapsed = started.elapsed();
    let delay = stop(&mut timeout, rx, &pools);
    drop(peer);
    writeln!(
        log,
        "silent TCP peer rw_timeout_ms=350 detected_us={} stop_us={}",
        elapsed.as_micros(),
        delay.as_micros()
    )
    .unwrap();
    assert!(delay <= STOP_LIMIT);
}

// Exercise av_read_frame after successful probing and video delivery. A silent
// peer from byte zero would exercise only the input-opening interrupt.
fn check_stalled_read(log: &mut impl Write) {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("burst.ts");
    synthesize(&fixture, false);
    let pools = pools();
    let (url, server) = endpoint();
    let mut input = H264StreamInput::new(ID, pools.clone(), url, 5000, false);
    let rx = begin(&mut input);
    let mut peer = accept(&server);
    peer.set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    peer.write_all(&std::fs::read(fixture).unwrap()).unwrap();
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "no MPEG-TS burst: {:?}",
            rx.status()
        );
        if rx
            .video
            .last_push_instant()
            .is_some_and(|last| last.elapsed() > Duration::from_millis(200))
        {
            break;
        }
        thread::sleep(POLL);
    }
    assert!(matches!(rx.status(), InputStatus::Active { .. }));
    let count = rx.video.stats().pushed;
    let delay = stop(&mut input, rx, &pools);
    drop(peer);
    writeln!(
        log,
        "stalled TCP read after {count} video frames rw_timeout_ms=5000 stop_us={}",
        delay.as_micros()
    )
    .unwrap();
    assert!(delay <= STOP_LIMIT, "stalled read stop: {delay:?}");
}

// Kill and reap the actual muxer on every path, including a failed assertion.
struct Source(Child);

impl Source {
    fn start(url: &str) -> Self {
        let process = ffmpeg()
            .args(["-re", "-stream_loop", "-1", "-i"])
            .arg(fixture())
            .args([
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-bsf:v",
                "h264_mp4toannexb",
                "-muxdelay",
                "0",
                "-flush_packets",
                "1",
                "-f",
                "mpegts",
            ])
            .arg(format!("{url}?listen=1"))
            .spawn()
            .expect("FFmpeg CLI");
        Self(process)
    }

    fn kill(&mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "muxer exited before forced kill"
        );
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn active(receiver: &InputReceiver, source: &mut Source, start: Instant) -> (Duration, Duration) {
    let mut detected = None;
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no recovery: {:?}",
            receiver.status()
        );
        assert!(source.0.try_wait().unwrap().is_none(), "local muxer exited");
        if matches!(receiver.status(), InputStatus::Active { .. }) {
            let status = *detected.get_or_insert_with(|| start.elapsed());
            if let Some(frame) = receiver.video.take() {
                let first_frame = start.elapsed();
                verify_video(&frame, 1920, 1080);
                return (status, first_frame);
            }
        }
        thread::sleep(POLL);
    }
}

fn observe_outage(rx: &InputReceiver, start: Instant, log: &mut impl Write) -> Duration {
    let mut lost = None;
    let mut retry = None;
    let mut previous = InputStatus::Idle;
    while start.elapsed() < Duration::from_secs(3) {
        let state = rx.status();
        if state != previous {
            let elapsed = start.elapsed();
            writeln!(log, "  kill+{}us {state:?}", elapsed.as_micros()).unwrap();
            match state {
                InputStatus::SignalLost => {
                    lost.get_or_insert(elapsed);
                }
                InputStatus::Reconnecting { attempt } => {
                    assert!(attempt > 0);
                    retry.get_or_insert(elapsed);
                }
                _ => {}
            }
            previous = state;
        }
        drop(rx.video.take());
        thread::sleep(POLL);
    }
    let lost = lost.expect("missing SignalLost");
    let retry = retry.expect("missing Reconnecting");
    assert!(lost <= retry, "wrong status order");
    lost
}

pub fn measure() {
    let mut log = File::create(artifacts().join("h264_reconnect_log.txt")).unwrap();
    writeln!(
        log,
        "{} test_pid={} monitor=process handles or /proc/self/fd",
        std::env::consts::OS,
        std::process::id()
    )
    .unwrap();
    check_stop(&mut log);
    let mut monitor = Monitor::new();
    let pools = pools();
    let (url, port) = endpoint();
    drop(port);
    let mut input = H264StreamInput::new(ID, pools.clone(), url.clone(), 1500, false);
    let baseline = monitor.sample().handles;
    let mut source = Source::start(&url);
    thread::sleep(Duration::from_millis(150));
    let rx = begin(&mut input);
    let initial = rx.status();
    let (_, ready) = active(&rx, &mut source, Instant::now());
    thread::sleep(Duration::from_millis(200));
    let initial_handles = monitor.sample().handles;
    writeln!(log, "{url} MPEG-TS 1080p60 pid={} initial={initial:?} first_frame_us={} idle_handles={baseline} active_handles={initial_handles}", source.0.id(), ready.as_micros()).unwrap();
    let mut worst_loss = Duration::ZERO;
    let mut worst_recovery = Duration::ZERO;
    let mut worst_frame = Duration::ZERO;
    let mut final_handles = 0;
    for cycle in 1..=5 {
        assert!(matches!(rx.status(), InputStatus::Active { .. }));
        writeln!(log, "cycle={cycle} kill_pid={}", source.0.id()).unwrap();
        let killed = Instant::now();
        source.kill();
        let loss = observe_outage(&rx, killed, &mut log);
        let restart = Instant::now();
        source = Source::start(&url);
        let (recovery, frame) = active(&rx, &mut source, restart);
        thread::sleep(Duration::from_millis(200));
        final_handles = monitor.sample().handles;
        let pause = restart.duration_since(killed);
        let row = format!(
            "cycle={cycle} restart_pid={} pause_us={} signal_lost_us={} active_us={} fresh_video_us={} active_handles={final_handles}",
            source.0.id(), pause.as_micros(), loss.as_micros(), recovery.as_micros(), frame.as_micros()
        );
        println!("{row}");
        writeln!(log, "{row}").unwrap();
        assert!((Duration::from_secs(3)..=Duration::from_secs(5)).contains(&pause));
        worst_loss = worst_loss.max(loss);
        worst_recovery = worst_recovery.max(recovery);
        worst_frame = worst_frame.max(frame);
    }
    let stopped = stop(&mut input, rx, &pools);
    drop(source);
    let end = monitor.sample().handles;
    let summary = format!(
        "5 restarts: max_loss={worst_loss:?} max_recovery={worst_recovery:?} max_fresh_video={worst_frame:?} \
         stop_active={stopped:?} idle_handles={baseline}->{end} active_handles={initial_handles}->{final_handles} in_use=0/0"
    );
    writeln!(log, "{summary}").unwrap();
    println!("{summary}");
    assert!(worst_loss <= LOSS_LIMIT);
    assert!(worst_recovery <= RECOVERY_LIMIT);
    assert!(worst_frame <= RECOVERY_LIMIT);
    assert!(stopped <= STOP_LIMIT);
    assert!(end <= baseline, "post-stop handle growth");
    assert!(final_handles <= initial_handles, "active handle growth");
}
