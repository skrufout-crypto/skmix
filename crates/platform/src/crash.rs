//! Single-use process crash channel. Panic values may contain credentials, so
//! the report records source locations and stack symbols, never the payload.
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    backtrace::Backtrace,
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Incident {
    trace: Option<Backtrace>,
    location: Option<String>,
}
struct Reporter {
    quit: Arc<AtomicBool>,
    failed: AtomicBool,
    send: Sender<Incident>,
    completion: Receiver<()>,
}
static REPORTER: OnceLock<Reporter> = OnceLock::new();

pub(crate) fn report(trace: Option<Backtrace>, location: Option<String>) {
    let Some(r) = REPORTER.get() else { return };
    r.quit.store(true, Ordering::Release);
    if !r.failed.swap(true, Ordering::AcqRel)
        && r.send.try_send(Incident { trace, location }).is_ok()
    {
        let _ = r.completion.recv_timeout(Duration::from_secs(3));
    }
}

/// Install once, in the executable only. Existing log directories are private
/// to the operator. Crash files must never be attached to a field report.
/// # Errors
/// Returns an error when the worker cannot start or if called twice.
pub fn install_crash_handler(dir: &Path, quit: Arc<AtomicBool>) -> io::Result<()> {
    let (send, events) = bounded::<Incident>(1);
    let (ack, completion) = bounded(1);
    let (arm, watch) = bounded(1);
    let log_dir = dir.to_owned();
    thread::Builder::new()
        .name("skmix-dump".into())
        .spawn(move || {
            let Ok(event) = events.recv() else { return };
            let _ = arm.try_send(());
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let id = format!("crash-{}-{stamp}", std::process::id());
            let path = log_dir.join(&id);
            let mut output = File::create_new(path.with_extension("txt")).ok();
            if let Some(file) = &mut output {
                let _ = writeln!(
                    file,
                    "SKMIX {} at {}",
                    if event.trace.is_some() {
                        "panic"
                    } else {
                        "native fault"
                    },
                    event.location.as_deref().unwrap_or("unhandled exception")
                );
            }
            if cfg!(windows) {
                if let Ok(file) = File::create_new(path.with_extension("dmp")) {
                    let saved = crate::os::dump(&file);
                    if let Some(log) = &mut output {
                        let _ = writeln!(log, "minidump={saved}");
                    }
                }
            }
            if let (Some(mut file), Some(trace)) = (output, event.trace) {
                let _ = writeln!(file, "{trace}");
            }
            let _ = ack.try_send(());
        })?;
    thread::Builder::new()
        .name("skmix-crash-limit".into())
        .spawn(move || {
            if watch.recv().is_ok() {
                thread::sleep(Duration::from_secs(12));
                // Last resort if a driver or a poisoned media worker blocks unwinding.
                std::process::exit(101);
            }
        })?;
    REPORTER
        .set(Reporter {
            quit,
            failed: AtomicBool::new(false),
            send,
            completion,
        })
        .map_err(|_| io::Error::other("crash handler already installed"))?;
    std::panic::set_hook(Box::new(|info| {
        report(
            Some(Backtrace::force_capture()),
            info.location().map(ToString::to_string),
        );
    }));
    crate::os::install_filter();
    Ok(())
}

#[must_use]
pub fn failed() -> bool {
    REPORTER
        .get()
        .is_some_and(|r| r.failed.load(Ordering::Acquire))
}
