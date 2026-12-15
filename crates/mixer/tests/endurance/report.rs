use super::{monitor::Resources, FPS};
use audio::AudioStats;
use mixer::{GpuViews, MixerSink, ProgramFrame, RenderJob};
use skmix_core::{AudioFrame, ChannelId, ClockTick, MixerMetrics, TelemetrySnapshot};
use std::{
    env,
    fs::File,
    io::{BufWriter, Write},
    time::Instant,
};

#[derive(Default, Debug, Clone, Copy)]
struct Counts {
    program: u64,
    audio: u64,
    cuts: u64,
    cut_us: u128,
    view_us: u128,
    cut_frames: u64,
    lost: u64,
    restored: u64,
    slate_us: u128,
    restore_us: u128,
    bad_slate: u64,
    silent_blocks: u64,
    bad_audio: u64,
    missed: u64,
    program_gaps: u64,
    gpu_samples: u64,
    max_readback_ticks: u64,
    upload_restore_lag: u64,
    unexpected_slates: u64,
    alias_us: u128,
    alias_events: u64,
}

pub struct Probe {
    base: Option<TelemetrySnapshot>,
    start_seq: u64,
    last_video: Option<u64>,
    latest_seq: u64,
    index: u64,
    cut: Option<(Instant, ChannelId, u64)>,
    outage: Option<Instant>,
    restored: Option<Instant>,
    last_uploads: u64,
    intervals: [(u64, u64); 3],
    count: Counts,
    cpu: Vec<u64>,
    gpu: Vec<u64>,
    adapter_printed: bool,
    view: Option<GpuViews>,
    previous_deadline: Instant,
}

impl Probe {
    pub fn new(seconds: u64) -> Self {
        let size = usize::try_from(seconds * FPS).unwrap();
        Self {
            base: None,
            start_seq: 0,
            last_video: None,
            latest_seq: 0,
            index: 0,
            cut: None,
            outage: None,
            restored: None,
            last_uploads: 0,
            intervals: [(u64::MAX, u64::MAX); 3],
            count: Counts::default(),
            cpu: Vec::with_capacity(size),
            gpu: Vec::with_capacity(size),
            adapter_printed: false,
            view: None,
            previous_deadline: Instant::now(),
        }
    }

    pub fn begin(&mut self, snapshot: &TelemetrySnapshot) {
        assert_eq!(snapshot.mixer.slates, [false; 4]);
        self.start_seq = self.latest_seq + 1;
        self.base = Some(snapshot.clone());
        println!(
            "warmup_seq={} elapsed_ticks={} warmup_drops={} warmup_slot={:?}",
            self.latest_seq,
            snapshot.clock.ticks,
            snapshot.mixer.program_drops,
            snapshot
                .inputs
                .each_ref()
                .map(|x| x.1.video.overwritten_drops)
        );
    }

    pub fn issue_cut(&mut self, id: ChannelId) {
        // Use the same inter-frame stimulus phase on every trial. Measure
        // both the time to the next tick and the time to the published view.
        use skmix_core::{HighPrecisionSleep, SleepStrategy};
        HighPrecisionSleep::default()
            .sleep_until(self.previous_deadline + std::time::Duration::from_nanos(8_333_333));
        self.cut = Some((Instant::now(), id, self.latest_seq));
    }
    pub fn release_views(&mut self) {
        self.view = None;
    }
    pub fn disconnect(&mut self) {
        self.outage = Some(Instant::now());
    }
    pub fn reconnect(&mut self) {
        self.restored = Some(Instant::now());
    }

    fn interruption(&mut self, tick: ClockTick, s: &TelemetrySnapshot) {
        if let Some(start) = self.outage {
            if s.mixer.slates[0] {
                self.intervals[usize::try_from(self.count.lost).unwrap()].0 = tick.frame_index;
                self.count.lost += 1;
                self.count.slate_us = self.count.slate_us.max(start.elapsed().as_micros());
                self.outage = None;
            }
        }
        if let Some(start) = self.restored {
            if !s.mixer.slates[0] {
                self.intervals[usize::try_from(self.count.restored).unwrap()].1 = tick.frame_index;
                self.count.restored += 1;
                self.count.restore_us = self.count.restore_us.max(start.elapsed().as_micros());
                self.restored = None;
            } else if s.mixer.uploads[0] > self.last_uploads {
                self.count.upload_restore_lag += 1;
            }
        }
        self.last_uploads = s.mixer.uploads[0];
    }

