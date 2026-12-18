//! Sample on the telemetry writer. A missing driver or performance counter is
//! represented by a blank field, never by an invented zero.
use serde_json::Value;
use skmix_platform::{writer_cycles, writer_us, Resources, Sample};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    io::{self, Write},
    time::Instant,
};

// All values in this sum have the same unit: Windows thread cycles or
// Linux CPU microseconds. The journal has one writer per application.
static JOURNAL: AtomicU64 = AtomicU64::new(0);
static SNAPSHOTS: AtomicU64 = AtomicU64::new(0);
fn units() -> Option<u64> {
    writer_cycles().or_else(writer_us)
}
pub(crate) fn journal_sample() {
    if let Some(reading) = units() {
        JOURNAL.store(reading, Ordering::Relaxed);
    }
}
pub(crate) struct SnapshotCost(Option<u64>);
impl SnapshotCost {
    pub(crate) fn start() -> Self {
        Self(units())
    }
}
impl Drop for SnapshotCost {
    fn drop(&mut self) {
        if let Some(d) = delta(units(), self.0) {
            SNAPSHOTS.fetch_add(d, Ordering::Relaxed);
        }
    }
}
fn writers() -> Option<u64> {
    Some(units()? + JOURNAL.load(Ordering::Relaxed) + SNAPSHOTS.load(Ordering::Relaxed))
}

pub const COLUMNS:&str="kind,second,wall_ms,ticks,rss_bytes,private_bytes,handles,threads,logical,reference_mhz,cycles,cycles_per_frame,cycle_cpu_pct,time_cpu_pct,cpu_us_per_frame,gpu_3d_pct,gpu_encode_pct,gpu_decode_pct,other_gpu_pct,noisy,writer_cycles,writer_pct,in_use,pool_failures,program_drops,rec_drops,all_output_drops,missed,audio_drops,video_drops,aac_drops,fps,gui_fps,record_bytes,encoder_count,aac_count,lufs_m,lufs_a,lufs_b,writer_dropped,stop_us,active_mask,clip_total,gui_max_gap_us,gui_resize_max_us,gui_resize_intervals,gui_resize_over_25ms,target_stream_bitrate_kbps,actual_stream_bitrate_kbps,effective_stream_backend,bitrate_reconfig_mode,bitrate_changes_count,bitrate_reconfig_failures,rtmp1_reconnects,rtmp2_reconnects,srt_reconnects,rtmp1_packets,rtmp2_packets,srt_packets,running_mask,target_record_bitrate_kbps,actual_record_bitrate_kbps,effective_record_backend,record_bitrate_reconfig_mode,record_bitrate_changes_count,record_bitrate_reconfig_failures,stream_preset,stream_downgraded,record_preset,record_downgraded,stream_options,record_options";

#[derive(Default)]
pub struct Csv {
    os: Resources,
    last: Option<(Instant, u64, Sample)>,
    last_cost: Option<u64>,
    lost: u64,
    line: String,
}

fn opt(value: Option<f64>) -> String {
    value
        .filter(|row| row.is_finite())
        .map(|row| format!("{row:.6}"))
        .unwrap_or_default()
}
fn num(row: &Value) -> u64 {
    row.as_u64().unwrap_or_default()
}
fn total(row: &Value) -> u64 {
    row.as_array().map_or(0, |vals| vals.iter().map(num).sum())
}
fn delta(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    Some(a?.saturating_sub(b?))
}

