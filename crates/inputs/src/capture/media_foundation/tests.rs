//! Real, registration-free MF source reader. The test owns a local synthetic
//! AVI and never enumerates or activates a capture device.

use std::{
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use skmix_config::CapturePixelPref;
use skmix_core::{ChannelId, InputSender, PixelFormat};
use windows::{core::PCWSTR, Win32::Media::MediaFoundation::MFCreateSourceReaderFromURL};

use super::*;
use crate::{worker::Worker, InputPools};

#[path = "../../../tests/common/ffmpeg_monitor.rs"]
mod monitor;

fn command(program: &str) -> Command {
    let mut child = Command::new(program);
    child.creation_flags(0x0800_0000);
    child
}

#[test]
fn terminal_reader_error_disables_flush_and_is_recoverable() {
    use windows::Win32::Media::MediaFoundation::MF_E_SHUTDOWN;
    assert!(unsupported_mode(MF_E_INVALIDMEDIATYPE));
    assert!(!unsupported_mode(MF_E_SHUTDOWN));
    let (tx, _rx) = mpsc::sync_channel(1);
    let callback = Callback {
        tx,
        mode: Arc::default(),
        pool: FramePool::new("unused", 1, 8),
        failed: Arc::default(),
    };
    assert!(matches!(callback.message(HRESULT(0), 0, None), Ok(None)));
    assert!(!callback.failed.load(Ordering::Acquire));
    let flags = MF_SOURCE_READERF_ERROR.0.unsigned_abs();
    assert!(matches!(
        callback.message(MF_E_SHUTDOWN, flags, None),
        Err(MediaError::DeviceUnavailable)
    ));
    assert!(callback.failed.load(Ordering::Acquire));
}

fn fixture(path: &Path) {
    let status = command("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=60",
            "-frames:v",
            "24",
            "-threads",
            "1",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "yuyv422",
            "-vtag",
            "YUY2",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn source(path: &Path, pool: &FramePool) -> Result<Connection, MediaError> {
    let cfg = CaptureConfig {
        device_name_or_id: String::new(),
        audio_device_name: None,
        preferred_format: CapturePixelPref::AutoUncompressedFirst,
        width: 320,
        height: 180,
        fps: 60,
        audio_channel_pair: 0,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    connect(
        &cfg,
        pool,
        Runtime::new()?,
        None,
        |attrs, _| {
            // SAFETY: Runtime initialized COM and MF on this thread. The local
            // NUL-terminated AVI path and async attributes live through creation.
            unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), attrs) }
                .map_err(unavailable)
        },
        || Ok(None),
    )
}

#[test]
fn asynchronous_avi_reader_five_restarts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.avi");
    fixture(&path);
    let pool = FramePool::new("avi", 3, 768 * 180);
    let _foundation = Foundation::new().unwrap();
    let mut worker = Worker::new(ChannelId::ALL[0]);
    let mut resources = monitor::Monitor::new();
    println!("native_avi before={:?}", resources.sample());
    for cycle in 1..=5 {
        let path = path.clone();
        let lease = pool.clone();
        let (ready, wait) = mpsc::sync_channel(1);
        let (tx, rx) = InputSender::new(1);
        worker
            .start(tx, move |tx, stop| {
                let mut reader = source(&path, &lease)?;
                assert_eq!(reader.mode.transport, CaptureFormat::Yuy2);
                let mut output = Output::new(
                    tx,
                    InputPools {
                        video: lease,
                        audio: FramePool::new("unused", 1, 8),
                    },
                    0,
                );
                let mut seen = 0;
                while seen < 5 && !stop.is_stopped() {
                    if let Some(Sample::Raw(video)) = reader.read(&mut output)? {
                        assert_eq!(video.format.pixel_format, PixelFormat::Yuyv422);
                        assert_eq!(video.strides[0], 768);
                        assert!(video.buffer.as_slice()[..640].iter().any(|&v| v != 0));
                        seen += 1;
                    }
                }
                ready.send(seen).unwrap();
                // The sixth asynchronous read may be pending during stop.
                stop.wait_until(Instant::now() + Duration::from_secs(3));
                Ok(())
            })
            .unwrap();
        let seen = wait.recv_timeout(Duration::from_secs(5));
        assert_eq!(seen, Ok(5), "reader status {:?}", rx.status());
        let start = Instant::now();
        worker.stop().unwrap();
        let elapsed = start.elapsed();
        assert_eq!(pool.stats().in_use, 0);
        let current = resources.sample();
        println!(
            "native_avi cycle={cycle} negotiated=YUY2 frames=5 stop_us={} in_use=0 handles={} rss={}",
            elapsed.as_micros(), current.handles, current.rss_bytes
        );
        assert!(elapsed <= Duration::from_millis(200));
    }
}
