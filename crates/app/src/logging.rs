//! A bounded queue keeps daily UTC file rotation and console I/O off media threads.
use crossbeam_channel::{bounded, Sender};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(all(windows, feature = "mem-diag"))]
pub(crate) static RETAINED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Line(Vec<u8>);
#[cfg(all(windows, feature = "mem-diag"))]
impl Drop for Line {
    fn drop(&mut self) {
        RETAINED.fetch_sub(self.0.capacity(), std::sync::atomic::Ordering::Relaxed);
    }
}
enum Item {
    Line(Line),
    Finish,
}
#[derive(Clone)]
pub struct Writer(Sender<Item>);
impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let line = Line(bytes.to_vec());
        #[cfg(all(windows, feature = "mem-diag"))]
        RETAINED.fetch_add(line.0.capacity(), std::sync::atomic::Ordering::Relaxed);
        let _ = self.0.try_send(Item::Line(line));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct WorkerGuard(Sender<Item>, Option<JoinHandle<()>>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let _ = self.0.send(Item::Finish);
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}

fn utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86400
}
fn date(mut days: u64) -> String {
    let mut year = 1970;
    let leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    loop {
        let count = 365 + u64::from(leap(year));
        if days < count {
            break;
        }
        days -= count;
        year += 1;
    }
    for (m, n) in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
    .into_iter()
    .enumerate()
    {
        if days < n {
            return format!("{year:04}-{:02}-{:02}", m + 1, days + 1);
        }
        days -= n;
    }
    unreachable!()
}
fn open(dir: &Path, day: u64) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join(format!("stream-app.{}.log", date(day))))
}
/// Start an asynchronous journal in the local log directory.
/// # Errors
/// Returns an error when the directory, initial log or worker cannot be created.
pub fn daily(path: &Path) -> io::Result<(Writer, WorkerGuard)> {
    fs::create_dir_all(path)?;
    let dir = path.to_owned();
    let mut day = utc_day();
    let mut log = open(&dir, day)?;
    let (tx, rx) = bounded(512);
    let worker = thread::Builder::new()
        .name("skmix-journal".into())
        .spawn(move || {
            while let Ok(Item::Line(bytes)) = rx.recv() {
                let now = utc_day();
                if now != day {
                    if let Ok(next) = open(&dir, now) {
                        log = next;
                        day = now;
                    }
                }
                let _ = log.write_all(&bytes.0);
                let _ = io::stdout().write_all(&bytes.0);
                crate::resources::journal_sample();
            }
        })?;
    Ok((Writer(tx.clone()), WorkerGuard(tx, Some(worker))))
}

#[cfg(test)]
mod tests {
    #[test]
    fn daily_rotation_uses_utc_leap_rules() {
        assert_eq!(super::date(0), "1970-01-01");
        assert_eq!(super::date(11016), "2000-02-29");
        assert_eq!(super::date(11017), "2000-03-01");
        assert_eq!(super::date(47541), "2100-03-01");
    }
}
