use super::feed::{Pools, Tick};
use encode::EncoderStats;
use outputs::live::Broadcast;
use serde_json::{json, Value};
use skmix_core::OutputId;

pub(super) fn output(b: &Broadcast, id: OutputId) -> Value {
    let Some(s) = b.output(id) else {
        return Value::Null;
    };
    json!({"status":format!("{:?}",s.status),"packets":s.packets,"video":s.video,"audio":s.audio,"bytes":s.bytes,"drops":s.dropped,
    "skip":s.skipped,"retries":s.reconnects,"queue":s.queued,"kbps":s.bitrate_kbps,"path":s.path.as_ref().and_then(|p|p.file_name()).and_then(|n|n.to_str()),
    "free":s.free_bytes,"duration_ms":s.duration_ms,"rtt":s.rtt_ms,"loss":s.loss_pct,"mbps":s.mbps,"idr":s.first_idr})
}
fn encoder(s: &EncoderStats) -> Value {
    json!({"backend":format!("{:?}",s.backend),"active":s.active,"aac":s.aac,"degraded":s.degraded,"frames":s.frames,"video":s.video_packets,
    "audio":s.audio_packets,"dv":s.dropped_video,"da":s.dropped_audio,"clip":s.clipped_samples,"avg":s.avg_ms,"p99":s.p99_ms,
    "win_avg":s.window_avg_ms,"win_p99":s.window_p99_ms,"kbps":s.bitrate_kbps,"first_ms":s.first_packet_ms,
    "first_frames":s.first_delay_frames,"delay_p99":s.delay_p99_ms,"max_frames":s.max_delay_frames})
}
pub(super) fn summary(b: &Broadcast) -> Value {
    let n = b.ndi();
    let enc = b.encoders();
    json!({"stream":encoder(&enc.stream),"archive":encoder(&enc.record),"rtmp1":output(b,OutputId::Rtmp1),
        "rtmp2":output(b,OutputId::Rtmp2),"rec":output(b,OutputId::Recorder),"srt":output(b,OutputId::Srt),
        "ndi":{"video":n.frames,"audio":n.audio_frames,"bytes":n.bytes,"drops":n.dropped,"peers":n.connections,"queue":n.queued}})
}
pub(super) fn sample(b: &Broadcast, t: &Tick, p: &Pools) -> Value {
    let mut row = summary(b);
    row["source"] = json!({"frames":t.frame,"video":t.video,"audio":t.audio,"drops":t.drops,"gaps":t.gaps,
        "missed":t.missed,"uyvy":t.uyvy,"cuts":t.cuts,"mp4":t.mp4,"slate":t.slate,"late_us":t.late_us,"cpu_p99_ns":t.cpu_ns,"gpu_p99_ns":t.gpu_ns});
    row["pools"] = json!(p.stats());
    row
}

pub(super) fn check(case: &super::Case, result: &Value) {
    let mode = case.mode.as_str();
    let source = &result["source"];
    let outputs = &result["outputs"];
    let count = case.seconds * super::SECOND;
    assert_eq!(source["drops"], 0);
    assert_eq!(source["gaps"], 0);
    assert_eq!(source["missed"], 0);
    assert_eq!(result["pools"], json!([0, 0]));
    for lane in ["stream", "archive"] {
        let codec = &outputs[lane];
        assert_eq!(codec["dv"], 0);
        assert_eq!(codec["da"], 0);
        if lane == "stream" || matches!(mode, "full" | "smoke" | "chaos" | "independent") {
            assert_eq!(codec["video"], count);
        } else if mode != "cycling" {
            assert_eq!(codec["frames"], 0);
        }
    }
    if mode == "clip" {
        assert!(outputs["stream"]["clip"].as_u64().unwrap() > 0);
    }
    if mode == "light" {
        let limit = match case.preset.as_str() {
            "p4" | "p7" | "qsv" => 8.0,
            "veryfast" => 12.0,
            _ => f64::INFINITY,
        };
        assert!(outputs["stream"]["p99"].as_f64().unwrap() <= limit);
    }
    for name in ["rtmp1", "rtmp2", "srt", "rec", "ndi"] {
        let out = &outputs[name];
        if out.is_null()
            || (name == "ndi" && !matches!(mode, "smoke" | "full" | "chaos"))
            || (name == "rtmp1" && matches!(mode, "chaos" | "stuck"))
            || (name == "srt" && mode == "listener")
        {
            continue;
        }
        assert_eq!(out["drops"], 0, "{name}");
        if name != "rec" || !case.cycle() {
            assert_eq!(out["video"], count, "{name}");
        }
    }
}
