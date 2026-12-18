//! Only counters and fixed encoder identifiers. Configs, URLs, stream IDs and driver error
//! strings never enter the telemetry stream.
use crate::controller::{Shutdown, WindowStats};
use serde_json::{json, Value};
use skmix_config::AppConfig;
use skmix_core::{InputStatus, MediaError, OutputStatus, TelemetrySnapshot};
use std::{
    fs::File,
    io::Write,
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, Sender};
struct Writer {
    #[cfg(all(windows, feature = "mem-diag", feature = "gui"))]
    views: crate::memory::DeviceSlot,
    queue: Option<Sender<Value>>,
    sampled: Receiver<()>,
    job: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    dropped: u64,
}
impl Writer {
    fn new(path: &std::path::Path, options: &crate::Launch) -> std::io::Result<Self> {
        #[cfg(not(all(windows, feature = "mem-diag")))]
        let _ = options;
        let mut file = File::create_new(path)?;
        let csv = path.extension().is_some_and(|ext| ext == "csv");
        let (tx, rx) = bounded::<Value>(24);
        let (ack, sampled) = bounded(1);
        #[cfg(all(windows, feature = "mem-diag", feature = "gui"))]
        let views = crate::memory::DeviceSlot::default();
        #[cfg(all(windows, feature = "mem-diag"))]
        let files = (csv && options.qualify_local)
            .then(|| {
                crate::memory::Files::open(
                    path,
                    options.seconds.unwrap_or_default(),
                    #[cfg(feature = "gui")]
                    views.clone(),
                )
            })
            .transpose()?;
        let job = std::thread::Builder::new()
            .name("skmix-telemetry".into())
            .spawn(move || {
                let mut stats = csv.then(crate::resources::Csv::default);
                #[cfg(all(windows, feature = "mem-diag"))]
                let mut memory = files.map(crate::memory::Recorder::new);
                while let Ok(row) = rx.recv() {
                    if row.is_null() {
                        #[cfg(all(windows, feature = "mem-diag"))]
                        if let (Some(rec), Some(csv)) = (&mut memory, &stats) {
                            rec.before_stop(csv)?;
                        }
                        let _ = ack.try_send(());
                        continue;
                    }
                    if let Some(csv) = &mut stats {
                        #[cfg(all(windows, feature = "mem-diag"))]
                        let stamp = crate::memory::timestamp();
                        csv.write(&mut file, &row)?;
                        #[cfg(all(windows, feature = "mem-diag"))]
                        if let Some(rec) = &mut memory {
                            rec.observe(csv, &row, stamp, rx.len())?;
                        }
                    } else {
                        writeln!(file, "{row}")?;
                    }
                }
                file.flush()
            })?;
        Ok(Self {
            #[cfg(all(windows, feature = "mem-diag", feature = "gui"))]
            views,
            queue: Some(tx),
            sampled,
            job: Some(job),
            dropped: 0,
        })
    }
    fn finish(&mut self) -> std::io::Result<()> {
        self.queue.take();
        if let Some(job) = self.job.take() {
            job.join()
                .map_err(|_| std::io::Error::other("telemetry worker panicked"))??;
        }
        Ok(())
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
pub(crate) struct Monitor {
    log: Option<Writer>,
    epoch: Instant,
    last: u64,
    audio_peak: u64,
}
impl Monitor {
    pub fn open(options: &crate::Launch) -> Result<Self, MediaError> {
        Ok(Self {
            log: options
                .metrics
                .as_deref()
                .map(|p| Writer::new(p, options))
                .transpose()?,
            epoch: Instant::now(),
            last: 0,
            audio_peak: 0,
        })
    }
    #[cfg(all(windows, feature = "mem-diag", feature = "gui"))]
    pub fn attach(&self, views: &crate::program::Views) {
        if let (Some(log), Some(view)) = (&self.log, views.lock().as_ref()) {
            let _ = log.views.set(Box::new(view.allocator_probe()));
        }
    }
    #[cfg(all(windows, feature = "mem-diag"))]
    pub fn command(&mut self, ticks: u64, command: &skmix_core::ControlCommand) {
        use skmix_core::ControlCommand;
        let (tag, value) = match command {
            ControlCommand::Cut(id) => ("cut", u32::from(id.get()) + 1),
            ControlCommand::SetStreamBitrateKbps(kbps) => ("rate", *kbps),
            _ => return,
        };
        self.emit(json!({"kind":"command","at_ms":self.epoch.elapsed().as_millis(),"unix_us":crate::memory::timestamp(),"event":tag,"ticks":ticks,"value":value}));
    }
    fn emit(&mut self, mut entry: Value) {
        if let Some(log) = &mut self.log {
            entry["writer_dropped"] = json!(log.dropped);
            if let Some(queue) = &log.queue {
                if matches!(entry["kind"].as_str(), Some("stop" | "drain")) {
                    if queue.send_timeout(entry, Duration::from_secs(2)).is_err() {
                        log.dropped += 1;
                    }
                } else if queue.try_send(entry).is_err() {
                    log.dropped += 1;
                }
            }
        }
    }
    /// Called only after the last requested tick. Never wait during a live program.
    pub fn last_sample(&self) {
        let Some(writer) = &self.log else { return };
        if writer
            .queue
            .as_ref()
            .is_some_and(|q| q.try_send(Value::Null).is_ok())
        {
            let timeout = if cfg!(all(windows, feature = "mem-diag")) {
                2000
            } else {
                80
            };
            let _ = writer.sampled.recv_timeout(Duration::from_millis(timeout));
        }
    }
    pub fn start(&mut self, cfg: &AppConfig, gui: bool) {
        self.epoch = Instant::now();
        self.emit(
            json!({"kind":"init","fps":cfg.project.fps.fps_num(),"pid":std::process::id(),"gui":gui,
            "buses":skmix_core::OutputId::ALL.map(|id|cfg.outputs.audio_bus(id).index())}),
        );
    }
    pub fn action(&mut self, tag: &str, elapsed: Duration, ok: bool) {
        if self.log.is_some() {
            self.emit(json!({"kind":"action","at_ms":self.epoch.elapsed().as_millis(),"action":tag,"duration_us":elapsed.as_micros(),"ok":ok}));
        }
    }
    pub fn sample(
        &mut self,
        s: &TelemetrySnapshot,
        window: WindowStats,
        depth: u32,
        stopping: bool,
        pools: (usize, u64),
    ) {
        let second = s.clock.ticks / u64::from(s.clock.fps.fps_num());
        self.audio_peak = self.audio_peak.max(s.audio_process_ns);
        if !stopping && second <= self.last {
            return;
        }
        let _cost = crate::resources::SnapshotCost::start();
        self.last = second;
        let m = s.mixer;
        if second % 5 == 0 || stopping {
            tracing::info!(
                second,
                ticks = s.clock.ticks,
                program = s.program.get() + 1,
                fps = s.actual_fps,
                drops = m.program_drops,
                missed = s.clock.missed_ticks,
                video = s.active_video_encoders,
                aac = s.active_aac_encoders,
                recorded_bytes = s.recording.bytes,
                "Program"
            );
        }
        if self.log.is_none() {
            return;
        }
        let active = s
            .inputs
            .each_ref()
            .map(|(status, _)| matches!(status, InputStatus::Active { .. }));
        let running = s
            .outputs
            .each_ref()
            .map(|(status, _)| matches!(status, OutputStatus::Running));
        let sent = s.outputs.each_ref().map(|(_, stats)| stats.packets_sent);
        let dropped = s.outputs.each_ref().map(|(_, stats)| stats.dropped_count);
        let reconnects = s.outputs.each_ref().map(|(_, stats)| stats.reconnects);
        let record = &s.recording;
        let rates = rate_report(s);
        let audio=s.audio_buses.map(|a|json!({"m":a.momentary_lufs,"s":a.short_term_lufs,
             "i":a.integrated_lufs,"peak":a.levels.peak_dbfs,"true_peak":a.true_peak_dbtp,"clipped":a.clipped_samples}));
        self.emit(json!({
            "kind":if stopping{"drain"}else{"tick"},"second":second,"wall_ms":self.epoch.elapsed().as_millis(),
            "ticks":s.clock.ticks,"in_use":pools.0,"pool_failures":pools.1,"program":s.program.get()+1,"fps":s.actual_fps,
            "program_drops":m.program_drops,"missed":s.clock.missed_ticks,"jitter_us":s.jitter_p99_us,
            "nv12":m.nv12_readbacks,"uyvy":m.uyvy_readbacks,"cpu_ns":m.cpu_ns,"gpu_ns":m.gpu_ns,
            "active":active,"slates":m.slates,"uploads":m.uploads,"running":running,
            "sent":sent,"drops":dropped,"reconnects":reconnects,
            "recorded":record.bytes,"record_ms":record.duration_ms,"sdi_depth":depth,"corrections":s.sdi_drift_corrections,
            "video_encoders":s.active_video_encoders,"aac_encoders":s.active_aac_encoders,
            "encode_video_drops":s.encoders.map(|e|e.dropped_video),"encode_audio_drops":s.encoders.map(|e|e.dropped_audio),
            "audio_drops":m.audio_output_drops,"audio_ns":s.audio_process_ns,"audio_peak_ns":self.audio_peak,"audio":audio,
            "gui_max_gap_us":window.max_gap_us,"gui_resize_max_us":window.resize_max_us,
            "gui_resize_intervals":window.resize_intervals,"gui_resize_over_25ms":window.resize_over_25ms,
            "gui_frames":window.frames,"gui_fps":window.fps,"minimized":window.minimized,
            "hdmi":window.hdmi,"hdmi_frames":window.presents,"rates":rates
        }));
        self.audio_peak = 0;
    }
    pub fn end(&mut self, summary: Shutdown) -> Result<(), MediaError> {
        self.emit(
            json!({"kind":"stop","ticks":summary.ticks,"stop_us":summary.stop_us,
              "in_use":summary.in_use,"pool_failures":summary.failures}),
        );
        tracing::info!(
            in_use = summary.in_use,
            stop_us = summary.stop_us,
            pool_failures = summary.failures,
            "Media stopped"
        );
        if let Some(log) = &mut self.log {
            log.finish()?;
            if log.dropped > 0 {
                tracing::warn!(rows = log.dropped, "Telemetry queue full");
            }
        }
        Ok(())
    }
}

fn rate_report(s: &TelemetrySnapshot) -> Value {
    let details = |p: Option<&skmix_core::EffectiveEncodeProfile>| {
        p.map(
            |p| {
                let options = p.options.iter().map(|(key,value)| format!("{key}={value}")).collect::<Vec<_>>().join("|");
                json!({"backend":p.backend,"preset":p.preset,"downgraded":p.downgraded.join("|"), "options":options})
            },
        )
    };
    let mode = |m| match m {
        Some(skmix_core::BitrateReconfigMode::InPlace) => "InPlace",
        Some(skmix_core::BitrateReconfigMode::HotSwap) => "HotSwap",
        None => "",
    };
    json!({
        "stream":details(s.effective_stream_backend.as_deref()),
        "record":details(s.effective_record_backend.as_deref()),
        "target":[s.target_stream_bitrate_kbps,s.target_record_bitrate_kbps],
        "actual":[s.actual_stream_bitrate_kbps,s.actual_record_bitrate_kbps],
        "mode":[mode(s.bitrate_reconfig_mode),mode(s.record_bitrate_reconfig_mode)],
        "changes":[s.bitrate_changes_count,s.record_bitrate_changes_count],
        "failures":[s.bitrate_reconfig_failures,s.record_bitrate_reconfig_failures],
    })
}
