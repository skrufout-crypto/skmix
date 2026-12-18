//! The only owner of the source routing table and pending readbacks.
use std::{
    io::ErrorKind,
    path::Path,
    time::{Duration, Instant},
};

use skmix_config::{DitherMode, EncodeConfig, ProjectConfig, StreamFpsMode};
use skmix_core::{
    ChannelId, ClockTick, ColorMatrix, ColorRange, FramePool, FrameRate, InputMetrics,
    InputReceiver, InputStatus, MediaError, MixerMetrics, PixelFormat, Pts90k, TelemetrySnapshot,
    VideoFormat, VideoFrame, BUFFER_ALIGNMENT,
};

use crate::{cpu::CpuBackend, ProgramFrame, ProgramPools, RenderJob, HEIGHT, SLATE, WIDTH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendChoice {
    #[default]
    Auto,
    Cpu,
    /// Fail if hardware probing fails, rather than measuring the fallback by accident.
    Gpu,
}

enum Backend {
    Cpu(Box<CpuBackend>),
    #[cfg(feature = "gpu")]
    Gpu(Box<crate::gpu::GpuBackend>),
}

impl Backend {
    fn open(choice: BackendChoice) -> Result<Self, MediaError> {
        #[cfg(feature = "gpu")]
        if choice != BackendChoice::Cpu {
            match crate::gpu::GpuBackend::new() {
                Ok(gpu) => return Ok(Self::Gpu(Box::new(gpu))),
                Err(err) if choice == BackendChoice::Auto => {
                    tracing::warn!(%err, "GPU unavailable, using CPU mixer");
                }
                Err(err) => return Err(err),
            }
        }
        #[cfg(not(feature = "gpu"))]
        if choice == BackendChoice::Gpu {
            return Err(MediaError::DeviceUnavailable);
        }
        Ok(Self::Cpu(Box::new(CpuBackend::new()?)))
    }

    fn upload(&mut self, slot: usize, frame: &VideoFrame) -> Result<(), MediaError> {
        match self {
            Self::Cpu(cpu) => cpu.upload(slot, frame),
            #[cfg(feature = "gpu")]
            Self::Gpu(gpu) => gpu.upload(slot, frame),
        }
    }
}

fn slate_png(path: &Path) -> Result<Option<image::RgbaImage>, MediaError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let reader =
        image::ImageReader::with_format(std::io::BufReader::new(file), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(4320);
    let mut reader = reader;
    reader.limits(limits);
    let mut image = reader
        .decode()
        .map_err(|e| MediaError::InvalidConfig(format!("slate PNG: {e}")))?
        .into_rgba8();
    // A PNG slate has no compositing layer underneath except black.
    for p in image.pixels_mut() {
        let alpha = u16::from(p.0[3]);
        for v in &mut p.0[..3] {
            *v = u8::try_from((u16::from(*v) * alpha + 127) / 255).unwrap_or_default();
        }
        p.0[3] = 255;
    }
    Ok(Some(image))
}

fn slate(config: &ProjectConfig) -> Result<VideoFrame, MediaError> {
    let png = config
        .slate_image_path
        .as_deref()
        .map(slate_png)
        .transpose()?
        .flatten();
    let (width, height) = png
        .as_ref()
        .map_or((WIDTH, HEIGHT), image::RgbaImage::dimensions);
    let format = VideoFormat {
        width,
        height,
        pixel_format: PixelFormat::Rgba8,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Full,
        source_fps: None,
    };
    let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
    let mut buffer = FramePool::new("slate", 1, layout.total_bytes)
        .try_acquire()
        .ok_or(MediaError::PoolExhausted)?;
    if let Some(image) = png {
        let packed = width as usize * 4;
        for (src, dst) in image
            .as_raw()
            .chunks_exact(packed)
            .zip(buffer.as_mut_slice().chunks_exact_mut(layout.strides[0]))
        {
            dst[..packed].copy_from_slice(src);
        }
    } else {
        for p in buffer.as_mut_slice().chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
    VideoFrame::new(
        buffer.into_shared(),
        format,
        BUFFER_ALIGNMENT,
        Pts90k(0),
        Instant::now(),
        0,
    )
}

/// Fixed-size window. Exact nearest-rank p99, including the first 119 samples.
pub(super) struct Window {
    samples: [u64; 120],
    n: usize,
}

impl Window {
    pub(super) const fn new() -> Self {
        Self {
            samples: [0; 120],
            n: 0,
        }
    }

    pub(super) fn insert(&mut self, value: u64) -> u64 {
        self.samples[self.n % 120] = value;
        self.n += 1;
        let len = self.n.min(120);
        let mut scratch = self.samples;
        *scratch[..len]
            .select_nth_unstable((99 * len).div_ceil(100) - 1)
            .1
    }
}

#[derive(Default)]
struct Lane {
    cached: Option<(u64, VideoFormat)>,
    last_frame: Option<Instant>,
    interval_start: Option<Instant>,
    interval_count: u32,
    fps: f64,
}

impl Lane {
    fn receive(&mut self, frame: &VideoFrame, now: Instant) {
        self.cached = Some((frame.sequence, frame.format));
        self.last_frame = Some(frame.capture_instant);
        let start = *self.interval_start.get_or_insert(now);
        self.interval_count += 1;
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_secs(1) {
            self.fps = f64::from(self.interval_count.saturating_sub(1)) / elapsed.as_secs_f64();
            self.interval_start = Some(now);
            self.interval_count = 1;
        }
    }
}

pub struct MixerEngine {
    backend: Backend,
    pools: ProgramPools,
    fps: FrameRate,
    timeout: Duration,
    lanes: [Lane; 4],
    program: ChannelId,
    uyvy: bool,
    metrics: MixerMetrics,
    inputs: [(InputStatus, InputMetrics); 4],
    gpu_time: Window,
    pending: usize,
    last_job: Option<RenderJob>,
}

impl MixerEngine {
    /// Decode and upload the fallback exactly once, before starting the clock.
    ///
    /// # Errors
    /// Invalid project dimensions, malformed slate or unavailable forced backend.
    pub fn new(
        project: &ProjectConfig,
        choice: BackendChoice,
        pools: ProgramPools,
        uyvy: bool,
    ) -> Result<Self, MediaError> {
        if project.width != WIDTH || project.height != HEIGHT || project.signal_lost_timeout_ms == 0
        {
            return Err(MediaError::InvalidConfig(
                "mixer requires 1920x1080 and a nonzero timeout".into(),
            ));
        }
        let slate = slate(project)?;
        let mut backend = Backend::open(choice)?;
        backend.upload(SLATE, &slate)?;
        Ok(Self {
            backend,
            pools,
            fps: project.fps,
            timeout: Duration::from_millis(project.signal_lost_timeout_ms),
            lanes: std::array::from_fn(|_| Lane::default()),
            program: ChannelId::ALL[0],
            uyvy,
            metrics: MixerMetrics {
                slates: [true; 4],
                ..MixerMetrics::default()
            },
            inputs: ChannelId::ALL.map(|_| (InputStatus::Idle, InputMetrics::default())),
            pending: 0,
            gpu_time: Window::new(),
            last_job: None,
        })
    }

    /// Configure stream timing while retaining the legacy ordered quantizer
    /// on both lanes. The application uses [`Self::with_encode`] instead.
    ///
    /// # Errors
    /// Rejects an invalid project rate, changes after startup, or unavailable
    /// GPU blending. Never silently substitute decimation for blending.
    pub fn with_stream_fps_mode(self, mode: StreamFpsMode) -> Result<Self, MediaError> {
        self.configure_video(mode, [DitherMode::StaticOrdered; 2])
    }

    /// Apply cadence and both GPU quantizers before the first submission.
    /// The CPU fallback keeps its existing color conversion.
    ///
    /// # Errors
    /// Rejects invalid timing, changes after startup or unavailable GPU blending.
    pub fn with_encode(self, config: &EncodeConfig) -> Result<Self, MediaError> {
        self.configure_video(
            config.stream_fps_mode,
            [config.stream_dither, config.record_dither],
        )
    }

    fn configure_video(
        mut self,
        mode: StreamFpsMode,
        dither: [DitherMode; 2],
    ) -> Result<Self, MediaError> {
        if self.last_job.is_some() || self.pending != 0 {
            return Err(MediaError::InvalidConfig(
                "configure stream cadence before rendering".into(),
            ));
        }
        if !mode.supports(self.fps) {
            return Err(MediaError::InvalidConfig(
                "half-rate streaming requires a 50p or 60p project".into(),
            ));
        }
        let blend = mode == StreamFpsMode::HalfRateBlend;
        match &mut self.backend {
            Backend::Cpu(_) if blend => {
                return Err(MediaError::InvalidConfig(
                    "HalfRateBlend requires the GPU mixer, use HalfRateDecimate on CPU".into(),
                ));
            }
            Backend::Cpu(_) => {
                let _ = dither;
            }
            #[cfg(feature = "gpu")]
            Backend::Gpu(gpu) => gpu.set_stream(mode, dither, &self.pools)?,
        }
        Ok(self)
    }

    pub fn cut(&mut self, channel: ChannelId) {
        self.program = channel;
    }
    #[must_use]
    pub fn program(&self) -> ChannelId {
        self.program
    }
    pub fn set_uyvy(&mut self, enabled: bool) {
        self.uyvy = enabled;
    }
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending
    }
    #[must_use]
    pub fn metrics(&self) -> MixerMetrics {
        self.metrics
    }
    #[must_use]
    pub fn fps(&self) -> FrameRate {
        self.fps
    }

    /// Handles for surface configuration before starting the clock. The
    /// textures contain valid program pixels only after the first submission.
    #[cfg(feature = "gpu")]
    #[must_use]
    pub fn initial_views(&self) -> Option<crate::gpu::GpuViews> {
        let Backend::Gpu(gpu) = &self.backend else {
            return None;
        };
        Some(gpu.views(RenderJob {
            program: self.program,
            slates: self.metrics.slates,
            fps: self.fps,
            instant: Instant::now(),
            pts: Pts90k(0),
            sequence: 0,
            uyvy: self.uyvy,
        }))
    }

    #[cfg(feature = "gpu")]
    #[must_use]
    pub fn views(&self) -> Option<crate::gpu::GpuViews> {
        let Backend::Gpu(gpu) = &self.backend else {
            return None;
        };
        Some(gpu.views(RenderJob {
            program: self.program,
            slates: self.metrics.slates,
            ..self.last_job?
        }))
    }

    /// Return the selected surface at command acceptance. Suppress stale
    /// content even when the previous submission is still being retired.
    #[cfg(feature = "gpu")]
    pub(super) fn routed(
        &self,
        inputs: &[InputReceiver; 4],
        now: Instant,
    ) -> Option<crate::gpu::GpuViews> {
        let Backend::Gpu(gpu) = &self.backend else {
            return None;
        };
        let slates = std::array::from_fn(|i| {
            self.metrics.slates[i]
                || !matches!(inputs[i].status(), InputStatus::Active { .. })
                || self.lanes[i]
                    .last_frame
                    .is_none_or(|t| now.saturating_duration_since(t) > self.timeout)
        });
        Some(gpu.views(RenderJob {
            program: self.program,
            slates,
            ..self.last_job?
        }))
    }

    pub(super) fn reset_input(&mut self, channel: ChannelId) {
        let i = channel.index();
        self.lanes[i] = Lane::default();
        self.metrics.slates[i] = true;
        self.inputs[i] = (InputStatus::Idle, InputMetrics::default());
    }

    fn update(
        &mut self,
        i: usize,
        rx: &InputReceiver,
        now: Instant,
        available: bool,
    ) -> Result<(), MediaError> {
        let lane = &mut self.lanes[i];
        let (frame, slot, contended) = if available {
            rx.video.take_measured()
        } else {
            (None, rx.video.stats(), false)
        };
        self.metrics.slot_contention[i] += u64::from(contended);
        let status = rx.status();
        let may_display = matches!(status, InputStatus::Active { .. });
        if !may_display {
            lane.cached = None;
            lane.last_frame = None;
        } else if let Some(frame) = frame {
            let duplicate = lane.cached == Some((frame.sequence, frame.format));
            if duplicate {
                self.metrics.repeats[i] += 1;
            } else {
                if let Some((seq, _)) = lane.cached {
                    self.metrics.input_gaps[i] +=
                        frame.sequence.saturating_sub(seq.saturating_add(1));
                }
                self.backend.upload(i, &frame)?;
                self.metrics.uploads[i] += 1;
            }
            lane.receive(&frame, now);
        } else if !self.metrics.slates[i] {
            self.metrics.repeats[i] += 1;
        }
        let expired = lane
            .last_frame
            .is_none_or(|t| now.saturating_duration_since(t) > self.timeout);
        if expired {
            *lane = Lane::default();
        }
        self.metrics.slates[i] = !may_display || expired;
        let reconnects = self.inputs[i].1.reconnects
            + u64::from(
                matches!(status, InputStatus::Reconnecting { .. }) && status != self.inputs[i].0,
            );
        // A stalled producer can still advertise Active. Report the same loss
        // that is already driving the slate and the per-source audio ramp.
        let visible_status = if may_display && expired {
            InputStatus::SignalLost
        } else {
            status
        };
        self.inputs[i] = (
            visible_status,
            InputMetrics {
                fps: lane.fps,
                video: slot,
                audio_drops: rx.audio_drops(),
                reconnects,
            },
        );
        Ok(())
    }

    /// Take at most one frame per lane and enqueue one Program conversion.
    /// Call poll before rendering to retire older submissions.
    ///
    /// # Errors
    /// An invalid input layout or device failure terminates the operation.
    /// A temporarily saturated readback ring counts as a drop, never a wait.
    pub fn render(
        &mut self,
        tick: ClockTick,
        inputs: &[InputReceiver; 4],
    ) -> Result<Option<RenderJob>, MediaError> {
        self.render_for(tick, inputs, [true; 2])
    }

    // Touch all transfer pages, actual source layouts and shaders before creating
    // the master grid. No packets or audio frames are sent to consumers here.
    pub(super) fn prime(
        &mut self,
        inputs: &[InputReceiver; 4],
        lanes: [bool; 2],
    ) -> Result<(), MediaError> {
        let start = Instant::now();
        for index in 0_u32..6 {
            let time = Instant::now();
            let tick = ClockTick {
                frame_index: u64::from(index),
                pts: Pts90k(i64::from(index) * self.fps.pts_increment_90khz()),
                scheduled_instant: time,
                target_instant: time,
                actual_instant: time,
                lateness_us: 0,
                missed_ticks: 0,
            };
            self.render_for(tick, inputs, lanes)?
                .ok_or(MediaError::QueueFull)?;
            while self.pending != 0 {
                drop(self.poll()?);
                if start.elapsed() > Duration::from_secs(8) {
                    return Err(MediaError::Fatal("mixer initialization timed out".into()));
                }
                if self.pending != 0 {
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
            if index < 5 {
                std::thread::sleep(Duration::from_nanos(self.fps.frame_duration_ns()));
            }
        }
        let slates = self.metrics.slates;
        self.metrics = MixerMetrics {
            slates,
            ..MixerMetrics::default()
        };
        self.gpu_time = Window::new();
        self.last_job = None;
        Ok(())
    }

    pub(super) fn render_for(
        &mut self,
        tick: ClockTick,
        inputs: &[InputReceiver; 4],
        lanes: [bool; 2],
    ) -> Result<Option<RenderJob>, MediaError> {
        let nv12 = lanes.contains(&true);
        let capacity = match &mut self.backend {
            Backend::Cpu(_) => 1,
            #[cfg(feature = "gpu")]
            Backend::Gpu(gpu) => gpu.capacity(nv12 || self.uyvy),
        };
        let available = self.pending < capacity;
        for (i, input) in inputs.iter().enumerate() {
            self.update(i, input, tick.actual_instant, available)?;
        }
        if !available {
            self.metrics.program_drops += 1;
            return Ok(None);
        }
        let job = RenderJob {
            sequence: tick.frame_index,
            pts: tick.pts,
            instant: tick.target_instant,
            program: self.program,
            slates: self.metrics.slates,
            uyvy: self.uyvy,
            fps: self.fps,
        };
        let result = match &mut self.backend {
            Backend::Cpu(cpu) => {
                if !nv12 && !job.uyvy {
                    return Err(MediaError::UnsupportedFormat);
                }
                cpu.submit(job)
            }
            #[cfg(feature = "gpu")]
            Backend::Gpu(gpu) => {
                let readback = nv12 || job.uyvy;
                let submitted = gpu.submit_for(job, readback, lanes);
                if submitted.is_ok() && readback {
                    // UYVY is the second plane in the combined packed buffer.
                    self.metrics.nv12_readbacks += 1;
                    self.metrics.uyvy_readbacks += u64::from(job.uyvy);
                }
                submitted
            }
        };
        match result {
            Ok(()) => {
                self.pending += 1;
                self.last_job = Some(job);
                Ok(Some(job))
            }
            Err(MediaError::QueueFull) => {
                self.metrics.program_drops += 1;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Never issues a blocking GPU wait. One call retires at most one frame.
    ///
    /// # Errors
    /// Propagates readback errors. An exhausted pool drops that submission.
    pub fn poll(&mut self) -> Result<Option<ProgramFrame>, MediaError> {
        if self.pending == 0 {
            return Ok(None);
        }
        let result = match &mut self.backend {
            Backend::Cpu(cpu) => cpu.poll(&self.pools),
            #[cfg(feature = "gpu")]
            Backend::Gpu(gpu) => {
                let frame = gpu.poll(&self.pools);
                if matches!(frame, Ok(None)) {
                    // A views-only submission can retire without a host frame.
                    self.pending = gpu.pending();
                }
                frame
            }
        };
        match result {
            Ok(Some(frame)) => {
                self.pending -= 1;
                self.metrics.gpu_ns = frame.gpu_ns;
                if let Some(ns) = frame.gpu_ns {
                    self.metrics.gpu_p99_ns = Some(self.gpu_time.insert(ns));
                }
                Ok(Some(frame))
            }
            Err(MediaError::PoolExhausted) => {
                self.pending -= 1;
                self.metrics.program_drops += 1;
                Ok(None)
            }
            Err(error) => {
                self.pending -= 1;
                self.metrics.program_drops += 1;
                Err(error)
            }
            Ok(None) => Ok(None),
        }
    }

    pub fn snapshot(&self, out: &mut TelemetrySnapshot) {
        out.program = self.program;
        out.inputs.clone_from(&self.inputs);
        out.mixer = self.metrics;
        out.pools.program_nv12 = self.pools.nv12.stats();
        out.pools.program_uyvy = self.pools.uyvy.stats();
    }
}
