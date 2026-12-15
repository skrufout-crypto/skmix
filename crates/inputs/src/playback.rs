//! Merge decoder output by presentation time, with bounded lookahead for B frames.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use skmix_core::{AudioFrame, InputSender, InputStatus, MediaError, Pts90k, VideoFrame};

use crate::{
    ffi::ffmpeg::{Decoded, Decoder},
    worker::StopToken,
    InputPools,
};

#[derive(Default, Clone)]
pub(crate) struct Mode(Arc<AtomicU8>);

impl Mode {
    pub(crate) fn name(&self) -> &'static str {
        match self.0.load(Ordering::Acquire) {
            1 => "SW",
            2 if cfg!(windows) => "D3D11VA",
            2 => "VAAPI",
            _ => "Pending",
        }
    }

    pub(crate) fn reset(&self) {
        self.0.store(0, Ordering::Release);
    }
}

#[derive(Default)]
struct Track {
    last: Option<i64>,
    sequence: u64,
}

impl Track {
    fn stamp(&mut self, pts: i64) -> Option<u64> {
        if self.last.is_some_and(|last| last >= pts) {
            return None;
        }
        self.last = Some(pts);
        let seq = self.sequence;
        self.sequence += 1;
        Some(seq)
    }
}

/// A single clock for both streams and all file epochs. Reopening on a GPU
/// error keeps the same epoch and discards the prefix already presented.
pub(crate) struct Playback {
    pub(crate) sender: InputSender,
    pub(crate) stop: StopToken,
    pub(crate) mode: Mode,
    pools: InputPools,
    video: Track,
    audio: Track,
    offset: i64,
    anchor: Option<(Instant, i64)>,
    live: bool,
    previous_video: Option<Instant>,
}

impl Playback {
    pub(crate) fn new(sender: InputSender, stop: StopToken, mode: Mode, pools: InputPools) -> Self {
        Self {
            sender,
            stop,
            mode,
            pools,
            video: Track::default(),
            audio: Track::default(),
            offset: 0,
            anchor: None,
            live: false,
            previous_video: None,
        }
    }

    pub(crate) fn videos(&self) -> u64 {
        self.video.sequence
    }

    #[cfg(feature = "srt")]
    pub(crate) fn enable_live_pacing(&mut self) {
        self.live = true;
    }

    pub(crate) fn advance(&mut self, duration: i64) -> Result<(), MediaError> {
        self.offset = self
            .offset
            .checked_add(duration)
            .ok_or(MediaError::SizeOverflow)?;
        Ok(())
    }

    pub(crate) fn reconnect(&mut self) {
        self.anchor = None;
        self.previous_video = None;
        self.offset = self
            .video
            .last
            .max(self.audio.last)
            .unwrap_or(-1)
            .saturating_add(1);
    }

    fn pace(&mut self, pts: i64) -> Result<Instant, MediaError> {
        // A small playout reserve absorbs uneven MPEG-TS interleaving.
        let reserve = if self.live {
            Duration::from_millis(34)
        } else {
            Duration::ZERO
        };
        let (epoch, first) = *self
            .anchor
            .get_or_insert_with(|| (Instant::now() + reserve, pts));
        let ticks = pts.saturating_sub(first).unsigned_abs();
        let delta = if pts > first {
            Duration::new(
                ticks / 90_000,
                u32::try_from((ticks % 90_000) * 1_000_000_000 / 90_000).unwrap_or_default(),
            )
        } else {
            Duration::ZERO
        };
        let deadline = epoch.checked_add(delta).ok_or(MediaError::SizeOverflow)?;
        if !self.stop.wait_precise(deadline) {
            return Err(MediaError::Disconnected);
        }
        Ok(Instant::now())
    }

