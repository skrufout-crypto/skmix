//! Explicit numeric allow-list. Configs, URLs, stream IDs and driver error
//! strings never enter the telemetry stream.
use crate::controller::{Shutdown, WindowStats};
use serde_json::{json, Value};
use skmix_config::AppConfig;
use skmix_core::{InputStatus, MediaError, OutputStatus, TelemetrySnapshot};
use std::{
    fs::File,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

pub(crate) struct Monitor {
    log: Option<File>,
    epoch: Instant,
    last: u64,
    audio_peak: u64,
}
impl Monitor {
    pub fn open(path: Option<&Path>) -> Result<Self, MediaError> {
        Ok(Self {
            log: path.map(File::create_new).transpose()?,
            epoch: Instant::now(),
            last: 0,
            audio_peak: 0,
        })
    }
    fn emit(&mut self, entry: &Value) {
        if let Some(log) = &mut self.log {
            if writeln!(log, "{entry}").is_err() {
                self.log = None;
                tracing::error!("Could not write telemetry");
            }
        }
    }
    pub fn start(&mut self, cfg: &AppConfig, gui: bool) {
        self.epoch = Instant::now();
        self.emit(&json!({"kind":"init","fps":cfg.project.fps.fps_num(),"pid":std::process::id(),"gui":gui,
            "buses":skmix_core::OutputId::ALL.map(|id|cfg.outputs.audio_bus(id).index())}));
    }
    pub fn action(&mut self, tag: &str, elapsed: Duration, ok: bool) {
        if self.log.is_some() {
            self.emit(&json!({"kind":"action","at_ms":self.epoch.elapsed().as_millis(),"action":tag,"duration_us":elapsed.as_micros(),"ok":ok}));
        }
    }
    pub fn sample(
        &mut self,
        s: &TelemetrySnapshot,
        window: WindowStats,
        depth: u32,
        stopping: bool,
    ) {
        let second = s.clock.ticks / u64::from(s.clock.fps.fps_num());
        self.audio_peak = self.audio_peak.max(s.audio_process_ns);
        if !stopping && second <= self.last {
            return;
        }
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
        let audio=s.audio_buses.map(|a|json!({"m":a.momentary_lufs,"s":a.short_term_lufs,
             "i":a.integrated_lufs,"peak":a.levels.peak_dbfs,"true_peak":a.true_peak_dbtp,"clipped":a.clipped_samples}));
        self.emit(&json!({
            "kind":if stopping{"drain"}else{"tick"},"second":second,"wall_ms":self.epoch.elapsed().as_millis(),
            "ticks":s.clock.ticks,"program":s.program.get()+1,"fps":s.actual_fps,
            "program_drops":m.program_drops,"missed":s.clock.missed_ticks,"jitter_us":s.jitter_p99_us,
            "nv12":m.nv12_readbacks,"uyvy":m.uyvy_readbacks,"cpu_ns":m.cpu_ns,"gpu_ns":m.gpu_ns,
            "active":active,"slates":m.slates,"uploads":m.uploads,"running":running,
            "sent":sent,"drops":dropped,"reconnects":reconnects,
            "recorded":record.bytes,"record_ms":record.duration_ms,"sdi_depth":depth,"corrections":s.sdi_drift_corrections,
            "video_encoders":s.active_video_encoders,"aac_encoders":s.active_aac_encoders,
            "encode_video_drops":s.encoders.map(|e|e.dropped_video),"encode_audio_drops":s.encoders.map(|e|e.dropped_audio),
            "audio_drops":m.audio_output_drops,"audio_ns":s.audio_process_ns,"audio_peak_ns":self.audio_peak,"audio":audio,
            "gui_frames":window.frames,"gui_fps":window.fps,"minimized":window.minimized,
            "hdmi":window.hdmi,"hdmi_frames":window.presents
        }));
        self.audio_peak = 0;
    }
    pub fn end(&mut self, summary: Shutdown) {
        self.emit(
            &json!({"kind":"stop","ticks":summary.ticks,"stop_us":summary.stop_us,
              "in_use":summary.in_use,"pool_failures":summary.failures}),
        );
        tracing::info!(
            in_use = summary.in_use,
            stop_us = summary.stop_us,
            pool_failures = summary.failures,
            "Media stopped"
        );
    }
}