impl Csv {
    #[cfg(all(feature = "mem-diag", windows))]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.line.capacity()
    }

    #[cfg(all(feature = "mem-diag", windows))]
    pub(crate) fn process_sample(&self) -> Sample {
        self.os.process_sample()
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn write(&mut self, out: &mut impl Write, row: &Value) -> io::Result<()> {
        let kind = row["kind"].as_str().unwrap_or_default();
        if kind == "stop" {
            let mut fields = vec![String::new(); COLUMNS.split(',').count()];
            for (i, key) in COLUMNS.split(',').enumerate() {
                if let Some(n) = row[key].as_u64() {
                    fields[i] = n.to_string();
                }
            }
            fields[0] = "stop".into();
            return writeln!(out, "{}", fields.join(","));
        }
        if !matches!(kind, "init" | "tick" | "drain") {
            return Ok(());
        }
        let now = Instant::now();
        let ticks = num(&row["ticks"]);
        let sample = self.os.sample();
        if kind == "init" {
            tracing::info!(
                private_bytes = sample.private_bytes,
                rss_bytes = sample.rss,
                handles = sample.handles,
                "Initial process memory"
            );
            writeln!(out, "{COLUMNS}")?;
            self.last_cost = writers();
            self.last = Some((now, ticks, sample));
            return Ok(());
        }
        let (at, prev, p) = self
            .last
            .replace((now, ticks, sample))
            .unwrap_or((now, 0, sample));
        let dt = now.duration_since(at).as_secs_f64();
        let n = ticks.saturating_sub(prev) as f64;
        let c = delta(sample.cycles, p.cycles);
        let pct = |cycles: u64| {
            Some(
                100. * cycles as f64
                    / (dt * f64::from(sample.logical) * f64::from(sample.reference_mhz?) * 1e6),
            )
        };
        let us = sample.cpu_us.saturating_sub(p.cpu_us) as f64;
        let first = [
            kind.into(),
            row["second"].to_string(),
            row["wall_ms"].to_string(),
            ticks.to_string(),
            sample.rss.to_string(),
            sample.private_bytes.to_string(),
            sample.handles.to_string(),
            sample.threads.to_string(),
            sample.logical.to_string(),
            sample
                .reference_mhz
                .map(|row| row.to_string())
                .unwrap_or_default(),
            sample.cycles.map(|row| row.to_string()).unwrap_or_default(),
            opt(c.map(|row| row as f64 / n)),
            opt(c.and_then(pct)),
            opt(Some(us / (dt * 1e4 * f64::from(sample.logical)))),
            opt(Some(us / n)),
            opt(sample.gpu[0]),
            opt(sample.gpu[1]),
            opt(sample.gpu[2]),
            opt(sample.other_gpu),
            sample
                .other_gpu
                .map(|x| u8::from(x >= 5.).to_string())
                .unwrap_or_default(),
        ];
        let mut tail = self.media_columns(row);
        append_rates(&mut tail, row);
        self.line.clear();
        self.line.push_str(&first.join(","));
        self.line.push(',');
        // Delta on the writer thread includes PDH, formatting, wakeups and
        // the previous write. Linux exposes CPU time, never label it as cycles.
        let current = writers();
        let change = delta(current, self.last_cost);
        self.last_cost = current;
        #[cfg(windows)]
        let (cost, thread_pct) = (change, change.and_then(pct));
        #[cfg(not(windows))]
        let (cost, thread_pct) = (
            None::<u64>,
            change.map(|microseconds| microseconds as f64 / (dt * 1e4 * f64::from(sample.logical))),
        );
        self.line
            .push_str(&cost.map(|row| row.to_string()).unwrap_or_default());
        self.line.push(',');
        self.line.push_str(&opt(thread_pct));
        self.line.push(',');
        self.line.push_str(&tail.join(","));
        debug_assert_eq!(self.line.split(',').count(), COLUMNS.split(',').count());
        writeln!(out, "{}", self.line)?;
        Ok(())
    }

    fn media_columns(&mut self, row: &Value) -> Vec<String> {
        let audio = |i: usize| opt(row["audio"][i]["i"].as_f64());
        let lost = num(&row["writer_dropped"]);
        self.lost = self.lost.max(lost);
        vec![
            num(&row["in_use"]).to_string(),
            num(&row["pool_failures"]).to_string(),
            row["program_drops"].to_string(),
            num(&row["drops"][2]).to_string(),
            total(&row["drops"]).to_string(),
            row["missed"].to_string(),
            row["audio_drops"].to_string(),
            total(&row["encode_video_drops"]).to_string(),
            total(&row["encode_audio_drops"]).to_string(),
            opt(row["fps"].as_f64()),
            opt(row["gui_fps"].as_f64()),
            row["recorded"].to_string(),
            row["video_encoders"].to_string(),
            row["aac_encoders"].to_string(),
            audio(0),
            audio(1),
            audio(2),
            self.lost.to_string(),
            String::new(),
            (0..4)
                .fold(0u8, |mask, i: usize| {
                    mask | (u8::from(row["active"][i].as_bool().unwrap_or_default()) << i)
                })
                .to_string(),
            (0..3)
                .map(|i: usize| num(&row["audio"][i]["clipped"]))
                .sum::<u64>()
                .to_string(),
            num(&row["gui_max_gap_us"]).to_string(),
            num(&row["gui_resize_max_us"]).to_string(),
            num(&row["gui_resize_intervals"]).to_string(),
            num(&row["gui_resize_over_25ms"]).to_string(),
        ]
    }
}

fn append_rates(tail: &mut Vec<String>, row: &Value) {
    // Strings are encoder identifiers and option names only. Do not copy
    // arbitrary driver messages, addresses or configuration into CSV.
    let label = |v: &Value| {
        v.as_str()
            .filter(|s| {
                s.len() <= 256
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b" _-.|".contains(&c))
                    && !s.starts_with('-')
            })
            .unwrap_or_default()
            .to_owned()
    };
    let r = &row["rates"];
    for (i, key) in ["stream", "record"].into_iter().enumerate() {
        tail.extend([
            num(&r["target"][i]).to_string(),
            num(&r["actual"][i]).to_string(),
            label(&r[key]["backend"]),
            label(&r["mode"][i]),
            num(&r["changes"][i]).to_string(),
            num(&r["failures"][i]).to_string(),
        ]);
        if i == 0 {
            for field in ["reconnects", "sent"] {
                tail.extend([0, 1, 3].map(|idx: usize| num(&row[field][idx]).to_string()));
            }
            let mask = (0..7).fold(0u8, |bits, i: usize| {
                bits | (u8::from(row["running"][i].as_bool().unwrap_or_default()) << i)
            });
            tail.push(mask.to_string());
        }
    }
    for key in ["stream", "record"] {
        tail.push(label(&r[key]["preset"]));
        tail.push(label(&r[key]["downgraded"]));
    }
    for key in ["stream", "record"] {
        let options = r[key]["options"].as_str().filter(|s| {
            s.len() <= 1024
                && s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b" _-.|:=".contains(&c))
        });
        tail.push(options.unwrap_or_default().into());
    }
}
