//! End-to-end quality checks. CPU charts run in the default suite. Use
//! `--release --test color_quality -- --include-ignored --nocapture` for
//! the complete matrix and set `SKMIX_TEST_GPU=1` on a GPU host.
#![forbid(unsafe_code)]

#[path = "color_quality/pattern.rs"]
mod pattern;
#[path = "color_quality/reference.rs"]
mod reference;

use mixer::{cpu::CpuBackend, ProgramFrame, ProgramPools, RenderJob, HEIGHT, WIDTH};
use pattern::{format, source, Pattern};
use skmix_core::{ChannelId, ColorMatrix, ColorRange, FrameRate, PixelFormat, Pts90k, VideoFrame};
use std::time::Instant;

enum Renderer {
    Cpu(Box<CpuBackend>),
    #[cfg(feature = "gpu")]
    Gpu(Box<mixer::gpu::GpuBackend>),
}

struct Suite {
    renderer: Renderer,
    pools: ProgramPools,
    next: u64,
    label: &'static str,
}

impl Suite {
    fn new(renderer: Renderer, label: &'static str) -> Self {
        Self {
            renderer,
            pools: ProgramPools::new(1),
            next: 0,
            label,
        }
    }

    fn cpu() -> Self {
        Self::new(Renderer::Cpu(Box::new(CpuBackend::new().unwrap())), "CPU")
    }

    fn render(&mut self, input: &VideoFrame, uyvy: bool) -> ProgramFrame {
        let job = RenderJob {
            sequence: self.next,
            pts: Pts90k(i64::try_from(self.next).unwrap() * 1500),
            instant: Instant::now(),
            program: ChannelId::ALL[0],
            slates: [false; 4],
            uyvy,
            fps: FrameRate::Fps60,
        };
        self.next += 1;
        let result = match &mut self.renderer {
            Renderer::Cpu(cpu) => {
                cpu.upload(0, input).unwrap();
                cpu.submit(job).unwrap();
                cpu.poll(&self.pools).unwrap().unwrap()
            }
            #[cfg(feature = "gpu")]
            Renderer::Gpu(gpu) => {
                gpu.upload(0, input).unwrap();
                gpu.submit(job).unwrap();
                if job.sequence == 0 {
                    let info = gpu.views(job).adapter.get_info();
                    println!("GPU adapter={} backend={:?}", info.name, info.backend);
                }
                loop {
                    if let Some(output) = gpu.poll(&self.pools).unwrap() {
                        break output;
                    }
                    assert!(job.instant.elapsed().as_secs() < 15, "GPU readback timeout");
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            }
        };
        assert_eq!(result.uyvy.is_some(), uyvy);
        assert_eq!(result.nv12.format.pixel_format, PixelFormat::Nv12);
        if let Some(packed) = &result.uyvy {
            assert_eq!(packed.format.pixel_format, PixelFormat::Uyvy422);
        }
        for frame in std::iter::once(&result.nv12).chain(&result.uyvy) {
            assert_eq!(frame.sequence, job.sequence);
            assert_eq!(frame.pts, job.pts);
            assert_eq!((frame.format.width, frame.format.height), (WIDTH, HEIGHT));
            assert_eq!(frame.format.color_matrix, ColorMatrix::Bt709);
            assert_eq!(frame.format.color_range, ColorRange::Limited);
            assert_eq!(frame.buffer.as_slice().as_ptr() as usize % 256, 0);
            let layout = frame.format.compute_layout(256).unwrap();
            assert_eq!(frame.valid_bytes, layout.total_bytes);
            assert_eq!(frame.strides, layout.strides);
            assert_eq!(frame.plane_offsets, layout.plane_offsets);
        }
        result
    }

    fn native_and_720p(&mut self) {
        for pixel in [PixelFormat::V210, PixelFormat::Uyvy422, PixelFormat::Nv12] {
            let input = source(format(pixel, WIDTH, HEIGHT), Pattern::Chart);
            let output = self.render(&input, true);
            reference::detail(self.label, pixel, &output);
            reference::export(&format!("{}_1080p_{pixel:?}", self.label), &output.nv12);
        }
        let input = source(format(PixelFormat::Uyvy422, 1280, 720), Pattern::Lines);
        let output = self.render(&input, false);
        reference::lines(self.label, input.format, &output.nv12);
        reference::export(&format!("{}_720p_lanczos", self.label), &output.nv12);
        drop(output);
        self.verify_pools();
    }

    fn matrix_and_aspect(&mut self) {
        let mut worst = 0.0_f64;
        for pixel in [
            PixelFormat::Nv12,
            PixelFormat::Uyvy422,
            PixelFormat::Yuyv422,
            PixelFormat::Bgra8,
            PixelFormat::Rgba8,
            PixelFormat::V210,
        ] {
            for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709] {
                for range in [ColorRange::Limited, ColorRange::Full] {
                    let mut fmt = format(pixel, WIDTH, HEIGHT);
                    fmt.color_matrix = matrix;
                    fmt.color_range = range;
                    let input = source(fmt, Pattern::Bars);
                    let output = self.render(&input, true);
                    worst = worst.max(reference::bars(fmt, &output));
                }
            }
        }
        println!(
            "{} 24 input combinations, NV12 and UYVY max patch bias={worst:.5} codes",
            self.label
        );
        for (height, margins) in [(480, (240, 0)), (200, (0, 240))] {
            let input = source(format(PixelFormat::Nv12, 640, height), Pattern::White);
            let output = self.render(&input, false);
            reference::aspect(&output.nv12, margins);
        }
        let input = source(format(PixelFormat::Nv12, 3840, 2160), Pattern::Lines);
        let output = self.render(&input, false);
        reference::lines(self.label, input.format, &output.nv12);
        drop(output);
        self.verify_pools();
    }

    fn verify_pools(&self) {
        assert_eq!(self.pools.nv12.stats().in_use, 0);
        assert_eq!(self.pools.uyvy.stats().in_use, 0);
    }
}

#[test]
fn cpu_1080p_psnr_dither_bypass_and_lanczos() {
    Suite::cpu().native_and_720p();
}

#[test]
#[ignore = "24 full-HD format combinations, aspect fit and 4K reduction; run in optimized CI"]
fn cpu_all_formats_matrices_ranges_and_geometry() {
    Suite::cpu().matrix_and_aspect();
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires a GPU test host with SKMIX_TEST_GPU=1"]
fn gpu_1080p_full_quality_matrix() {
    if std::env::var("SKMIX_TEST_GPU").as_deref() != Ok("1") {
        println!("GPU evidence not requested. Set SKMIX_TEST_GPU=1 to require the adapter.");
        return;
    }
    let gpu = mixer::gpu::GpuBackend::new().expect("requested GPU backend is unavailable");
    let mut suite = Suite::new(Renderer::Gpu(Box::new(gpu)), "GPU");
    suite.native_and_720p();
    suite.matrix_and_aspect();
}
