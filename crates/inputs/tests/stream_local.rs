//! Loopback demux tests with a generated MPEG-TS burst. No external servers.
#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use inputs::{H264StreamInput, InputPools};
use skmix_core::{ChannelId, FramePool, InputSender, InputStatus, PixelFormat, VideoInput};

const TIMEOUT: Duration = Duration::from_secs(5);

fn transport_stream() -> Vec<u8> {
    let mut ffmpeg = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        ffmpeg.creation_flags(0x0800_0000);
    }
    let output = ffmpeg
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "10",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len() % 188, 0);
    output.stdout
}

fn receive(url: &str, send: impl FnOnce() + Send) {
    let pools = InputPools {
        video: FramePool::new("native", 10, 512 * 180 * 3 / 2),
        audio: FramePool::new("stereo", 8, 64 * 1024),
    };
    let mut input = H264StreamInput::new(
        ChannelId::ALL[0],
        pools.clone(),
        url.to_owned(),
        2500,
        false,
    );
    let (tx, rx) = InputSender::new(8);
    input.start(tx).unwrap();
    thread::scope(|scope| {
        scope.spawn(send);
        let started = Instant::now();
        let mut last = None;
        loop {
            assert!(started.elapsed() < TIMEOUT, "{url} {:?}", rx.status());
            if let Some(frame) = rx.video.take() {
                assert_eq!(frame.format.pixel_format, PixelFormat::Nv12);
                assert_eq!((frame.format.width, frame.format.height), (320, 180));
                assert!(matches!(rx.status(), InputStatus::Active { .. }));
                if let Some(pts) = last {
                    assert!(frame.pts > pts);
                    println!(
                        "{url} active 320x180 NV12, first frames in {:?}",
                        started.elapsed()
                    );
                    break;
                }
                last = Some(frame.pts);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let start = Instant::now();
        input.stop().unwrap();
        assert!(start.elapsed() <= Duration::from_millis(200));
    });
    drop(rx);
    assert_eq!(pools.video.stats().in_use, 0);
    assert_eq!(pools.audio.stats().in_use, 0);
}

fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        if let Ok((socket, _)) = listener.accept() {
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TIMEOUT)).unwrap();
            return socket;
        }
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(2));
    }
}

fn headers(reader: &mut BufReader<TcpStream>) -> Vec<String> {
    reader
        .lines()
        .map(Result::unwrap)
        .take_while(|line| !line.is_empty())
        .collect()
}

#[test]
fn http_mpeg_ts() {
    let payload = transport_stream();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/camera.ts", listener.local_addr().unwrap());
    receive(&url, move || {
        let mut reader = BufReader::new(accept(&listener));
        assert!(headers(&mut reader)[0].starts_with("GET /camera.ts "));
        let peer = reader.get_mut();
        write!(peer, "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).unwrap();
        peer.write_all(&payload).unwrap();
    });
}

#[test]
#[ignore = "UDP needs a loopback port that stays free between reservation and FFmpeg bind"]
fn udp_mpeg_ts() {
    let payload = transport_stream();
    let sender = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let address = UdpSocket::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap();
    receive(&format!("udp://{address}"), move || {
        thread::sleep(Duration::from_millis(100));
        for packet in payload.chunks(7 * 188) {
            sender.send_to(packet, address).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
    });
}

#[test]
#[ignore = "local RTSP server using MPEG-TS over interleaved RTP/TCP"]
fn rtsp_interleaved_mpeg_ts() {
    let payload = transport_stream();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("rtsp://{}/camera", listener.local_addr().unwrap());
    receive(&url, move || {
        let mut reader = BufReader::new(accept(&listener));
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=SKMIX\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=rtpmap:33 MP2T/90000\r\na=control:trackID=0\r\n";
        for expected in ["OPTIONS", "DESCRIBE", "SETUP", "PLAY"] {
            let request = headers(&mut reader);
            assert!(request[0].starts_with(expected), "{request:?}");
            let seq = request
                .iter()
                .find(|line| line.starts_with("CSeq:"))
                .unwrap();
            let socket = reader.get_mut();
            write!(socket, "RTSP/1.0 200 OK\r\n{seq}\r\n").unwrap();
            let response = match expected {
                "OPTIONS" => "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n".into(),
                "DESCRIBE" => format!(
                    "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    sdp.len()
                ),
                "SETUP" => {
                    "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: SKMIX\r\n\r\n"
                        .into()
                }
                _ => "Session: SKMIX\r\n\r\n".into(),
            };
            socket.write_all(response.as_bytes()).unwrap();
        }
        let socket = reader.get_mut();
        for (index, chunk) in payload.chunks(7 * 188).enumerate() {
            // RTSP interleaved framing, RTP v2, static payload type 33, one SSRC.
            let length = u16::try_from(12 + chunk.len()).unwrap().to_be_bytes();
            let sequence = u16::try_from(index).unwrap().to_be_bytes();
            let clock = (u32::try_from(index).unwrap() * 900).to_be_bytes();
            let mut packet = vec![b'$', 0, length[0], length[1], 0x80, 33];
            packet.extend_from_slice(&sequence);
            packet.extend_from_slice(&clock);
            packet.extend_from_slice(&1_u32.to_be_bytes());
            packet.extend_from_slice(chunk);
            if socket.write_all(&packet).is_err() {
                break;
            }
        }
    });
}
