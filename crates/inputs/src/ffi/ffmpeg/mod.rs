//! Private adapter. Native contexts, packets and frame references never leave
//! this module. Raw-pointer owners cannot move to another worker thread.
#![forbid(unsafe_op_in_unsafe_fn)]

mod audio;
mod codec;
mod demux;
mod loop_boundary;
#[cfg(feature = "capture")]
mod mjpeg;
mod video;
#[cfg(feature = "capture")]
pub(crate) use mjpeg::MjpegDecoder;

use std::{
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

use ffmpeg_sys_next as av;
use skmix_core::{AudioFrame, FramePool, MediaError, Pts90k, VideoFrame};

use self::{audio::Audio, codec::Codec, demux::Demux};
pub(crate) use codec::DecodeDevice;
pub use codec::DecodeSession;

type Time = av::AVRational;
const TICKS: Time = Time {
    num: 1,
    den: 90_000,
};

fn rescale(value: i64, from: Time, to: Time) -> i64 {
    // SAFETY: Pure integer calculation. All source and target time bases
    // are positive rationals, verified at stream selection or constant.
    unsafe { av::av_rescale_q(value, from, to) }
}

fn check(code: i32, operation: &str) -> Result<(), MediaError> {
    if code < 0 {
        Err(MediaError::Fatal(format!(
            "FFmpeg {operation} failed ({code})"
        )))
    } else {
        Ok(())
    }
}

struct Packet(*mut av::AVPacket);

impl Packet {
    fn new() -> Result<Self, MediaError> {
        // SAFETY: The returned packet is exclusively owned by this wrapper.
        let packet = unsafe { av::av_packet_alloc() };
        if packet.is_null() {
            return Err(MediaError::Fatal("could not allocate packet".into()));
        }
        Ok(Self(packet))
    }

    fn data(&self) -> &av::AVPacket {
        // SAFETY: Packet is live, filled by read_frame and not being mutated.
        unsafe { &*self.0 }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: Packet holds the sole object pointer and any payload ref.
        unsafe { av::av_packet_free(&raw mut self.0) };
    }
}

struct Frame(*mut av::AVFrame);

impl Frame {
    fn new() -> Result<Self, MediaError> {
        // SAFETY: The returned frame is exclusively owned by this wrapper.
        let frame = unsafe { av::av_frame_alloc() };
        if frame.is_null() {
            return Err(MediaError::Fatal("could not allocate frame".into()));
        }
        Ok(Self(frame))
    }

    fn data(&self) -> &av::AVFrame {
        // SAFETY: This borrow cannot overlap a new receive, unref or drop.
        unsafe { &*self.0 }
    }

    fn pts(&self, base: Time, origin: &mut Option<i64>) -> Option<i64> {
        let data = self.data();
        let pts = [data.best_effort_timestamp, data.pts]
            .into_iter()
            .find(|&v| v != av::AV_NOPTS_VALUE)?;
        let absolute = rescale(pts, base, TICKS);
        Some(absolute.saturating_sub(*origin.get_or_insert(absolute)))
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: Frame owns this allocation and any current native references.
        unsafe { av::av_frame_free(&raw mut self.0) };
    }
}

pub(crate) enum Decoded {
    Video(VideoFrame),
    Audio(AudioFrame),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Read,
    Video,
    Audio,
    PrimeVideo,
    TailVideo,
    DrainVideo,
    DrainAudio,
    DrainResampler,
    Finished,
}

pub(crate) struct Decoder {
    // Field order releases frames before their contexts and demuxer.
    frame: Frame,
    staging: codec::Download,
    packet: Packet,
    resampler: Audio,
    video: Codec,
    audio: Option<Codec>,
    demux: Demux,
    phase: Phase,
    origin: Option<i64>,
    sequence: u64,
    reported_hw: Option<bool>,
    boundary: loop_boundary::LoopBoundary,
}

impl Decoder {
    pub(crate) fn open(
        url: &str,
        is_mp4: bool,
        hw_decode: bool,
        timeout: Duration,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let demux = Demux::open(url, is_mp4, timeout, stop)?;
        Self::from_demux(
            demux,
            is_mp4,
            hw_decode.then(DecodeDevice::default).as_mut(),
        )
    }

    #[cfg(feature = "srt")]
    pub(crate) fn open_srt(
        socket: crate::ffi::srt::SrtSocket,
        device: Option<&mut DecodeDevice>,
        stop: Arc<AtomicBool>,
        stats: Arc<std::sync::Mutex<crate::ffi::srt::SrtStats>>,
    ) -> Result<Self, MediaError> {
        let avio = crate::ffi::srt::Avio::new(socket, Arc::clone(&stop), stats)?;
        let demux = Demux::open_srt(avio, stop)?;
        Self::from_demux(demux, false, device)
    }

    fn from_demux(
        demux: Demux,
        is_mp4: bool,
        device: Option<&mut DecodeDevice>,
    ) -> Result<Self, MediaError> {
        let stream = demux
            .stream(av::AVMediaType::AVMEDIA_TYPE_VIDEO)
            .ok_or(if is_mp4 {
                MediaError::UnsupportedFormat
            } else {
                MediaError::SignalLost
            })?;
        let video = if let Some(device) = device {
            Codec::open(stream, Some(device), is_mp4).or_else(|_| {
                tracing::warn!("hardware H.264 initialization failed, falling back to software");
                Codec::open(stream, None, false)
            })?
        } else {
            Codec::open(stream, None, false)?
        };
        let audio = demux
            .stream(av::AVMediaType::AVMEDIA_TYPE_AUDIO)
            .map(|stream| Codec::open(stream, None, false))
            .transpose()?;
        Ok(Self {
            frame: Frame::new()?,
            staging: codec::Download::new()?,
            packet: Packet::new()?,
            resampler: Audio::default(),
            boundary: loop_boundary::LoopBoundary::new(cfg!(windows) && is_mp4 && video.gpu),
            video,
            audio,
            origin: demux.origin(),
            demux,
            phase: Phase::Read,
            sequence: 0,
            reported_hw: None,
        })
    }

    pub(crate) fn duration_90k(&self) -> Option<i64> {
        self.demux.duration()
    }

    pub(crate) fn hardware(&self) -> bool {
        self.reported_hw.unwrap_or(self.video.gpu)
    }

    pub(crate) fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub(crate) fn rewind(&mut self) -> Result<(), MediaError> {
        self.demux.rewind(self.video.index, self.video.base)?;
        if !self.boundary.restart(self.sequence) {
            self.video.flush();
        }
        if let Some(audio) = &mut self.audio {
            audio.flush();
        }
        self.resampler = Audio::default();
        self.phase = Phase::Read;
        self.origin = self.demux.origin();
        self.sequence = 0;
        Ok(())
    }

    fn feed(&mut self) -> Result<(), MediaError> {
        if !self.demux.read(&mut self.packet)? {
            self.finish_video()?;
            if let Some(audio) = &mut self.audio {
                audio.send(None)?;
            }
        } else if self.packet.data().stream_index == self.video.index {
            if !self.boundary.video_packet(self.packet.data())? {
                return Ok(());
            }
            self.video.send(Some(&self.packet))?;
            self.phase = Phase::Video;
        } else if let Some(audio) = &mut self.audio {
            if self.packet.data().stream_index == audio.index {
                audio.send(Some(&self.packet))?;
                self.phase = Phase::Audio;
            }
        }
        Ok(())
    }

    fn video_frame(&mut self, pool: &FramePool) -> Result<Decoded, MediaError> {
        let hardware = codec::hardware(&self.frame);
        if self.reported_hw != Some(hardware) {
            if !hardware && self.video.gpu {
                tracing::warn!("GPU format unavailable, using software H.264");
                self.video.gpu = false;
                self.boundary.eligible = false;
            }
            let backend = if hardware {
                if cfg!(windows) {
                    "D3D11VA"
                } else {
                    "VA-API"
                }
            } else {
                "software"
            };
            tracing::info!(backend, "decoded H.264 frame");
            self.reported_hw = Some(hardware);
        }
        let pts = if let Some(pts) = self.frame.pts(self.video.base, &mut self.origin) {
            pts
        } else {
            // Raw Annex B has no container timestamps. Ignore the demuxer's
            // generic 25p guess when H.264 VUI carries the actual frame rate.
            self.video.use_bitstream_rate();
            let rate = self.video.rate;
            let index = i64::try_from(self.sequence).map_err(|_| MediaError::SizeOverflow)?;
            rescale(
                index,
                Time {
                    num: rate.den,
                    den: rate.num,
                },
                TICKS,
            )
        };
        let sequence = self.sequence;
        self.sequence += 1;
        let result = video::convert(
            &self.video,
            &self.frame,
            &mut self.staging,
            pool,
            Pts90k(pts),
            sequence,
        )?;
        Ok(Decoded::Video(result))
    }

    pub(crate) fn next(
        &mut self,
        video_pool: &FramePool,
        audio_pool: &FramePool,
    ) -> Result<Option<Decoded>, MediaError> {
        // Each send is followed by receive calls until EAGAIN. EOF drains
        // both codecs (including delayed B frames) and then libswresample.
        loop {
            if self.demux.stopped() {
                return Err(MediaError::Disconnected);
            }
            match self.phase {
                Phase::Read => self.feed()?,
                Phase::PrimeVideo => self.prime_video()?,
                Phase::TailVideo => {
                    if self.video.receive(&mut self.frame)? {
                        if self.boundary.discard_extra(self.sequence) {
                            self.phase = Phase::DrainAudio;
                            continue;
                        }
                        return self.video_frame(video_pool).map(Some);
                    }
                    self.phase = Phase::PrimeVideo;
                }
                Phase::Video | Phase::DrainVideo => {
                    if self.video.receive(&mut self.frame)? {
                        if self.boundary.discard_extra(self.sequence) {
                            self.phase = Phase::DrainAudio;
                            continue;
                        }
                        return self.video_frame(video_pool).map(Some);
                    }
                    self.phase = if self.phase == Phase::Video {
                        Phase::Read
                    } else {
                        Phase::DrainAudio
                    };
                }
                Phase::Audio | Phase::DrainAudio => {
                    let Some(audio) = &mut self.audio else {
                        self.phase = Phase::Finished;
                        continue;
                    };
                    if !self.resampler.pending() {
                        if !audio.receive(&mut self.frame)? {
                            self.phase = if self.phase == Phase::Audio {
                                Phase::Read
                            } else {
                                Phase::DrainResampler
                            };
                            continue;
                        }
                        let pts = self.frame.pts(audio.base, &mut self.origin).unwrap_or(0);
                        self.resampler
                            .prepare(&mut self.frame, audio.sample_format(), pts)?;
                    }
                    if let Some(frame) = self.resampler.convert(Some(&self.frame), audio_pool)? {
                        return Ok(Some(Decoded::Audio(frame)));
                    }
                }
                Phase::DrainResampler => {
                    if let Some(frame) = self.resampler.convert(None, audio_pool)? {
                        return Ok(Some(Decoded::Audio(frame)));
                    }
                    self.phase = Phase::Finished;
                }
                Phase::Finished => return Ok(None),
            }
        }
    }
}