    pub fn verify(&self, s: &TelemetrySnapshot) {
        let base = self.base.as_ref().unwrap();
        let c = self.count;
        assert_eq!((c.program, c.audio), (self.index, self.index));
        assert_eq!(c.program_gaps + c.missed + c.upload_restore_lag, 0);
        assert_eq!(s.mixer.program_drops, base.mixer.program_drops);
        assert_eq!(
            s.inputs[1].1.video.overwritten_drops,
            base.inputs[1].1.video.overwritten_drops
        );
        assert_eq!(s.mixer.input_gaps[1], base.mixer.input_gaps[1]);
        assert!(s.mixer.uploads[1] - base.mixer.uploads[1] + 1 >= self.index);
        assert_eq!(c.unexpected_slates, 0);
        assert_eq!((c.lost, c.restored), (3, 3));
        assert_eq!(c.bad_slate + c.bad_audio, 0);
        assert!(c.silent_blocks >= 60 && c.slate_us <= 550_000);
        assert_eq!(c.cuts, c.alias_events);
        assert!(c.cut_us <= 16_667 && c.alias_us <= 16_667 && c.cut_frames <= 1);
        assert!(quantiles(&self.cpu)[2] <= 8_000_000);
    }
}

impl MixerSink for Probe {
    fn routed(&mut self, id: ChannelId, views: GpuViews) {
        if let Some((sent, expected, _)) = self.cut {
            assert_eq!(expected, id);
            assert!(std::sync::Arc::ptr_eq(
                &views.program,
                &views.inputs[id.index()]
            ));
            self.count.alias_events += 1;
            self.count.alias_us = self.count.alias_us.max(sent.elapsed().as_micros());
        }
    }
    fn video(&mut self, f: ProgramFrame) {
        assert!(f.uyvy.is_some());
        if self.base.is_none() || f.job.sequence < self.start_seq {
            return;
        }
        self.count.program += 1;
        self.count.max_readback_ticks = self
            .count
            .max_readback_ticks
            .max((self.latest_seq + 1).saturating_sub(f.job.sequence));
        if let Some(prev) = self.last_video {
            self.count.program_gaps += f.job.sequence.saturating_sub(prev + 1);
        }
        self.last_video = Some(f.job.sequence);
        if f.job.slates[f.job.program.index()] {
            let y = f.nv12.buffer.as_slice()[540 * f.nv12.strides[0] + 960];
            self.count.bad_slate += u64::from(y.abs_diff(173) > 1);
        }
        if let Some(ns) = f.gpu_ns {
            self.count.gpu_samples += 1;
            self.gpu.push(ns);
        }
    }

    fn audio(&mut self, f: AudioFrame) {
        if self.base.is_none() || f.sequence < self.start_seq {
            return;
        }
        self.count.audio += 1;
        assert_eq!(f.num_samples_per_channel, 800);
        assert_eq!(f.pts.0, i64::try_from(f.sequence * 1500).unwrap());
        for &(from, to) in &self.intervals {
            if (from..to).contains(&f.sequence) {
                self.count.silent_blocks += 1;
                let start = if f.sequence == from {
                    audio::RAMP_SAMPLES * 8
                } else {
                    0
                };
                if f.buffer.as_slice()[start..800 * 8]
                    .chunks_exact(4)
                    .any(|p| f32::from_le_bytes(p.try_into().unwrap()) != 0.0)
                {
                    self.count.bad_audio += 1;
                }
            }
        }
    }

    fn views(&mut self, v: GpuViews) {
        if !self.adapter_printed {
            println!("adapter={:?}", v.adapter.get_info());
            self.adapter_printed = true;
        }
        self.view = Some(v);
    }

