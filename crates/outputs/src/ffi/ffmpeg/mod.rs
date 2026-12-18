//! One muxer and one interrupt deadline per output. The owner is thread-local.
mod avc;
mod io;
mod packet;
#[cfg(test)]
mod tests;

use std::{
    ffi::{c_void, CStr, CString},
    fs::File,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Once,
    },
    time::{Duration, Instant},
};

use crate::rtmp_transport::{Bridge, Endpoint};
use encode::CodecConfig;
use ffmpeg_sys_next as av;
use skmix_config::{RecordingContainer, RtmpOutputConfig};
use skmix_core::{EncodedPacket, MediaError, StreamKind};

use self::io::{Avio, Sink};
use self::packet::{PacketPools, PADDING};

const CLOCK: av::AVRational = av::AVRational {
    num: 1,
    den: 90_000,
};
const WRITE: i32 = av::AVIO_FLAG_WRITE;

fn check(code: i32) -> Result<(), MediaError> {
    if code < 0 {
        // Never translate native errors using an AVFormatContext or a URL.
        return Err(MediaError::Network(format!("mux I/O failed ({code})")));
    }
    Ok(())
}

fn initialize() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: Process-wide configuration, installed before using a URL.
        // Native RTMP diagnostics may otherwise contain the full stream key.
        unsafe {
            av::av_log_set_level(av::AV_LOG_QUIET);
            av::avformat_network_init();
        }
    });
}

struct Deadline {
    cancel: Arc<AtomicBool>,
    epoch: Instant,
    timeout: u64,
    until: AtomicU64,
}

impl Deadline {
    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn arm(&self) {
        self.until
            .store(self.now().saturating_add(self.timeout), Ordering::Release);
    }
}

extern "C" fn interrupt(opaque: *mut c_void) -> i32 {
    // SAFETY: The muxer retains the Arc through avio_closep. The callback
    // only reads immutable fields and atomics, even on a protocol thread.
    let deadline = unsafe { &*opaque.cast::<Deadline>() };
    i32::from(
        deadline.cancel.load(Ordering::Acquire)
            || deadline.now() >= deadline.until.load(Ordering::Acquire),
    )
}

struct Options(*mut av::AVDictionary);

impl Options {
    fn new() -> Self {
        Self(ptr::null_mut())
    }
    fn set(&mut self, key: &CStr, value: &CStr) -> Result<(), MediaError> {
        // SAFETY: Both strings are terminated and copied by the dictionary.
        check(unsafe { av::av_dict_set(&raw mut self.0, key.as_ptr(), value.as_ptr(), 0) })
    }
}

