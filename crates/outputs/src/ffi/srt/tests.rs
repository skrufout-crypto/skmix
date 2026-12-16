use std::net::UdpSocket;

use super::*;
use skmix_config::SecretString;

fn local(mode: SrtMode) -> SrtOutputConfig {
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
fn cancel_pending_handshakes() {
    let runtime = SrtRuntime::acquire().unwrap();
    for mode in [SrtMode::Caller, SrtMode::Listener] {
        let config = local(mode);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            matches!(
                SrtSocket::connect(&config, &stop),
                Err(MediaError::Disconnected)
            )
        });
        thread::sleep(Duration::from_millis(50));
        let now = Instant::now();
        cancel.store(true, Ordering::Release);
        assert!(worker.join().unwrap());
        println!("SRT {mode:?} handshake_cancel={:?}", now.elapsed());
        assert!(now.elapsed() <= Duration::from_millis(500));
    }
    let now = Instant::now();
    drop(runtime);
    println!("SRT session final runtime release={:?}", now.elapsed());
}

const COUNT: usize = 16;

fn payload(i: usize) -> Vec<u8> {
    let mut bytes = vec![u8::try_from(i).unwrap(); if i + 1 == COUNT { 188 } else { 1316 }];
    for packet in bytes.chunks_exact_mut(188) {
        packet[0] = 0x47;
    }
    bytes
}

fn read_messages(socket: &SrtSocket) -> usize {
    socket.boolean(raw::SRTO_RCVSYN, false).unwrap();
    let mut count = 0;
    let mut buf = [0u8; 1316];
    let start = Instant::now();
    while count < COUNT && start.elapsed() < Duration::from_secs(3) {
        // SAFETY: socket is the live, exclusively used receiving peer. The
        // destination has exactly 1316 writable bytes and is never retained.
        let n = unsafe { raw::srt_recvmsg(socket.id, buf.as_mut_ptr().cast(), 1316) };
        if let Ok(n) = usize::try_from(n) {
            assert_eq!(buf[..n], payload(count));
            count += 1;
        } else if retryable() {
            thread::sleep(Duration::from_millis(1));
        } else {
            break;
        }
    }
    count
}

#[test]
#[ignore = "Uses an ephemeral loopback socket with the system SRT runtime."]
fn close_delivers_last_message() {
    let runtime = SrtRuntime::acquire().unwrap();
    let caller = local(SrtMode::Caller);
    let listener = SrtOutputConfig {
        mode: SrtMode::Listener,
        ..caller.clone()
    };
    let cancel = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let stop = Arc::clone(&cancel);
        let tx = scope.spawn(move || {
            thread::sleep(Duration::from_millis(100));
            let mut socket = SrtSocket::connect(&caller, &stop).unwrap();
            assert!(socket.aes128_active());
            for i in 0..COUNT {
                socket.send(&payload(i)).unwrap();
            }
            let now = Instant::now();
            drop(socket);
            now.elapsed()
        });
        let rx = scope.spawn(|| {
            let socket = SrtSocket::new(&listener, &cancel).unwrap();
            socket.boolean(raw::SRTO_SENDER, false).unwrap();
            let peer = socket
                .accept(
                    &address(&listener, None).unwrap(),
                    listener.stream_id.as_deref(),
                )
                .unwrap();
            read_messages(&peer)
        });
        let now = Instant::now();
        while !rx.is_finished() && now.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        cancel.store(true, Ordering::Release);
        let close = tx.join().unwrap();
        let count = rx.join().unwrap();
        println!("SRT tail messages={count}/{COUNT} final_payload=188 close={close:?}");
        assert_eq!(count, COUNT);
        assert!(close <= Duration::from_millis(500));
    });
    let now = Instant::now();
    drop(runtime);
    println!(
        "SRT connected session final runtime release={:?}",
        now.elapsed()
    );
}