    fn tick(&mut self, tick: ClockTick, job: Option<RenderJob>, s: &TelemetrySnapshot) {
        self.latest_seq = tick.frame_index;
        self.previous_deadline = tick.target_instant;
        if self.base.is_none() {
            return;
        }
        self.count.unexpected_slates += u64::from(s.mixer.slates[1..].contains(&true));
        self.cpu.push(s.mixer.cpu_ns);
        self.index += 1;
        self.count.missed += tick.missed_ticks;
        if let Some((sent, id, prev)) = self.cut.take() {
            assert_eq!(s.program, id);
            let views = self.view.as_ref().unwrap();
            assert!(std::sync::Arc::ptr_eq(
                &views.program,
                &views.inputs[id.index()]
            ));
            assert_eq!(job.map(|j| j.program), Some(id));
            self.count.cuts += 1;
            self.count.cut_frames = self.count.cut_frames.max(tick.frame_index - prev);
            self.count.cut_us = self.count.cut_us.max(
                tick.actual_instant
                    .saturating_duration_since(sent)
                    .as_micros(),
            );
            self.count.view_us = self.count.view_us.max(sent.elapsed().as_micros());
        }
        self.interruption(tick, s);
    }
}

fn quantiles(ns: &[u64]) -> [u64; 4] {
    if ns.is_empty() {
        return [0; 4];
    }
    let mut sorted = ns.to_owned();
    sorted.sort_unstable();
    [50, 95, 99, 100].map(|p| sorted[(p * sorted.len()).div_ceil(100) - 1])
}

struct Row {
    sec: u64,
    cpu: usize,
    gpu: usize,
    count: Counts,
    metrics: MixerMetrics,
    system: Resources,
    used: usize,
    failures: u64,
    slots: [u64; 4],
    source_drops: [u64; 4],
    audio_drops: u64,
    frames: [u64; 4],
    peak: [usize; 2],
    underruns: [u64; 4],
    overruns: [u64; 4],
}