impl Drop for Options {
    fn drop(&mut self) {
        // SAFETY: The dictionary is either null or uniquely owns unused entries.
        unsafe { av::av_dict_free(&raw mut self.0) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Flv,
    Mkv,
    Mp4,
    #[cfg(feature = "srt")]
    Ts,
}

impl Format {
    fn name(self) -> &'static CStr {
        match self {
            Self::Flv => c"flv",
            Self::Mkv => c"matroska",
            Self::Mp4 => c"mp4",
            #[cfg(feature = "srt")]
            Self::Ts => c"mpegts",
        }
    }

    fn options(self) -> Result<Options, MediaError> {
        let mut options = Options::new();
        match self {
            Self::Flv => options.set(c"flvflags", c"no_duration_filesize")?,
            Self::Mkv => {
                // Allow a 1 s GOP plus AAC alignment and reordered PTS.
                // Closing just before its IDR can leave a tiny (<4 KiB)
                // cluster that FFmpeg will not flush on that keyframe.
                options.set(c"cluster_time_limit", c"1100")?;
                options.set(c"cluster_size_limit", c"4194304")?;
            }
            Self::Mp4 => {
                // Edit lists need the first DTS and PTS of *both* streams.
                // Otherwise AAC starts at zero while video retains its CTS
                // offset when B-frames are present. Skip the optional global
                // mfra index so the muxer need not retain per-fragment data.
                options.set(
                    c"movflags",
                    c"+frag_keyframe+empty_moov+delay_moov+default_base_moof+skip_trailer",
                )?;
                // Even if the source misses an IDR, finish the fragment
                // after the longest configured GOP (10 s) plus one second.
                options.set(c"frag_duration", c"11000000")?;
                options.set(c"use_editlist", c"1")?;
            }
            #[cfg(feature = "srt")]
            Self::Ts => {
                options.set(c"mpegts_flags", c"+resend_headers")?;
                options.set(c"mpegts_copyts", c"1")?;
            }
        }
        Ok(options)
    }
}

fn extradata(params: &mut av::AVCodecParameters, data: &[u8]) -> Result<(), MediaError> {
    if data.is_empty() {
        return Err(MediaError::UnsupportedFormat);
    }
    let size = i32::try_from(data.len()).map_err(|_| MediaError::SizeOverflow)?;
    let padded = data.len() + PADDING;
    // SAFETY: A newly allocated parameter record takes ownership of an
    // av_mallocz block with the full native padding after its initialized data.
    unsafe {
        params.extradata = av::av_mallocz(padded).cast();
        if params.extradata.is_null() {
            return Err(MediaError::PoolExhausted);
        }
        ptr::copy_nonoverlapping(data.as_ptr(), params.extradata, data.len());
        params.extradata_size = size;
    }
    Ok(())
}

fn configure(
    ctx: *mut av::AVFormatContext,
    codec: &CodecConfig,
    video_header: Option<&[u8]>,
) -> Result<(), MediaError> {
    // SAFETY: Context is exclusively owned by the worker. New streams and
    // their codec parameters remain owned by ctx, including on early return.
    let stream = unsafe { av::avformat_new_stream(ctx, ptr::null()).as_mut() }
        .ok_or(MediaError::PoolExhausted)?;
    // SAFETY: AVStream owns the parameter record. No native call modifies
    // it until this function completes and both borrows have ended.
    let params = unsafe { stream.codecpar.as_mut() }.ok_or(MediaError::PoolExhausted)?;
    stream.time_base = CLOCK;
    if let Some(header) = video_header {
        stream.avg_frame_rate = av::AVRational {
            num: i32::try_from(codec.fps.fps_num()).unwrap_or(60),
            den: 1,
        };
        stream.r_frame_rate = stream.avg_frame_rate;
        params.codec_type = av::AVMediaType::AVMEDIA_TYPE_VIDEO;
        params.codec_id = av::AVCodecID::AV_CODEC_ID_H264;
        params.format = av::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
        params.width = 1920;
        params.height = 1080;
        params.color_range = av::AVColorRange::AVCOL_RANGE_MPEG;
        params.color_space = av::AVColorSpace::AVCOL_SPC_BT709;
        params.color_primaries = av::AVColorPrimaries::AVCOL_PRI_BT709;
        params.color_trc = av::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        params.bit_rate = i64::from(codec.video_kbps) * 1000;
        extradata(params, header)
    } else {
        params.codec_type = av::AVMediaType::AVMEDIA_TYPE_AUDIO;
        params.codec_id = av::AVCodecID::AV_CODEC_ID_AAC;
        params.format = av::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32;
        params.sample_rate = 48_000;
        params.frame_size = 1024;
        params.bit_rate = i64::from(codec.audio_kbps) * 1000;
        // SAFETY: A new audio parameter record has an empty channel layout.
        unsafe { av::av_channel_layout_default(&raw mut params.ch_layout, 2) };
        extradata(params, &codec.audio_extradata)
    }
}

pub(crate) struct Muxer {
    ctx: *mut av::AVFormatContext,
    packet: *mut av::AVPacket,
    buffers: PacketPools,
    packet_fallbacks: u64,
    largest_fallback: usize,
    deadline: Arc<Deadline>,
    custom: Option<Avio>,
    bridge: Option<Bridge>,
    video: avc::Video,
    active: bool,
    pub(crate) write_us: Option<u64>,
}

impl Muxer {
    fn new(
        format: Format,
        codec: &CodecConfig,
        cancel: Arc<AtomicBool>,
        timeout: u64,
    ) -> Result<Self, MediaError> {
        initialize();
        let deadline = Arc::new(Deadline {
            cancel,
            timeout,
            epoch: Instant::now(),
            until: AtomicU64::new(u64::MAX),
        });
        let mut ctx = ptr::null_mut();
        // SAFETY: The literal muxer name fixes the format without passing
        // credentials into the context URL. Failure returns a null pointer.
        check(unsafe {
            av::avformat_alloc_output_context2(
                &raw mut ctx,
                ptr::null(),
                format.name().as_ptr(),
                ptr::null(),
            )
        })?;
        if ctx.is_null() {
            return Err(MediaError::UnsupportedFormat);
        }
        // SAFETY: The returned allocation is owned by this muxer until Drop.
        let packet = unsafe { av::av_packet_alloc() };
        let mux = Self {
            ctx,
            packet,
            buffers: PacketPools::new(),
            packet_fallbacks: 0,
            largest_fallback: 0,
            deadline,
            custom: None,
            bridge: None,
            video: avc::Video::new(format, &codec.video_extradata),
            active: false,
            write_us: None,
        };
        if packet.is_null() {
            return Err(MediaError::PoolExhausted);
        }
        // SAFETY: AVFormatContext is exclusively owned and not open yet.
        // Its callback target remains stable until after all I/O closes.
        unsafe {
            (*ctx).interrupt_callback = av::AVIOInterruptCB {
                callback: Some(interrupt),
                opaque: Arc::as_ptr(&mux.deadline).cast_mut().cast(),
            };
            (*ctx).flags |= av::AVFMT_FLAG_FLUSH_PACKETS;
            (*ctx).max_interleave_delta = 250_000;
            (*ctx).max_delay = 0;
        }
        configure(ctx, codec, Some(mux.video.initial(&codec.video_extradata)))?;
        configure(ctx, codec, None)?;
        Ok(mux)
    }

