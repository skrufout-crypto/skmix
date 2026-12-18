use std::time::{Duration, Instant};

use super::*;
use processing::{bindings, pipeline};
use skmix_core::{
    ChannelId, ColorMatrix, ColorRange, FramePool, FrameRate, PixelFormat, Pts90k, VideoFormat,
};
use wgpu::util::{BufferInitDescriptor, DeviceExt};

fn job(sequence: u64) -> RenderJob {
    RenderJob {
        sequence,
        pts: Pts90k(i64::try_from(sequence).unwrap() * 1500),
        instant: Instant::now(),
        program: ChannelId::ALL[0],
        slates: [false, true, true, true],
        uyvy: sequence % 2 == 0,
        fps: FrameRate::Fps60,
    }
}

fn wait(gpu: &mut GpuBackend, pools: &ProgramPools) -> Result<ProgramFrame, MediaError> {
    let start = Instant::now();
    loop {
        if let Some(frame) = gpu.poll(pools)? {
            return Ok(frame);
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_micros(100));
    }
}

#[test]
#[ignore = "requires a hardware GPU"]
fn v210_shader_matches_reference_and_ring_recovers() {
    let mut gpu = GpuBackend::new().unwrap();
    let views = gpu.views(job(0));
    assert!(Arc::ptr_eq(&views.program, &views.inputs[0]));
    assert!(Arc::ptr_eq(&views.inputs[1], &views.inputs[3]));
    println!(
        "adapter={:?} timestamps={}",
        views.adapter.get_info(),
        gpu.timer.is_some()
    );
    probe(&views.device, &views.queue);
    check_ring(&mut gpu);
    check_gpu_only_transition(&mut gpu);
    check_repeated_uploads(&mut gpu);
    check_view_pages(&mut gpu);
}

fn check_view_pages(gpu: &mut GpuBackend) {
    let pools = ProgramPools::new(1);
    let pool = FramePool::new("upload", 1, crate::NV12_BYTES);
    let format = VideoFormat {
        width: 1920,
        height: 1080,
        pixel_format: PixelFormat::Nv12,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: None,
    };
    let frame = VideoFrame::new(
        pool.try_acquire_shared().unwrap(),
        format,
        1,
        Pts90k(0),
        Instant::now(),
        0,
    )
    .unwrap();
    assert_eq!(gpu.capacity(false), VIEW_PAGES);
    for seq in 0..VIEW_PAGES {
        gpu.upload(0, &frame).unwrap();
        gpu.submit_for(job(seq as u64), false, [false; 2]).unwrap();
    }
    assert!(matches!(gpu.upload(0, &frame), Err(MediaError::QueueFull)));
    assert_eq!(gpu.capacity(true), RING);
    let deadline = Instant::now() + Duration::from_secs(5);
    while gpu.pending() != 0 {
        assert!(Instant::now() < deadline);
        assert!(gpu.poll(&pools).unwrap().is_none());
    }
    assert_eq!(pools.nv12.stats().total_acquires, 0);
    assert_eq!(pools.uyvy.stats().total_acquires, 0);
    check_ring(gpu);
}

fn check_gpu_only_transition(gpu: &mut GpuBackend) {
    let pools = ProgramPools::new(1);
    gpu.submit_for(job(7), false, [false; 2]).unwrap();
    gpu.submit(job(8)).unwrap();
    gpu.submit_for(job(9), false, [false; 2]).unwrap();
    let frame = wait(gpu, &pools).unwrap();
    assert_eq!(frame.job.sequence, 8);
    assert!(frame.uyvy.is_some());
    drop(frame);
    assert!(gpu.poll(&pools).unwrap().is_none());
    assert_eq!(gpu.pending(), 0);
    for pool in [pools.nv12, pools.uyvy] {
        assert_eq!(pool.stats().total_acquires, 1);
        assert_eq!(pool.stats().in_use, 0);
    }
}