    fn present(&mut self, frame: Decoded, duration: Option<i64>) -> Result<(), MediaError> {
        let relative = match &frame {
            Decoded::Video(v) => v.pts.0,
            Decoded::Audio(a) => a.pts.0,
        };
        if relative < 0 || duration.is_some_and(|end| relative >= end) {
            return Ok(());
        }
        let pts = self
            .offset
            .checked_add(relative)
            .ok_or(MediaError::SizeOverflow)?;
        match frame {
            Decoded::Video(mut v) => {
                let Some(seq) = self.video.stamp(pts) else {
                    return Ok(());
                };
                v.pts = Pts90k(pts);
                v.sequence = seq;
                v.capture_instant = self.pace(pts)?;
                if self.live {
                    // Bound catch-up after a late burst. Do not shift the
                    // absolute epoch or drop any source timestamp.
                    if let Some(last) = self.previous_video {
                        if !self.stop.wait_precise(last + Duration::from_millis(4)) {
                            return Err(MediaError::Disconnected);
                        }
                    }
                    v.capture_instant = Instant::now();
                    self.previous_video = Some(v.capture_instant);
                }
                self.sender
                    .set_status(InputStatus::Active { format: v.format });
                if duration.is_some() {
                    self.sender.push_file_video(v);
                } else {
                    self.sender.push_video(v);
                }
            }
            Decoded::Audio(mut a) => {
                if let Some(end) = duration {
                    // The last AAC access unit can contain encoder padding.
                    // Clip at the edit boundary in the 48 kHz sample domain.
                    let samples = (i128::from(end - relative) * 8 + 7) / 15;
                    a.num_samples_per_channel = a
                        .num_samples_per_channel
                        .min(usize::try_from(samples).unwrap_or(usize::MAX));
                    if a.num_samples_per_channel == 0 {
                        return Ok(());
                    }
                }
                let Some(seq) = self.audio.stamp(pts) else {
                    return Ok(());
                };
                a.pts = Pts90k(pts);
                a.sequence = seq;
                a.capture_instant = self.pace(pts)?;
                match self.sender.try_push_audio(a) {
                    Ok(()) | Err(MediaError::QueueFull) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    pub(crate) fn play(
        &mut self,
        decoder: &mut Decoder,
        duration: Option<i64>,
    ) -> Result<(), MediaError> {
        // Leave leases for the latest-frame slot and the consumer. Neither
        // sparse audio nor an incomplete interleave can grow the queues.
        let v_limit = self
            .pools
            .video
            .stats()
            .capacity
            .saturating_sub(2)
            .clamp(1, 4);
        let a_limit = self
            .pools
            .audio
            .stats()
            .capacity
            .saturating_sub(2)
            .clamp(1, 12);
        let mut video = VecDeque::<VideoFrame>::with_capacity(v_limit);
        let mut audio = VecDeque::<AudioFrame>::with_capacity(a_limit);
        let mut eof = false;
        while !self.stop.is_stopped() {
            if !eof
                && video.len() < v_limit
                && audio.len() < a_limit
                && (video.is_empty() || (decoder.has_audio() && audio.is_empty()))
            {
                match decoder.next(&self.pools.video, &self.pools.audio) {
                    Ok(Some(Decoded::Video(frame))) => {
                        self.mode
                            .0
                            .store(if decoder.hardware() { 2 } else { 1 }, Ordering::Release);
                        video.push_back(frame);
                    }
                    Ok(Some(Decoded::Audio(frame))) => audio.push_back(frame),
                    Ok(None) => eof = true,
                    Err(MediaError::PoolExhausted) => continue,
                    Err(error) => return Err(error),
                }
                continue;
            }
            let frame = match (video.front(), audio.front()) {
                (None, None) => break,
                (None, Some(_)) => Decoded::Audio(audio.pop_front().unwrap()),
                (Some(v), Some(a)) if a.pts.0 < v.pts.0 => {
                    Decoded::Audio(audio.pop_front().unwrap())
                }
                _ => Decoded::Video(video.pop_front().unwrap()),
            };
            self.present(frame, duration)?;
        }
        Ok(())
    }
}
