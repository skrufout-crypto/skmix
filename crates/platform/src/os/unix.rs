use crate::Sample;

pub struct ProAudio;
impl ProAudio {
    #[must_use]
    pub const fn enter() -> Self {
        Self
    }
    /// Keep the caller's policy unchanged, including on unprivileged Linux hosts.
    #[must_use]
    pub const fn master_clock() -> Self {
        Self
    }
    #[must_use]
    pub const fn active(&self) -> bool {
        false
    }
}
#[test]
fn master_clock_does_not_require_scheduler_privileges() {
    let guard = ProAudio::master_clock();
    assert!(!guard.active());
}

#[derive(Default)]
pub struct Execution {
    live: bool,
}
impl Execution {
    pub fn set_live(&mut self, active: bool) {
        self.live = active;
    }
    #[must_use]
    pub const fn active(&self) -> bool {
        self.live
    }
}

#[must_use]
pub const fn writer_cycles() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn usage_us(who: libc::c_int) -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: usage points to writable, aligned storage for one rusage.
    if unsafe { libc::getrusage(who, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: getrusage succeeded and initialized the user and system times.
    let record = unsafe { usage.assume_init() };
    [record.ru_utime, record.ru_stime]
        .into_iter()
        .try_fold(0_u64, |sum, t| {
            sum.checked_add(u64::try_from(t.tv_sec).ok()?.checked_mul(1_000_000)?)?
                .checked_add(u64::try_from(t.tv_usec).ok()?)
        })
}

#[must_use]
pub fn writer_us() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        usage_us(libc::RUSAGE_THREAD)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[derive(Default)]
pub struct Resources {
    #[cfg(target_os = "linux")]
    gpu: drm::Monitor,
    #[cfg(not(target_os = "linux"))]
    _private: (),
}

impl Resources {
    #[must_use]
    pub fn sample(&mut self) -> Sample {
        #[cfg(target_os = "linux")]
        {
            linux(&mut self.gpu)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Sample {
                logical: crate::logical_cpus(),
                ..Sample::default()
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn linux(gpu: &mut drm::Monitor) -> Sample {
    let mut result = Sample {
        logical: crate::logical_cpus(),
        cpu_us: usage_us(libc::RUSAGE_SELF).unwrap_or_default(),
        ..Sample::default()
    };
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        let mut fields = line.split_whitespace();
        let name = fields.next();
        let n = fields
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or_default();
        match name {
            Some("VmRSS:") => result.rss = n * 1024,
            Some("RssAnon:") => result.private_bytes = n * 1024,
            Some("Threads:") => result.threads = u32::try_from(n).unwrap_or_default(),
            _ => {}
        }
    }
    (result.handles, result.gpu) = gpu.sample();
    result
}
pub(crate) fn dump(_file: &std::fs::File) -> bool {
    false
}
pub(crate) fn install_filter() {}

// Linux DRM fdinfo ABI: https://docs.kernel.org/gpu/drm-usage-stats.html
// A shared "video" engine cannot separate encode and decode. Leave such
// columns absent rather than attributing one counter to both engines.
#[cfg(target_os = "linux")]
mod drm {
    use std::{
        collections::BTreeMap,
        fs,
        path::Path,
        time::{Duration, Instant},
    };

    #[derive(Ord, PartialOrd, Eq, PartialEq)]
    struct Engine {
        driver: String,
        device: String,
        name: String,
        client: u64,
    }
    #[derive(Default)]
    struct Counters(BTreeMap<Engine, (u64, u32)>);

    fn lane(name: &str) -> Option<usize> {
        let base = name
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .trim_end_matches(['-', '_']);
        match base {
            "gfx" | "render" | "3d" | "rcs" => Some(0),
            "enc" | "encode" | "video-encode" | "video_encode" | "nvenc" => Some(1),
            "dec" | "decode" | "video-decode" | "video_decode" | "nvdec" => Some(2),
            _ => None,
        }
    }

    impl Counters {
        fn add(&mut self, text: &str) {
            let entries: BTreeMap<_, _> = text
                .lines()
                .filter_map(|s| {
                    let (key, value) = s.split_once(':')?;
                    Some((key.strip_prefix("drm-")?, value.trim()))
                })
                .collect();
            let Some(driver) = entries.get("driver").filter(|s| !s.is_empty()) else {
                return;
            };
            let Some(client) = entries.get("client-id").and_then(|n| n.parse().ok()) else {
                return;
            };
            // Without a PCI identifier the ABI requires globally unique client IDs.
            let device = entries.get("pdev").copied().unwrap_or_default();
            for (key, value) in &entries {
                let Some(name) = key.strip_prefix("engine-") else {
                    continue;
                };
                if lane(name).is_none() {
                    continue;
                }
                let Some(ns) = value
                    .strip_suffix("ns")
                    .and_then(|n| n.trim_end().parse::<u64>().ok())
                else {
                    continue;
                };
                let capacity_key = format!("engine-capacity-{name}");
                let capacity = entries
                    .get(capacity_key.as_str())
                    .map_or(Some(1), |n| n.parse().ok());
                let Some(capacity) = capacity.filter(|n| *n > 0) else {
                    continue;
                };
                let id = Engine {
                    driver: (*driver).to_owned(),
                    device: device.to_owned(),
                    name: name.to_owned(),
                    client,
                };
                // dup() exposes the same lifetime counters under multiple fds.
                let current = self.0.entry(id).or_insert((ns, capacity));
                current.0 = current.0.max(ns);
            }
        }

        fn delta(&mut self, old: &Self, elapsed: Duration) -> [Option<f64>; 3] {
            let mut lanes = [None; 3];
            if elapsed.is_zero() {
                return lanes;
            }
            let mut totals = BTreeMap::new();
            for (engine, (now, cap)) in &mut self.0 {
                let Some(&(before, prev_cap)) = old.0.get(engine) else {
                    continue;
                };
                if *cap != prev_cap {
                    continue;
                }
                // The ABI allows temporary backward steps. Keep the high-water mark.
                *now = (*now).max(before);
                let busy = Duration::from_nanos(*now - before).as_secs_f64();
                let key = (&engine.driver, &engine.device, &engine.name);
                *totals.entry(key).or_insert(0.0) += busy / f64::from(*cap);
            }
            // Sum distinct clients on the same engine, then take the busiest
            // engine per class across adapters (as in the PDH backend).
            for ((_, _, name), busy) in totals {
                if let Some(i) = lane(name) {
                    let pct = (100.0 * busy / elapsed.as_secs_f64()).min(100.0);
                    lanes[i] = Some(pct.max(lanes[i].unwrap_or_default()));
                }
            }
            lanes
        }
    }

    #[derive(Default)]
    pub(super) struct Monitor {
        last: Option<Instant>,
        previous: Counters,
    }

    impl Monitor {
        pub(super) fn sample(&mut self) -> (u32, [Option<f64>; 3]) {
            let mut handles = 0_u32;
            let mut current = Counters::default();
            if let Ok(files) = fs::read_dir("/proc/self/fd") {
                for file in files.flatten() {
                    handles = handles.saturating_add(1);
                    if !fs::read_link(file.path()).is_ok_and(|p| p.starts_with("/dev/dri")) {
                        continue;
                    }
                    let path = Path::new("/proc/self/fdinfo").join(file.file_name());
                    if let Ok(text) = fs::read_to_string(path) {
                        current.add(&text);
                    }
                }
            }
            let now = Instant::now();
            let elapsed = self
                .last
                .replace(now)
                .map_or(Duration::ZERO, |start| now.duration_since(start));
            let lanes = current.delta(&self.previous, elapsed);
            self.previous = current;
            // Do not count the directory descriptor opened by read_dir.
            (handles.saturating_sub(1), lanes)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{Counters, Duration};
        const SECOND: Duration = Duration::from_secs(1);

        fn client(id: u32, card: u32, ns: u64) -> String {
            format!("drm-driver:\tfoo\ndrm-pdev: 0000:0{card}:00.0\ndrm-client-id: {id}\ndrm-engine-render: {ns} ns\ndrm-engine-capacity-render: 2\n")
        }

        #[test]
        fn counts_duplicate_fds_once_and_distinguishes_clients_and_devices() {
            let (mut old, mut now) = (Counters::default(), Counters::default());
            for (id, card, ns) in [
                (7, 1, 200_000_000),
                (7, 1, 200_000_000),
                (8, 1, 300_000_000),
                (7, 2, 100_000_000),
            ] {
                old.add(&client(id, card, 0));
                now.add(&client(id, card, ns));
            }
            assert_eq!(now.delta(&old, SECOND), [Some(25.0), None, None]);
        }

        #[test]
        fn ignores_missing_ambiguous_and_invalid_counters() {
            let mut now = Counters::default();
            now.add("drm-driver: fake\ndrm-engine-render: 5 ns");
            now.add("drm-driver: fake\ndrm-client-id: 5\ndrm-engine-video: 4 ns\ndrm-engine-enc: 50 us\ndrm-engine-dec: 6 ns\ndrm-engine-capacity-dec: 0");
            assert!(now.0.is_empty());
            now.add(&client(2, 1, 9));
            assert_eq!(now.delta(&Counters::default(), SECOND), [None; 3]);
        }

        #[test]
        fn holds_regressed_counters_and_separates_codec_engines() {
            let sample = |ns: u64| {
                let mut c = Counters::default();
                c.add(&format!("drm-driver: fake\ndrm-client-id: 1\ndrm-engine-enc_1: {ns} ns\ndrm-engine-dec: 0 ns"));
                c
            };
            let mut lower = sample(100_000_000);
            assert_eq!(
                lower.delta(&sample(200_000_000), SECOND),
                [None, Some(0.0), Some(0.0)]
            );
            assert_eq!(
                sample(700_000_000).delta(&lower, SECOND),
                [None, Some(50.0), Some(0.0)]
            );
        }
    }
}
