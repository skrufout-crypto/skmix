"""Audit one outputs_lab run with ffprobe and ffmpeg from PATH (Python 3.10+).

Use --decode for a complete software decode of both tracks, including recovered
recordings. Otherwise video frame counts are H.264 access units (one per
packet in the lab). A/V differences in probe.json are audio minus video.
"""
import argparse
from dataclasses import dataclass, field
from fractions import Fraction
import json
from pathlib import Path
import re
import subprocess as sp
import tempfile

FLAGS = getattr(sp, "CREATE_NO_WINDOW", 0)
VIDEO = dict(codec_name="h264", pix_fmt="yuv420p", color_range="tv",
             color_space="bt709", color_transfer="bt709", color_primaries="bt709",
             field_order="progressive")
AUDIO = dict(codec_name="aac", sample_rate="48000", channels="2", channel_layout="stereo")
ENTRIES = ("packet=stream_index,pts,dts,flags:stream=index,codec_type,width,height,"
           "has_b_frames,r_frame_rate,avg_frame_rate,time_base," + ",".join(VIDEO | AUDIO))
FFMPEG = ["ffmpeg", "-nostdin", "-hide_banner", "-v", "error"]


def ms(t):
    return round(float(1000 * t), 6)


@dataclass
class Track:
    pts: list = field(default_factory=list)
    packets: int = 0
    keyframes: int = 0
    first_key: bool = False
    last_dts: int | None = None
    dts_violations: int = 0
    missing_dts: int = 0
    initial_missing_dts: int = 0
    negative_cts: int = 0
    corrupt: int = 0

    def append(self, packet):
        flags = packet["flags"]
        if not self.packets:
            self.first_key = "K" in flags
        self.keyframes += "K" in flags
        self.corrupt += "C" in flags
        self.packets += 1
        if packet["pts"] != "N/A":
            self.pts.append(int(packet["pts"]))
        if packet["dts"] == "N/A":
            self.missing_dts += 1
            self.initial_missing_dts += self.last_dts is None
            return
        dts = int(packet["dts"])
        if self.last_dts is not None and dts <= self.last_dts:
            self.dts_violations += 1
        self.last_dts = dts
        if packet["pts"] != "N/A" and self.pts[-1] < dts:
            self.negative_cts += 1

    def describe(self, stream, matroska):
        if not self.pts:
            raise ValueError("track has no timestamps")
        self.pts.sort()
        # Matroska carries PTS. With reordering the demuxer can only infer
        # DTS after its initial B-frame delay. Do not invent missing stamps.
        delay = int(stream.get("has_b_frames", 0)) if matroska else 0
        monotonic = (self.dts_violations == 0 and self.last_dts is not None and
                     self.missing_dts == self.initial_missing_dts <= delay)
        return dict(stream=stream, packets=self.packets, corrupt=self.corrupt,
                    first_pts=self.pts[0], last_pts=self.pts[-1],
                    missing_pts=self.packets-len(self.pts), missing_dts=self.missing_dts,
                    initial_missing_dts=self.initial_missing_dts, dts_monotonic=monotonic,
                    dts_violations=self.dts_violations, negative_cts=self.negative_cts)


def read_packets(path):
    tracks = {}
    streams = {}
    cmd = ["ffprobe", "-v", "error", "-show_entries", ENTRIES, "-of", "compact", str(path)]
    # Stream compact rows. Keep only integer PTS, not a JSON tree of every
    # packet or payload in a 30 minute recording. Never copy native log text.
    with tempfile.TemporaryFile() as errors, sp.Popen(
        cmd, stdout=sp.PIPE, stderr=errors, stdin=sp.DEVNULL, creationflags=FLAGS
    ) as proc:
        for raw in proc.stdout:
            tag, _, data = raw.rstrip().decode("utf-8", "replace").partition("|")
            if tag not in ("stream", "packet"):
                continue
            fields = dict(part.split("=", 1) for part in data.split("|") if "=" in part)
            if tag == "stream":
                streams[fields["codec_type"]] = fields
            else:
                index = fields["stream_index"]
                if index not in tracks:
                    tracks[index] = Track()
                tracks[index].append(fields)
        status = proc.wait()
        errors.seek(0)
        error_lines = sum(1 for _ in errors)
    if status or not {"video", "audio"} <= streams.keys():
        raise ValueError("ffprobe could not find both tracks")
    return streams, tracks, error_lines


def cfr(pts, time_base):
    # All presentation timestamps must fit one uniformly spaced 60 Hz
    # lattice after quantization. Compare in integer units. For a millisecond
    # time base this permits 16/17 ticks, for MPEG-TS exactly 1500 ticks.
    scale = time_base.numerator * 60
    step = time_base.denominator
    low = high = 0
    invalid = 0
    for i, t in enumerate(pts):
        error = (t - pts[0]) * scale - i * step
        low, high = min(error, low), max(error, high)
        if i and abs((t - pts[i-1]) * scale - step) >= scale:
            invalid += 1
    return dict(cfr_60=len(pts) >= 2 and not invalid and high-low < scale,
                bad_intervals=invalid, phase_span_ticks=round((high-low)/scale, 6))


