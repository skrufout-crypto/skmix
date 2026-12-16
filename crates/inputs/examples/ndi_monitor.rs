//! Record the selected lab sender's audio for offline analysis, never images.
//! `ndi_monitor <sender-name> <seconds> <unused.f32le> <unused.csv>`
//! All offsets and lengths in the CSV refer to interleaved stereo sample pairs.
#![forbid(unsafe_code)]

#[cfg(not(feature = "ndi"))]
fn main() {
    eprintln!("Rebuild the monitor with --features ndi");
}

#[cfg(feature = "ndi")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    enabled::run()
}

#[cfg(feature = "ndi")]
mod enabled {
    use std::{
        error::Error,
        fs::File,
        io::{BufWriter, Write},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use inputs::{InputPools, NdiFinder, NdiInput};
    use skmix_core::{AudioFormat, ChannelId, FramePool, InputReceiver, InputSender, VideoInput};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    fn select(names: Vec<String>, tag: &str) -> Result<Option<String>> {
        let suffix = format!("({tag})");
        let mut matches = names
            .into_iter()
            .filter(|n| n == tag || n.ends_with(&suffix));
        let found = matches.next();
        if matches.next().is_some() {
            return Err("Ambiguous sender name, supply full HOST (name)".into());
        }
        Ok(found)
    }

    fn discover(finder: &mut NdiFinder, tag: &str) -> Result<String> {
        let end = Instant::now() + Duration::from_secs(90);
        while Instant::now() < end {
            if let Some(name) = select(finder.sources(Duration::from_millis(250))?, tag)? {
                return Ok(name);
            }
        }
        Err("Test sender not discovered".into())
    }

    fn capture(
        input: &NdiInput,
        rx: &InputReceiver,
        duration: Duration,
        mut pcm: BufWriter<File>,
        mut csv: BufWriter<File>,
    ) -> Result<()> {
        writeln!(csv, "elapsed_us,unix_us,offset_samples,samples,rate,pts90k,sequence,video_frames,video_pts90k,sdk_video_drops,sdk_audio_drops,slot_overwrites,queue_drops")?;
        let epoch = Instant::now();
        let unix = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let mut first = None;
        let mut last = epoch;
        let mut report = epoch + Duration::from_secs(1);
        let mut video = 0u64;
        let mut video_pts = None;
        let mut offset = 0u64;
        let mut audio = 0u64;
        loop {
            if let Some(v) = rx.video.take() {
                if video == 0 {
                    println!(
                        "received {}x{} {:?} {:?}",
                        v.format.width, v.format.height, v.format.pixel_format, v.format.source_fps
                    );
                }
                video += 1;
                video_pts = Some(v.pts.0);
            }
            for a in rx.audio.try_iter() {
                if a.format != AudioFormat::STEREO_48K {
                    return Err("Expected stereo 48 kHz".into());
                }
                last = a.capture_instant;
                let origin = first.get_or_insert(last);
                let elapsed = last.saturating_duration_since(*origin);
                let timestamp = unix + last.saturating_duration_since(epoch);
                let count = a.num_samples_per_channel;
                pcm.write_all(&a.buffer.as_slice()[..count * 8])?;
                writeln!(
                    csv,
                    "{},{},{offset},{count},48000,{},{},{video},{},{},{},{},{}",
                    elapsed.as_micros(),
                    timestamp.as_micros(),
                    a.pts.0,
                    a.sequence,
                    video_pts.unwrap_or(-1),
                    input.dropped_frames(),
                    input.dropped_audio_frames(),
                    rx.video.stats().overwritten_drops,
                    rx.audio_drops()
                )?;
                audio += 1;
                offset += u64::try_from(count)?;
            }
            let now = Instant::now();
            if now >= report {
                pcm.flush()?;
                csv.flush()?;
                println!("elapsed_ms={} video={video} audio={audio} samples={offset} sdk_drops={}/{} slot={} queue={}",
                     now.duration_since(first.unwrap_or(epoch)).as_millis(), input.dropped_frames(),
                     input.dropped_audio_frames(), rx.video.stats().overwritten_drops, rx.audio_drops());
                report = now + Duration::from_secs(1);
            }
            if first.is_some_and(|start| now.duration_since(start) >= duration)
                || now.duration_since(last) > Duration::from_secs(10)
            {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        pcm.flush()?;
        csv.flush()?;
        println!(
            "finished video={video} audio={audio} samples={offset} channels={}",
            input.audio_channels()
        );
        if video == 0 || audio == 0 {
            return Err("No usable A/V signal".into());
        }
        Ok(())
    }

    pub(super) fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let [tag, seconds, raw, meta] = args.as_slice() else {
            return Err(
                "usage: ndi_monitor <sender-name> <seconds> <unused.f32le> <unused.csv>".into(),
            );
        };
        let duration = Duration::from_secs(seconds.parse()?);
        if tag.trim().is_empty() || duration.is_zero() {
            return Err("Specify sender name and positive duration".into());
        }
        let mut finder = NdiFinder::new()?;
        let name = discover(&mut finder, tag)?;
        let pcm = BufWriter::with_capacity(256 * 1024, File::create_new(raw)?);
        let csv = BufWriter::new(File::create_new(meta)?);
        let pools = InputPools {
            video: FramePool::new("probe-video", 4, 1920 * 1080 * 4),
            audio: FramePool::new("probe-pcm", 64, 4096 * 8),
        };
        let mut input = NdiInput::new(ChannelId::ALL[0], pools, name, false, 0);
        let (tx, rx) = InputSender::new(48);
        input.start(tx)?;
        let result = capture(&input, &rx, duration, pcm, csv);
        input.stop()?;
        result
    }

    #[cfg(test)]
    #[test]
    fn exact_match_does_not_follow_neighboring_senders() {
        let names = vec!["A (SKMIX 12)".to_owned(), "B (SKMIX 1)".to_owned()];
        assert_eq!(
            select(names.clone(), "SKMIX 1").unwrap().as_deref(),
            Some("B (SKMIX 1)")
        );
        assert!(select(names, "SKMIX").unwrap().is_none());
        let dual = vec!["A (SKMIX)".to_owned(), "B (SKMIX)".to_owned()];
        assert!(select(dual.clone(), "SKMIX").is_err());
        assert_eq!(
            select(dual, "A (SKMIX)").unwrap().as_deref(),
            Some("A (SKMIX)")
        );
    }
}