    pub(crate) fn rtmp(
        config: &RtmpOutputConfig,
        codec: &CodecConfig,
        cancel: Arc<AtomicBool>,
        trace: &crate::rtmp_trace::Trace,
        rate: Arc<AtomicU32>,
        drain: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let timeout = config.rw_timeout_ms.max(8000);
        let mut mux = Self::new(Format::Flv, codec, cancel, timeout)?;
        let endpoint = Endpoint::parse(&config.url)?;
        trace.opening(timeout);
        let bridge = Bridge::start(
            &endpoint,
            Duration::from_millis(timeout),
            rate,
            codec.audio_kbps,
            trace.clone(),
            drain,
        )?;
        let local = endpoint.local(bridge.port);
        mux.bridge = Some(bridge);
        let url = CString::new(format!(
            "{}/{}",
            local,
            config.stream_key.expose_secret().trim_start_matches('/')
        ))
        .map_err(|_| MediaError::InvalidConfig("invalid RTMP endpoint".into()))?;
        let micros = CString::new(timeout.saturating_mul(1000).to_string())
            .map_err(|_| MediaError::SizeOverflow)?;
        let mut options = Options::new();
        options.set(c"rw_timeout", &micros)?;
        let tc_url = CString::new(endpoint.tc_url())
            .map_err(|_| MediaError::InvalidConfig("invalid RTMP endpoint".into()))?;
        options.set(c"rtmp_tcurl", &tc_url)?;
        options.set(c"send_buffer_size", c"65536")?;
        if let Some(host) = endpoint.verify_host() {
            let host = CString::new(host)
                .map_err(|_| MediaError::InvalidConfig("invalid TLS host".into()))?;
            options.set(c"verifyhost", &host)?;
            options.set(c"tls_verify", c"1")?;
            if let Some(bundle) = std::env::var_os("SKMIX_RTMPS_CA_FILE") {
                let path = bundle
                    .to_str()
                    .and_then(|s| CString::new(s).ok())
                    .ok_or_else(|| MediaError::InvalidConfig("invalid RTMPS CA path".into()))?;
                options.set(c"ca_file", &path)?;
            }
        } else {
            // Consume pending server acknowledgements on each complete tag.
            // Closing with unread loopback data can reset the final sends on
            // Windows, even after the last successful avio_flush.
            options.set(c"rtmp_flush_interval", c"1")?;
        }
        options.set(c"tcp_nodelay", c"1")?;
        options.set(c"protocol_whitelist", c"rtmp,rtmps,tcp,tls")?;
        mux.deadline.arm();
        // SAFETY: Output slot and interrupt callback belong to the same live
        // context. The URL and options are valid throughout the synchronous open.
        check(unsafe {
            av::avio_open2(
                &raw mut (*mux.ctx).pb,
                url.as_ptr(),
                WRITE,
                &raw const (*mux.ctx).interrupt_callback,
                &raw mut options.0,
            )
        })?;
        mux.header(Format::Flv)
    }

