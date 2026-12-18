//! Opt-in local qualification only. All expensive operations run on the
//! telemetry thread. The only history retained here is the last event state.
use crate::resources::Csv;
use serde_json::Value;
use skmix_platform::memory::{Census, Totals};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "gui")]
pub(crate) type DeviceSlot =
    std::sync::Arc<std::sync::OnceLock<Box<dyn Fn() -> Option<[u64; 4]> + Send + Sync>>>;

pub(crate) fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
}
pub(crate) struct Files {
    memory: File,
    heaps: File,
    events: File,
    duration: u64,
    #[cfg(feature = "gui")]
    views: DeviceSlot,
}
impl Files {
    pub fn open(
        path: &Path,
        duration: u64,
        #[cfg(feature = "gui")] views: DeviceSlot,
    ) -> io::Result<Self> {
        let open = |name: &str, header: &str| {
            let mut file = File::create_new(path.with_file_name(name))?;
            writeln!(file, "{header}")?;
            Ok::<_, io::Error>(file)
        };
        Ok(Self {
            memory:open("memory.csv","phase,second,unix_us,private_bytes,working_set,handles,threads,rust_live,live_blocks,journal_bytes,csv_capacity,queued,heap_count,enum_status,private_commit,heap_private,nonheap,large,exact32,other,dxgi_local,dxgi_nonlocal,wgpu_alloc,wgpu_reserved,wgpu_allocs,wgpu_blocks,query_us,heaps_us,snapshot_us")?,
            heaps:open("heaps.csv","phase,second,unix_us,index,role,busy,committed,reserved,error,walk_error,elapsed_us,largest_free,compact_error")?,
            events:open("events.csv","second,ticks,wall_ms,unix_us,event,value")?,
            duration,
            #[cfg(feature="gui")]
            views,
        })
    }

    fn gpu(&self) -> Option<[u64; 4]> {
        #[cfg(feature = "gui")]
        {
            self.views.get()?()
        }
        #[cfg(not(feature = "gui"))]
        None
    }
}
pub(crate) struct Recorder {
    files: Files,
    census: Census,
    second: u64,
    last: [Option<u64>; 3],
    pending: usize,
    before: bool,
    period: u64,
}

impl Recorder {
    pub fn new(files: Files) -> Self {
        let period = if files.duration <= 300 {
            60
        } else if std::env::var_os("SKMIX_HEAP_PERIOD_S").as_deref()
            == Some(std::ffi::OsStr::new("900"))
        {
            900
        } else {
            600
        };
        Self {
            files,
            census: Census::default(),
            second: 0,
            last: [None; 3],
            pending: 0,
            before: false,
            period,
        }
    }

    pub fn observe(
        &mut self,
        csv: &Csv,
        row: &Value,
        stamp: u128,
        pending: usize,
    ) -> io::Result<()> {
        self.pending = pending;
        match row["kind"].as_str() {
            Some("command") => writeln!(
                self.files.events,
                "{},{},{},{},{},{}",
                self.second,
                row["ticks"],
                row["at_ms"],
                row["unix_us"],
                row["event"].as_str().unwrap_or_default(),
                row["value"]
            )?,
            Some("tick") => {
                let sec = row["second"].as_u64().unwrap_or_default();
                self.second = sec;
                let values = [
                    row["program"].as_u64(),
                    row["rates"]["target"][0].as_u64(),
                    row["running"][4].as_bool().map(u64::from),
                ];
                for (i, key) in ["program", "target", "ndi_running"].iter().enumerate() {
                    if self.last[i] != values[i] || (i == 2 && sec % 10 == 0) {
                        writeln!(
                            self.files.events,
                            "{sec},{},{},{stamp},{key},{}",
                            row["ticks"],
                            row["wall_ms"],
                            values[i].unwrap_or_default()
                        )?;
                    }
                }
                self.last = values;
                if sec < self.files.duration && (sec == 1 || sec % self.period == 0) {
                    self.snapshot(csv, "live")?;
                }
            }
            Some("stop") if self.before => {
                self.snapshot(csv, "post_stop")?;
                let when = timestamp();
                let compact = self.census.compact_after_stop();
                self.heaps("compact", when, &compact)?;
                self.snapshot(csv, "post_compact")?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn before_stop(&mut self, csv: &Csv) -> io::Result<()> {
        self.before = true;
        // Allow the external sampler to observe the last live CSV row before
        // the program releases its device. This is outside the stop timer.
        let start = Instant::now();
        self.snapshot(csv, "pre_stop")?;
        std::thread::sleep(Duration::from_millis(55).saturating_sub(start.elapsed()));
        Ok(())
    }

    fn heaps(&mut self, phase: &str, stamp: u128, t: &Totals) -> io::Result<()> {
        if t.status != 0 || self.census.heaps.is_empty() {
            return Err(io::Error::other("heap enumeration failed"));
        }
        for h in &self.census.heaps {
            let result = h
                .compact
                .map_or_else(|| ",".to_owned(), |(n, e)| format!("{n},{e}"));
            writeln!(
                self.files.heaps,
                "{phase},{},{stamp},{},{},{},{},{},{},{},{},{result}",
                self.second,
                h.index,
                h.role,
                h.busy,
                h.committed,
                h.reserved,
                h.error,
                h.walk_error,
                h.elapsed_us
            )?;
        }
        Ok(())
    }

    fn snapshot(&mut self, csv: &Csv, phase: &str) -> io::Result<()> {
        let start = Instant::now();
        let stamp = timestamp();
        let s = csv.process_sample();
        let stats = stats_alloc::INSTRUMENTED_SYSTEM.stats();
        let journal = crate::logging::RETAINED.load(std::sync::atomic::Ordering::Relaxed);
        let t = self.census.sample();
        let dx = self.census.dxgi();
        let gpu = self.files.gpu();
        let elapsed = start.elapsed().as_micros();
        self.heaps(phase, stamp, &t)?;
        let gpu = gpu.map_or_else(
            || ",,,".to_owned(),
            |[a, b, c, d]| format!("{a},{b},{c},{d}"),
        );
        let dx = dx.map_or_else(|| ",".to_owned(), |(a, b)| format!("{a},{b}"));
        writeln!(self.files.memory,
            "{phase},{},{stamp},{},{},{},{},{},{},{journal},{},{},{},{},{},{},{},{},{},{},{dx},{gpu},{},{},{elapsed}",
            self.second,s.private_bytes,s.rss,s.handles,s.threads,
            stats.bytes_allocated.saturating_sub(stats.bytes_deallocated),
            stats.allocations.saturating_sub(stats.deallocations),
            csv.retained_bytes(),self.pending,t.count,t.status,t.heap+t.large+t.other,t.heap,t.large+t.other,t.large,t.exact32,t.other,t.query_us,t.heap_us)
    }
}