fn check_repeated_uploads(gpu: &mut GpuBackend) {
    let pools = ProgramPools::new(1);
    let pool = FramePool::new("upload", 1, crate::NV12_BYTES);
    let mut positive = false;
    for (width, height) in [(1920, 1080), (1280, 720), (320, 240)] {
        let format = VideoFormat {
            width,
            height,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: None,
        };
        let source_size = (width * height) as usize;
        for i in 0..6 {
            let mut raw = pool.try_acquire().unwrap();
            let code = u8::try_from(80 + i * 5).unwrap();
            raw.as_mut_slice()[..source_size].fill(code);
            raw.as_mut_slice()[source_size..].fill(128);
            let frame = VideoFrame::new(raw.into_shared(), format, 1, Pts90k(0), Instant::now(), i)
                .unwrap();
            gpu.upload(0, &frame).unwrap();
            drop(frame);
            assert_eq!(pool.stats().in_use, 0);
            gpu.submit(job(i)).unwrap();
            let frame = wait(gpu, &pools).unwrap();
            let y = frame.nv12.buffer.as_slice();
            println!(
                "{width}x{height} n={i} gpu_ns={:?} first_y={} mid_y={}",
                frame.gpu_ns, y[0], y[960]
            );
            positive |= frame.gpu_ns.is_some_and(|ns| ns > 0);
            assert!(y[0].abs_diff(if width == 320 { 16 } else { code }) <= 1);
            assert!(y[960].abs_diff(code) <= 1);
            assert_eq!(y[1920], 0);
            if let Some(packed) = &frame.uyvy {
                let pair = &packed.buffer.as_slice()[1920..1924];
                assert_eq!([pair[0], pair[2]], [128, 128]);
                assert_eq!([pair[1], pair[3]], [y[960], y[961]]);
            }
        }
    }
    assert!(gpu.timer.is_none() || positive);
}

