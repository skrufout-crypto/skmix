//! Validate decoded time bases separately from transport and controller counters.
//! ffprobe output is consumed one packet at a time even for the eight-hour MKV.
use crate::AppResult;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

#[derive(Default)]
struct Stream {
    start: f64,
    last: f64,
    end: f64,
    count: u64,
}
impl Stream {
    fn push(&mut self, pts: f64, duration: f64) {
        if self.count == 0 {
            self.start = pts;
            self.last = pts;
            self.end = pts;
        }
        self.start = self.start.min(pts);
        self.last = self.last.max(pts);
        self.end = self.end.max(pts + duration);
        self.count += 1;
    }
    fn span(&self, unit: f64) -> f64 {
        // MKV rounds durations down to ms. Use the exact nominal tail when absent.
        if self.end <= self.last {
            self.last + unit - self.start
        } else {
            self.end - self.start
        }
    }
}
fn packets(reader: impl BufRead) -> AppResult<[Stream; 2]> {
    let mut tracks = [Stream::default(), Stream::default()];
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split(',');
        let t = cols.next().ok_or("no track")?.parse::<usize>()?;
        let pts = cols.next().ok_or("no timestamp")?.parse::<f64>()?;
        let dur = cols
            .next()
            .filter(|s| *s != "N/A")
            .map(str::parse::<f64>)
            .transpose()?
            .unwrap_or_default();
        if !pts.is_finite() || !dur.is_finite() || dur < 0. {
            return Err("invalid packet time".into());
        }
        tracks.get_mut(t).ok_or("unexpected track")?.push(pts, dur);
    }
    if tracks.iter().any(|t| t.count == 0) {
        return Err("empty video or audio track".into());
    }
    Ok(tracks)
}
#[allow(clippy::cast_precision_loss)]
fn probe(dir: &Path, seconds: u64, fps: u32) -> AppResult<bool> {
    let mut files = fs::read_dir(dir.join("recordings"))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|s| s == "mkv"));
    let file = files.next().ok_or("no MKV recording")?;
    if files.next().is_some() {
        return Err("expected one MKV".into());
    }
    let program = std::env::current_dir()?.join(if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    });
    let mut child = Command::new(program)
        .args([
            "-v",
            "error",
            "-show_entries",
            "packet=stream_index,pts_time,duration_time",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = packets(BufReader::new(child.stdout.take().ok_or("probe pipe")?));
    if result.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait()?.success();
    let [video, audio] = result?;
    let v = video.span(1. / f64::from(fps));
    let a = audio.span(1024. / 48000.);
    let skew = (audio.start - video.start) * 1000.;
    let drift = (a - v) * 1000.;
    let limit = if seconds >= 28800 { 10. } else { 22. };
    let pass = ok
        && video.count == seconds * u64::from(fps)
        && (v - seconds as f64).abs() < 0.002
        && drift.abs() <= limit;
    fs::write(dir.join("probe.txt"),format!("ffprobe_ok={ok} video_frames={} audio_packets={} video_s={v:.6} audio_s={a:.6} start_av_ms={skew:.4} drift_ms={drift:.4} limit_ms={limit} pass={pass}\n",video.count,audio.count))?;
    Ok(pass)
}

#[derive(Clone, Copy)]
struct Point {
    second: f64,
    rss: f64,
    handles: f64,
    drops: f64,
}
#[allow(clippy::cast_precision_loss)]
fn slope(points: &[Point]) -> Option<f64> {
    let n = points.len() as f64;
    let x = points.iter().map(|p| p.second).sum::<f64>() / n;
    let y = points.iter().map(|p| p.rss).sum::<f64>() / n;
    let xy = points
        .iter()
        .map(|p| (p.second - x) * (p.rss - y))
        .sum::<f64>();
    let xx = points.iter().map(|p| (p.second - x).powi(2)).sum::<f64>();
    (xx > 0.).then_some(xy * 3600. / xx)
}
type Metric = fn(&Point) -> f64;
fn limits(points: &[Point], get: fn(&Point) -> f64) -> (f64, f64) {
    points
        .iter()
        .map(get)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        })
}
#[allow(clippy::cast_precision_loss)]
fn chart(dir: &Path, points: &[Point], rate: &str) -> AppResult<()> {
    let mut file = std::io::BufWriter::new(fs::File::create(dir.join("memory.svg"))?);
    let secs = points.last().ok_or("no chart data")?.second;
    writeln!(
        file,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="540" font-family="sans-serif"><rect width="100%" height="100%" fill="white"/><text x="32" y="30" font-size="18">SKMIX   1–{secs} s   /   RSS after 300 s    {rate} MiB/h</text>"#
    )?;
    let series: [(_, Metric); 3] = [
        ("RSS MiB", |p| p.rss),
        ("Handles", |p| p.handles),
        ("Drops", |p| p.drops),
    ];
    for (i, (label, get)) in series.into_iter().enumerate() {
        let y = 78. + i as f64 * 160.;
        let (lo, hi) = limits(points, get);
        writeln!(
            file,
            r#"<text x="32" y="{}">{label}   {lo:.3} … {hi:.3}</text><rect x="32" y="{y}" width="936" height="116" fill="aliceblue"/><polyline fill="none" stroke="teal" points=""#,
            y - 10.
        )?;
        for p in points {
            write!(
                file,
                "{:.2},{:.2} ",
                32. + 936. * p.second / secs,
                y + 116. - 116. * (get(p) - lo) / (hi - lo).max(0.001)
            )?;
        }
        writeln!(file, "\"/>")?;
    }
    writeln!(file, "</svg>")?;
    file.flush()?;
    Ok(())
}
const ISSUES: [&str; 8] = [
    "program_drops",
    "rec_drops",
    "all_output_drops",
    "missed",
    "audio_drops",
    "video_drops",
    "aac_drops",
    "pool_failures",
];
#[derive(Default)]
struct Telemetry {
    points: Vec<Point>,
    worst: [u64; 8],
    lufs: [String; 3],
    seen: u64,
    noisy: u64,
    writer: f64,
    costs: u32,
    ticks: u64,
    drain: bool,
    stop: Option<u64>,
    lost: u64,
    clipped: u64,
}
#[allow(clippy::cast_precision_loss)]
fn parse(reader: impl BufRead) -> AppResult<Telemetry> {
    let mut lines = reader.lines();
    let header = lines.next().ok_or("missing header")??;
    let names = header.split(',').collect::<Vec<_>>();
    let mut t = Telemetry::default();
    for row in lines {
        let row = row?;
        let values = row.split(',').collect::<Vec<_>>();
        let col = |key: &str| {
            names
                .iter()
                .position(|&n| n == key)
                .and_then(|i| values.get(i).copied())
                .ok_or("missing CSV column")
        };
        let num = |key: &str| -> AppResult<u64> { Ok(col(key)?.parse()?) };
        t.ticks = num("ticks")?;
        t.lost = t.lost.max(num("writer_dropped")?);
        if col("kind")? == "stop" {
            t.stop = Some(num("in_use")?);
            t.worst[7] = t.worst[7].max(num("pool_failures")?);
            continue;
        }
        for (i, key) in ISSUES.iter().enumerate() {
            t.worst[i] = t.worst[i].max(num(key)?);
        }
        if col("kind")? == "drain" {
            t.drain = true;
            continue;
        }
        if col("kind")? != "tick" {
            return Err("invalid CSV row".into());
        }
        let second = num("second")?;
        if second != t.points.len() as u64 + 1 && t.lost == 0 {
            return Err("non-contiguous samples".into());
        }
        t.points.push(Point {
            second: second as f64,
            rss: num("rss_bytes")? as f64 / 1_048_576.,
            handles: num("handles")? as f64,
            drops: (num("program_drops")? + num("all_output_drops")?) as f64,
        });
        if let Ok(value) = col("writer_pct")?.parse::<f64>() {
            t.writer += value;
            t.costs += 1;
        }
        t.noisy += u64::from(col("noisy")? == "1");
        t.seen |= num("active_mask")?;
        t.clipped = t.clipped.max(num("clip_total")?);
        for (i, key) in ["lufs_m", "lufs_a", "lufs_b"].iter().enumerate() {
            let v = col(key)?;
            if v.parse::<f64>().is_ok_and(f64::is_finite) {
                t.lufs[i] = v.to_string();
            }
        }
    }
    Ok(t)
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn report(dir: &Path, seconds: u64, fps: u32, hardware: bool) -> AppResult<bool> {
    let path = dir.join("metrics.csv");
    let t = parse(BufReader::new(fs::File::open(&path)?))?;
    let rows = &t.points;
    let first = rows.first().ok_or("empty samples")?;
    let delta = rows.last().ok_or("empty samples")?.rss - first.rss;
    let plateau = &rows[rows.partition_point(|p| p.second <= 300.)..];
    let slope = slope(plateau);
    let rate = slope.map_or_else(|| "N/A".into(), |x| format!("{x:.4}"));
    let window = if plateau.is_empty() { rows } else { plateau };
    let (lo, hi) = limits(window, |p| p.handles);
    let stable = lo > 0. && (hi - window[0].handles).max(window[0].handles - lo) <= 20.;
    let avg = (t.costs > 0).then(|| t.writer / f64::from(t.costs));
    let mut bytes = path.metadata()?.len();
    for item in fs::read_dir(dir.join("logs"))? {
        let file = item?.path();
        if file.extension().is_some_and(|e| e == "log") {
            bytes += file.metadata()?.len();
        }
    }
    let disk = bytes as f64 * 60. / rows.len() as f64;
    let live = if hardware {
        t.seen & 1 == 1
    } else {
        t.seen == 15 && t.lufs.iter().all(|l| !l.is_empty())
    };
    let pass = t.ticks == seconds * u64::from(fps)
        && rows.len() as u64 == seconds
        && t.lost == 0
        && t.stop == Some(0)
        && t.drain
        && live
        && t.worst == [0; 8]
        && first.rss > 0.
        && disk <= 1e6
        && avg.is_some_and(|v| v <= 1.)
        && u64::from(t.costs) == seconds
        && (seconds < 1800
            || (slope.is_some_and(|s| s <= 1.) && stable && (seconds != 1800 || delta <= 10.)));
    chart(dir, rows, &rate)?;
    let mut file = fs::File::create(dir.join("summary.txt"))?;
    writeln!(file,"ticks={} samples={} missed_rows={} noisy_samples={} active_mask={} lufs={:?} clipped={} in_use={:?}",t.ticks,rows.len(),t.lost,t.noisy,t.seen,t.lufs,t.clipped,t.stop)?;
    writeln!(file,"rss_delta_mib={delta:.4} rss_ols_after_300_mib_h={rate} handles_min={lo} handles_max={hi} stable={stable}")?;
    writeln!(
        file,
        "writer_cpu_pct={} log_bytes_min={disk:.1}",
        avg.map_or_else(|| "N/A".into(), |x| format!("{x:.5}"))
    )?;
    for (key, n) in ISSUES.iter().zip(t.worst) {
        writeln!(file, "{key}={n}")?;
    }
    writeln!(file, "telemetry_pass={pass}")?;
    let media = probe(dir, seconds, fps)?;
    writeln!(file, "media_pass={media}")?;
    Ok(pass && media)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn telemetry_checks_live_rows_before_drain_and_release() {
        let header="kind,second,ticks,writer_dropped,in_use,program_drops,rec_drops,all_output_drops,missed,audio_drops,video_drops,aac_drops,pool_failures,rss_bytes,handles,writer_pct,noisy,active_mask,clip_total,lufs_m,lufs_a,lufs_b";
        let csv=format!("{header}\ntick,1,60,0,9,0,0,0,0,0,0,0,0,1048576,300,0.12,1,15,0,-12,-12,-12\ndrain,1,60,0,0,0,1,1,0,0,0,0,0\nstop,,60,0,0,,,,,,,,0\n");
        let data = parse(csv.as_bytes()).unwrap();
        assert_eq!(data.points.len(), 1);
        assert!(data.drain);
        assert_eq!(data.worst[1], 1);
        assert_eq!(data.stop, Some(0));
        assert_eq!(data.noisy, 1);
        assert_eq!(data.seen, 15);
        assert!(parse(csv.replace("tick,1", "tick,2").as_bytes()).is_err());
    }
    #[test]
    fn exact_slope_with_irregular_spacing() {
        let data = [301, 302, 650, 2100, 3901].map(|s| Point {
            second: f64::from(s),
            rss: 800. + f64::from(s) / 3600.,
            handles: 7.,
            drops: 0.,
        });
        assert!((slope(&data).unwrap() - 1.).abs() < 1e-10);
        assert!(slope(&data[..1]).is_none());
    }
    #[test]
    fn reads_reordered_pts_and_missing_tail() {
        let [v, a] =
            packets(&b"0,0.0,0.016\n1,0.021,0.021\n0,0.033,N/A\n0,0.017,0.016\n"[..]).unwrap();
        assert_eq!(v.count, 3);
        assert!((v.span(1. / 60.) - 0.049_666_667).abs() < 1e-6);
        assert!((a.start - 0.021).abs() < 1e-8);
        assert!(packets(&b"0,N/A,1\n"[..]).is_err());
    }
}