    pub(crate) fn file(
        file: File,
        container: RecordingContainer,
        codec: &CodecConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let format = match container {
            RecordingContainer::Mkv => Format::Mkv,
            RecordingContainer::FragmentedMp4 => Format::Mp4,
        };
        Self::new(format, codec, cancel, u64::MAX)?.attach(Sink::File(file), format)
    }

    #[cfg(feature = "srt")]
    pub(crate) fn srt(
        config: &skmix_config::SrtOutputConfig,
        codec: &CodecConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let socket = crate::ffi::srt::SrtSocket::connect(config, &cancel)?;
        Self::new(Format::Ts, codec, cancel, 1_000)?.attach(Sink::Srt(socket), Format::Ts)
    }

    fn attach(mut self, sink: Sink, format: Format) -> Result<Self, MediaError> {
        let io = Avio::new(sink)?;
        // SAFETY: Custom AVIO remains attached until format teardown, after
        // which its own guard frees the buffer, context and Rust sink.
        unsafe {
            (*self.ctx).flags |= av::AVFMT_FLAG_CUSTOM_IO;
            (*self.ctx).pb = io.ctx;
        }
        self.custom = Some(io);
        self.header(format)
    }

    fn header(mut self, format: Format) -> Result<Self, MediaError> {
        let mut options = format.options()?;
        self.deadline.arm();
        // SAFETY: Streams, extradata, I/O and callback are fully initialized.
        check(unsafe { av::avformat_write_header(self.ctx, &raw mut options.0) })?;
        self.active = true;
        self.flush()?;
        Ok(self)
    }

    fn flush(&self) -> Result<(), MediaError> {
        // SAFETY: Only called while the muxer's pb is connected.
        unsafe {
            av::avio_flush((*self.ctx).pb);
            check((*(*self.ctx).pb).error)
        }
    }