pub struct Report {
    rows: Vec<Row>,
}
impl Report {
    pub fn new(seconds: u64) -> Self {
        Self {
            rows: Vec::with_capacity(usize::try_from(seconds).unwrap()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn second(
        &mut self,
        sec: u64,
        p: &Probe,
        s: &TelemetrySnapshot,
        system: Resources,
        used: usize,
        failures: u64,
        audio: &AudioStats,
    ) {
        let base = p.base.as_ref().unwrap();
        let row = Row {
            sec,
            cpu: p.cpu.len(),
            gpu: p.gpu.len(),
            count: p.count,
            metrics: s.mixer,
            system,
            used,
            failures,
            slots: std::array::from_fn(|i| {
                s.inputs[i].1.video.overwritten_drops - base.inputs[i].1.video.overwritten_drops
            }),
            source_drops: std::array::from_fn(|i| {
                s.inputs[i].1.audio_drops - base.inputs[i].1.audio_drops
            }),
            frames: std::array::from_fn(|i| s.mixer.uploads[i] - base.mixer.uploads[i]),
            audio_drops: audio.output_drops,
            peak: [
                s.pools.program_nv12.peak_in_use,
                s.pools.program_uyvy.peak_in_use,
            ],
            underruns: std::array::from_fn(|i| audio.inputs[i].underruns),
            overruns: std::array::from_fn(|i| audio.inputs[i].overruns),
        };
        if sec % 60 == 0 || sec == 1 || sec == 10 {
            println!("second={sec} {system:?} slots={:?} uploads={:?} cpu_p99_ns={} gpu_p99_ns={:?} drops={} missed={} cut_us={} view_us={} slate_us={} bad_audio={} audio_drops={} under={:?} over={:?}",row.slots,row.frames,s.mixer.cpu_p99_ns,s.mixer.gpu_p99_ns,s.mixer.program_drops,p.count.missed,p.count.cut_us,p.count.view_us,p.count.slate_us,p.count.bad_audio,row.audio_drops,row.underruns,row.overruns);
        }
        self.rows.push(row);
    }

    fn summary(&self, p: &Probe, start: Resources, after: Resources, s: &TelemetrySnapshot) {
        let base = p.base.as_ref().unwrap();
        let last = self.rows.last().unwrap();
        let first = self.rows.get(119).map_or(start, |r| r.system);
        println!(
            "CPU_ns={:?} GPU_compute_ns={:?} counts={:?}",
            quantiles(&p.cpu),
            quantiles(&p.gpu),
            p.count
        );
        println!("program_drops={} mp4_slot={} mp4_gaps={} slots={:?} contention={:?} rss_delta={} handles={}->{} after={} silence={:?}",
            s.mixer.program_drops-base.mixer.program_drops,last.slots[1], s.mixer.input_gaps[1]-base.mixer.input_gaps[1],last.slots,s.mixer.slot_contention,
            last.system.rss_bytes-first.rss_bytes,first.handles,last.system.handles,after.handles,p.intervals);
    }

    pub fn complete(
        mut self,
        p: &Probe,
        start: Resources,
        after: Resources,
        in_use: usize,
        failures: u64,
        s: &TelemetrySnapshot,
    ) {
        self.summary(p, start, after, s);
        let last = self.rows.last_mut().unwrap();
        last.gpu = p.gpu.len();
        last.count = p.count;
        last.metrics = s.mixer;
        let base = p.base.as_ref().unwrap().mixer;
        let mut out = BufWriter::new(File::create(env::var_os("SKMIX_MIX_CSV").unwrap()).unwrap());
        writeln!(out,"second,cpu_p50_ns,cpu_p95_ns,cpu_p99_ns,cpu_max_ns,gpu_p50_ns,gpu_p95_ns,gpu_p99_ns,gpu_max_ns,program_frames,program_drops,program_gaps,mp4_slot_drops,mp4_sequence_gaps,missed_ticks,cuts,cut_max_ticks,cut_tick_max_us,cut_view_max_us,slates,slate_max_us,restores,restore_max_us,restored_late_frames,bad_slate,silent_blocks,bad_silence,rss_bytes,handles,pools_in_use,pool_failures,nv12_peak,uyvy_peak,slot_contention,uploads,overwrites,input_audio_drops,pcm_frames,pcm_drops,audio_under,audio_over,readback_max_ticks,cut_alias_max_us,cut_alias_events,unexpected_slates,after_stop_in_use,after_stop_failures,after_stop_handles").unwrap();
        let (mut cpu_start, mut gpu_start) = (0, 0);
        for r in &self.rows {
            let c = r.count;
            let m = r.metrics;
            write!(out, "{}", r.sec).unwrap();
            for v in quantiles(&p.cpu[cpu_start..r.cpu])
                .into_iter()
                .chain(quantiles(&p.gpu[gpu_start..r.gpu]))
            {
                write!(out, ",{v}").unwrap();
            }
            (cpu_start, gpu_start) = (r.cpu, r.gpu);
            write!(
                out,
                ",{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                c.program,
                m.program_drops - base.program_drops,
                c.program_gaps,
                r.slots[1],
                m.input_gaps[1] - base.input_gaps[1],
                c.missed,
                c.cuts,
                c.cut_frames,
                c.cut_us,
                c.view_us,
                c.lost,
                c.slate_us,
                c.restored,
                c.restore_us,
                c.upload_restore_lag,
                c.bad_slate,
                c.silent_blocks,
                c.bad_audio,
                r.system.rss_bytes,
                r.system.handles,
                r.used,
                r.failures,
                r.peak[0],
                r.peak[1]
            )
            .unwrap();
            let join = |v: [u64; 4]| v.map(|n| n.to_string()).join("|");
            let contention =
                std::array::from_fn(|i| m.slot_contention[i] - base.slot_contention[i]);
            write!(
                out,
                ",{},{},{},{},{},{},{},{},{}",
                join(contention),
                join(r.frames),
                join(r.slots),
                join(r.source_drops),
                c.audio,
                r.audio_drops,
                join(r.underruns),
                join(r.overruns),
                c.max_readback_ticks
            )
            .unwrap();
            write!(
                out,
                ",{},{},{}",
                c.alias_us, c.alias_events, c.unexpected_slates
            )
            .unwrap();
            if r.sec == last_sec(&self.rows) {
                writeln!(out, ",{in_use},{failures},{}", after.handles).unwrap();
            } else {
                writeln!(out, ",,,").unwrap();
            }
        }
        out.flush().unwrap();
    }
}

fn last_sec(rows: &[Row]) -> u64 {
    rows.last().unwrap().sec
}