def first_picture(path):
    # Convert AVCC length prefixes and container parameter sets to Annex B.
    # A keyframe flag alone does not prove the first VCL NAL is an IDR.
    result = sp.run(FFMPEG + ["-i", str(path), "-map", "0:v:0", "-frames:v", "1",
                    "-c:v", "copy", "-bsf:v", "h264_mp4toannexb", "-f", "h264", "pipe:1"],
                    capture_output=True, creationflags=FLAGS, timeout=60, check=True)
    types = [n[0] & 31 for n in re.split(b"\x00\x00+\x01", result.stdout)[1:] if n]
    first = next((i for i, n in enumerate(types) if 1 <= n <= 5), len(types))
    return dict(first_nal_types=types, first_idr=types[first:first+1] == [5],
                sps_before_picture=7 in types[:first], pps_before_picture=8 in types[:first])


def decode(path):
    result = sp.run(FFMPEG + ["-xerror", "-progress", "pipe:1", "-threads", "4",
                    "-i", str(path), "-map", "0:v:0", "-map", "0:a:0",
                    "-fps_mode", "passthrough", "-f", "null", "-"],
                    capture_output=True, creationflags=FLAGS)
    progress = dict(row.split(b"=", 1) for row in result.stdout.splitlines() if b"=" in row)
    return dict(exit_code=result.returncode, complete=progress.get(b"progress") == b"end",
                frames=int(progress.get(b"frame", 0)), error_lines=len(result.stderr.splitlines()))


def probe(path, full_decode, require_sync):
    streams, tracks, errors = read_packets(path)
    video, audio = streams["video"], streams["audio"]
    v, a = tracks[video["index"]], tracks[audio["index"]]
    mkv = path.suffix.lower() == ".mkv"
    vs, ars = v.describe(video, mkv), a.describe(audio, mkv)
    vt, at = Fraction(video["time_base"]), Fraction(audio["time_base"])
    vs.update(cfr(v.pts, vt), keyframes=v.keyframes, first_key=v.first_key)
    vs.update(first_picture(path))
    # Do not use integer packet.duration (16/21 ms after FLV rounding).
    start = a.pts[0]*at - v.pts[0]*vt
    end = a.pts[-1]*at + Fraction(1024, 48000) - v.pts[-1]*vt - Fraction(1, 60)
    within = max(abs(start), abs(end), abs(end-start)) <= Fraction(15, 1000)
    checks = dict(probe_clean=errors == 0, video=VIDEO.items() <= video.items(),
                  audio=AUDIO.items() <= audio.items(), rate=Fraction(video["r_frame_rate"]) == 60,
                  cfr=vs["cfr_60"], first_idr=vs["first_key"] and vs["first_idr"],
                  parameter_sets=vs["sps_before_picture"] and vs["pps_before_picture"])
    for key, track in [("video", vs), ("audio", ars)]:
        checks[key+"_timestamps"] = (track["dts_monotonic"] and not track["negative_cts"]
                                    and not track["missing_pts"] and not track["corrupt"])
    if require_sync:
        checks["av_sync"] = within
    result = dict(bytes=path.stat().st_size, video=vs, audio=ars, probe_error_lines=errors,
                  frames=v.packets, frame_count_source="video_packets",
                  packets=v.packets+a.packets, av_start_ms=ms(start), av_end_ms=ms(end),
                  av_drift_ms=ms(end-start), sync_within_15ms=within, checks=checks)
    if full_decode:
        d = decode(path)
        result.update(decode=d, frames=d["frames"], frame_count_source="decoder")
        checks["decode"] = (d["exit_code"] == 0 and d["complete"] and
                            d["error_lines"] == 0 and d["frames"] == v.packets)
    result["ok"] = all(checks.values())
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--decode", action="store_true", help="decode every video and audio packet")
    args = parser.parse_args()
    directory = args.directory.resolve()
    if not directory.is_dir():
        parser.error("expected a lab run directory")
    info = directory / "run.json"
    run = json.loads(info.read_text(encoding="utf-8-sig")) if info.exists() else {}
    require_sync = run.get("seconds", 0) >= 1800 and not run.get("kill")
    files = {}
    for path in sorted(directory.iterdir()):
        if not path.is_file() or path.suffix.lower() not in {".flv", ".mkv", ".mp4", ".ts"}:
            continue
        try:
            row = probe(path, args.decode, require_sync)
            issues = [name for name, ok in row["checks"].items() if not ok]
            print(path.name, f"v={row['video']['packets']} a={row['audio']['packets']}",
                  f"A-V ms={row['av_start_ms']}..{row['av_end_ms']}", issues or "OK", flush=True)
        except (OSError, ValueError, KeyError, ZeroDivisionError, sp.SubprocessError) as exc:
            # No native command lines, environment, URLs or diagnostics in reports.
            row = dict(ok=False, error=type(exc).__name__)
            print(path.name, row["error"], flush=True)
        files[path.name] = row
    report = dict(ok=bool(files) and all(f["ok"] for f in files.values()),
                  decode=args.decode, sync_required=require_sync, files=files)
    (directory / "probe.json").write_text(json.dumps(report, indent=2)+"\n", encoding="utf-8")
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