    pub(crate) fn write(&mut self, packet: &EncodedPacket, origin: i64) -> Result<(), MediaError> {
        self.write_us = None;
        if packet.data.is_empty() || packet.pts < packet.dts || packet.duration_90k < 0 {
            return Err(MediaError::UnsupportedFormat);
        }
        let pts = packet
            .pts
            .0
            .checked_sub(origin)
            .ok_or(MediaError::SizeOverflow)?;
        let dts = packet
            .dts
            .0
            .checked_sub(origin)
            .ok_or(MediaError::SizeOverflow)?;
        let index = usize::from(packet.kind == StreamKind::AudioAac);
        let (framing, header) = self.video.prepare(packet)?;
        let len = framing.size(&packet.data)?;
        let size = i32::try_from(len).map_err(|_| MediaError::SizeOverflow)?;
        if size >= i32::MAX - av::AV_INPUT_BUFFER_PADDING_SIZE {
            return Err(MediaError::SizeOverflow);
        }
        self.deadline.arm();
        // SAFETY: Both streams exist. A successful pool checkout transfers
        // one reference to the empty packet. Both allocation paths provide
        // writable native storage for the payload plus 64 padding bytes.
        // Clear the padding after every copy, including reuse of a longer
        // packet. The interleaver consumes the reference on success or error.
        unsafe {
            av::av_packet_unref(self.packet);
            let buf = self.buffers.take(len);
            if buf.is_null() {
                self.packet_fallbacks = self.packet_fallbacks.saturating_add(1);
                self.largest_fallback = self.largest_fallback.max(len);
                check(av::av_new_packet(self.packet, size))?;
            } else {
                (*self.packet).buf = buf;
                (*self.packet).data = (*buf).data;
                (*self.packet).size = size;
            }
            let out = &mut *self.packet;
            // Each part is a slice of the shared Rust packet or an on-stack
            // prefix, disjoint from the exclusively owned native output.
            let mut offset = 0_usize;
            framing.parts(&packet.data, |part| {
                if part.len() > len - offset {
                    return Err(MediaError::SizeOverflow);
                }
                ptr::copy_nonoverlapping(part.as_ptr(), out.data.add(offset), part.len());
                offset += part.len();
                Ok(())
            })?;
            if offset != len {
                return Err(MediaError::UnsupportedFormat);
            }
            ptr::write_bytes(out.data.add(len), 0, PADDING);
            out.stream_index = i32::from(index != 0);
            out.pts = pts;
            out.dts = dts;
            out.duration = packet.duration_90k;
            if packet.is_keyframe || index == 1 {
                out.flags |= av::AV_PKT_FLAG_KEY;
            }
            if let Some(header) = header {
                packet::set_header(out, header)?;
            }
            let base = (**(*self.ctx).streams.add(index)).time_base;
            av::av_packet_rescale_ts(self.packet, CLOCK, base);
            let started = self.custom.is_none().then(Instant::now);
            let result = av::av_interleaved_write_frame(self.ctx, self.packet);
            self.write_us =
                started.map(|t| u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX));
            check(result)?;
            check((*(*self.ctx).pb).error)
        }
    }

    pub(crate) fn srt_stats(&mut self) -> Option<crate::worker::SrtSample> {
        match self.custom.as_mut().map(Avio::sink) {
            #[cfg(feature = "srt")]
            Some(Sink::Srt(socket)) => socket.sample(),
            None | Some(Sink::File(_)) => None,
        }
    }

    pub(crate) fn finish(&mut self) -> Result<(), MediaError> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        self.deadline.arm();
        // SAFETY: Exactly one trailer follows a successful header and drains
        // the interleaver before closing the AVIO context.
        let written = check(unsafe { av::av_write_trailer(self.ctx) }).and_then(|()| self.flush());
        if let Some(bridge) = self.bridge.take() {
            if written.is_ok() {
                bridge.begin_close();
            }
            // SAFETY: RTMP uses protocol AVIO. Close exactly once after the
            // trailer, nulling pb before Drop and signalling EOF to the relay.
            let closed = check(unsafe { av::avio_closep(&raw mut (*self.ctx).pb) });
            written?;
            closed?;
            return bridge.finish();
        }
        written?;
        match self.custom.as_mut().map(Avio::sink) {
            Some(Sink::File(file)) => file.sync_data().map_err(Into::into),
            _ => Ok(()),
        }
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        if self.deadline.cancel.load(Ordering::Acquire) {
            if let Some(bridge) = &self.bridge {
                bridge.abort();
            }
        }
        let _ = self.finish();
        tracing::info!(
            fallbacks = self.packet_fallbacks,
            max_bytes = self.largest_fallback,
            "Mux packet pool"
        );
        // SAFETY: Only protocol AVIO is owned by avio_closep. The custom
        // guard and interrupt state outlive the format context. Packet and
        // all stream data have one owner and are released on every path.
        unsafe {
            if self.custom.is_none() && !(*self.ctx).pb.is_null() {
                av::avio_closep(&raw mut (*self.ctx).pb);
            }
            av::av_packet_free(&raw mut self.packet);
            av::avformat_free_context(self.ctx);
        }
    }
}