fn probe(device: &Device, queue: &Queue) {
    // Test the production shader function directly, before any 8-bit output
    // quantization. The two unused high bits deliberately contain garbage.
    let word = |a: u32, b: u32, c: u32| 0xc000_0000 | a | (b << 10) | (c << 20);
    let group = [
        word(100, 64, 900),
        word(259, 203, 361),
        word(702, 492, 512),
        word(937, 1023, 0),
        word(0, 1, 2),
        word(3, 4, 5),
        word(6, 7, 8),
        word(9, 10, 11),
    ];
    let reference = [
        [64_u32, 100, 900],
        [259, 100, 900],
        [361, 203, 702],
        [492, 203, 702],
        [937, 512, 1023],
        [0, 512, 1023],
        [1, 0, 2],
        [3, 0, 2],
        [5, 4, 6],
        [7, 4, 6],
        [9, 8, 10],
        [11, 8, 10],
    ];
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("10-bit V210 probe"),
        source: wgpu::ShaderSource::Wgsl(
            concat!(
                include_str!("unpack.wgsl"),
                r"
            @group(0) @binding(1) var<storage, read_write> codes: array<u32>;
            @compute @workgroup_size(12)
            fn probe(@builtin(global_invocation_id) id: vec3<u32>) {
                let result = v210(0u, id.x);
                codes[id.x * 3u] = result.x;
                codes[id.x * 3u + 1u] = result.y;
                codes[id.x * 3u + 2u] = result.z;
            }"
            )
            .into(),
        ),
    });
    let kernel = pipeline(device, &module, "probe");
    let source = device.create_buffer_init(&BufferInitDescriptor {
        label: Some("V210 groups"),
        contents: bytemuck::cast_slice(&group),
        usage: Usage::STORAGE,
    });
    let size = std::mem::size_of_val(&reference) as u64;
    let out = buffer(device, "codes", size, Usage::STORAGE | Usage::COPY_SRC);
    let read = buffer(
        device,
        "probe read",
        size,
        Usage::MAP_READ | Usage::COPY_DST,
    );
    let group = bindings(
        device,
        &kernel,
        [source.as_entire_binding(), out.as_entire_binding()],
    );
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&kernel);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&out, 0, &read, 0, size);
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    read.slice(..)
        .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    let start = Instant::now();
    loop {
        device.poll(wgpu::Maintain::Poll);
        if let Ok(result) = rx.try_recv() {
            result.unwrap();
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    let data = read.slice(..).get_mapped_range();
    let max = data
        .chunks_exact(4)
        .zip(reference.into_iter().flatten())
        .map(|(a, b)| u32::from_ne_bytes(a.try_into().unwrap()).abs_diff(b))
        .max()
        .unwrap();
    println!("V210 samples=36 max_lsb={max}");
    assert_eq!(max, 0);
    drop(data);
    read.unmap();
}

fn check_ring(gpu: &mut GpuBackend) {
    let pools = ProgramPools::new(1);
    for i in 0..3 {
        gpu.submit(job(i)).unwrap();
    }
    assert!(matches!(gpu.submit(job(3)), Err(MediaError::QueueFull)));
    let first = wait(gpu, &pools).unwrap();
    assert_eq!(first.job.sequence, 0);
    assert!(first.uyvy.is_some());
    println!("gpu_ns={:?}", first.gpu_ns);
    assert_eq!(first.gpu_ns.is_some(), gpu.timer.is_some());
    assert!(matches!(wait(gpu, &pools), Err(MediaError::PoolExhausted)));
    drop(first);
    gpu.submit(job(3)).unwrap();
    assert_eq!(wait(gpu, &pools).unwrap().job.sequence, 2);
    assert!(wait(gpu, &pools).unwrap().uyvy.is_none());
    assert!(gpu.poll(&pools).unwrap().is_none());
}

fn fractional_v210() -> VideoFrame {
    let format = VideoFormat {
        width: crate::WIDTH,
        height: crate::HEIGHT,
        pixel_format: PixelFormat::V210,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: None,
    };
    let size = format.compute_layout(1).unwrap().total_bytes;
    let mut dst = FramePool::new("source", 1, size).try_acquire().unwrap();
    let word = |a: u32, b: u32, c: u32| a | (b << 10) | (c << 20);
    // Constant Y 100.75, U 122.75, V 130.75 in 8-bit units. Stay clear
    // of half-way ties after the intermediate round to RGBA16F.
    let group = [
        word(491, 403, 523),
        word(403, 491, 403),
        word(523, 403, 491),
        word(403, 523, 403),
    ];
    for pixels in dst.as_mut_slice().chunks_exact_mut(16) {
        pixels.copy_from_slice(bytemuck::cast_slice(&group));
    }
    VideoFrame::new(dst.into_shared(), format, 1, Pts90k(0), Instant::now(), 0).unwrap()
}

fn check_quantizer(frame: &VideoFrame, mode: DitherMode) {
    let data = frame.buffer.as_slice();
    let uv = &data[frame.plane_offsets[1]..];
    if mode.is_ordered() {
        assert_eq!(&data[..4], &[100, 101, 100, 101]);
        assert_eq!(&uv[..4], &[122, 130, 123, 131]);
    } else {
        assert_eq!(&data[..8], &[101; 8]);
        assert_eq!(&uv[..4], &[123, 131, 123, 131]);
    }
}

#[test]
#[ignore = "requires a hardware GPU"]
fn gpu_dither_is_static_and_lanes_follow_readback_metadata() {
    use DitherMode::{Off, StaticOrdered};
    let mut gpu = GpuBackend::new().unwrap();
    gpu.upload(0, &fractional_v210()).unwrap();
    for modes in [
        [Off, StaticOrdered],
        [StaticOrdered, Off],
        [Off; 2],
        [StaticOrdered; 2],
    ] {
        let [stream, record] = modes;
        let pools = ProgramPools::new(1);
        gpu.set_stream(StreamFpsMode::ProjectNative, modes, &pools)
            .unwrap();
        let samples = [[true, true], [true, false], [false, true]];
        for (i, lanes) in samples.into_iter().enumerate() {
            gpu.submit_for(job(i as u64 * 2), true, lanes).unwrap();
        }
        for lanes in samples {
            let frame = wait(&mut gpu, &pools).unwrap();
            assert_eq!(frame.nv12_lanes, lanes);
            assert_eq!(
                &frame.uyvy.unwrap().buffer.as_slice()[..4],
                &[122, 100, 130, 101]
            );
            check_quantizer(&frame.nv12, if lanes[1] { record } else { stream });
            assert_eq!(
                frame.stream_nv12.is_some(),
                stream != record && lanes == [true; 2]
            );
            if let Some(alternate) = frame.stream_nv12 {
                assert_eq!(alternate.pts, frame.nv12.pts);
                check_quantizer(&alternate, stream);
            }
        }
        assert_eq!(pools.nv12.stats().in_use, 0);
        if let Some(pool) = pools.stream_nv12() {
            assert_eq!(pool.stats().in_use, 0);
            assert_eq!(pool.stats().total_acquires, 1);
        }
    }
}

#[test]
#[ignore = "requires a hardware GPU"]
fn gpu_stream_pool_pressure_and_decimation_keep_recording_intact() {
    let mut gpu = GpuBackend::new().unwrap();
    let pools = ProgramPools::new(1);
    let modes = [DitherMode::Off, DitherMode::StaticOrdered];
    gpu.set_stream(StreamFpsMode::HalfRateDecimate, modes, &pools)
        .unwrap();
    gpu.upload(0, &fractional_v210()).unwrap();
    gpu.submit(job(0)).unwrap();
    let held = wait(&mut gpu, &pools).unwrap().stream_nv12.unwrap();
    check_quantizer(&held, modes[0]);
    for i in [1, 2] {
        gpu.submit(job(i)).unwrap();
        let frame = wait(&mut gpu, &pools).unwrap();
        assert_eq!(frame.nv12_lanes, [i == 1, true]);
        assert!(frame.stream_nv12.is_none());
        check_quantizer(&frame.nv12, modes[1]);
    }
    drop(held);
    let stats = pools.stream_nv12().unwrap().stats();
    assert_eq!(stats.acquire_failures, 1);
    assert_eq!(stats.in_use, 0);
}
