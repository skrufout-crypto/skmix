//! This binary deliberately has one test. `stats_alloc` counts the entire process.
#![forbid(unsafe_code)]

use std::{alloc::System, hint::black_box, sync::Arc, time::Instant};

use skmix_core::{
    ColorMatrix, ColorRange, FramePool, FrameRate, LatestFrameSlot, PixelFormat, PoolPresets,
    Pts90k, VideoFormat, VideoFrame, BUFFER_ALIGNMENT,
};
use stats_alloc::{Region, Stats, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const CYCLES: u64 = 1_000_000;
const FRAMES: u64 = 10_000;

fn check_preset() {
    let preset = PoolPresets::for_sports_1080p();
    let mut pools = Vec::with_capacity(preset.specs().count());
    // Preallocate only the container for the pool handles before the measurement.
    let region = Region::new(ALLOCATOR);
    for spec in preset.specs() {
        pools.push(spec.build());
    }
    let startup = region.change();
    let heap = startup.bytes_allocated - startup.bytes_deallocated;
    let payload = preset.total_payload_bytes();
    assert!(heap >= payload);

    // Check every distinct allocation concurrently, not a repeatedly reissued address.
    let mut held = Vec::new();
    let mut addresses = Vec::new();
    for (spec, pool) in preset.specs().zip(&pools) {
        for _ in 0..spec.capacity {
            let buffer = pool.try_acquire().unwrap();
            assert_eq!(buffer.len(), spec.buffer_size);
            let address = buffer.as_slice().as_ptr() as usize;
            assert_eq!(address % BUFFER_ALIGNMENT, 0);
            addresses.push(address);
            held.push(buffer.into_shared());
        }
        assert_eq!(pool.stats().in_use, spec.capacity);
    }
    addresses.sort_unstable();
    addresses.dedup();
    assert_eq!(addresses.len(), 112);
    let sdi = preset.v210_inputs.into_iter().chain([preset.program_v210]);
    assert_eq!(sdi.map(|p| p.capacity).sum::<usize>(), 24);
    drop(held);
    for pool in &pools {
        assert_eq!(pool.stats().in_use, 0);
        assert_eq!(pool.stats().acquire_failures, 0);
    }
    println!("PRESET rings={} aligned={}/112 alignment=256 v210=24 payload_bytes={payload} heap_requested_net={heap} pool_metadata_bytes={}", pools.len(), addresses.len(), heap - payload);
}

fn check_pool(pool: &FramePool) {
    let region = Region::new(ALLOCATOR);
    for i in 0..CYCLES {
        let mut writer = pool.try_acquire().unwrap();
        let marker = i.to_le_bytes();
        writer.as_mut_slice()[..8].copy_from_slice(&marker);
        let shared = writer.into_shared();
        let reader = black_box(Arc::clone(&shared));
        drop(shared);
        assert_eq!(&reader.as_slice()[..8], &marker);
        drop(reader);
    }
    assert_eq!(pool.stats().in_use, 0);
    let delta = region.change();
    println!("POOL cycles={CYCLES} {delta:?}");
    assert_eq!(delta, Stats::default());
}

fn check_slot(pool: &FramePool, slot: &LatestFrameSlot<VideoFrame>) {
    let format = VideoFormat {
        width: 1920,
        height: 1080,
        pixel_format: PixelFormat::V210,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: Some(60.0),
    };
    let step = FrameRate::Fps60.pts_increment_90khz();
    let region = Region::new(ALLOCATOR);
    for sequence in 0..FRAMES {
        let mut writer = pool.try_acquire().unwrap();
        writer.as_mut_slice()[..8].copy_from_slice(&sequence.to_le_bytes());
        let pts = Pts90k(i64::try_from(sequence).unwrap() * step);
        let frame = VideoFrame::new(
            writer.into_shared(),
            format,
            256,
            pts,
            Instant::now(),
            sequence,
        )
        .unwrap();
        slot.push(black_box(frame));
        let received = slot.take().unwrap();
        assert_eq!(received.pts, pts);
        assert_eq!(received.sequence, sequence);
        assert_eq!(received.valid_bytes, 5_529_600);
        assert_eq!(&received.buffer.as_slice()[..8], &sequence.to_le_bytes());
    }
    let stats = slot.stats();
    assert_eq!(
        (stats.pushed, stats.consumed, stats.overwritten_drops),
        (FRAMES, FRAMES, 0)
    );
    assert_eq!(pool.stats().in_use, 0);
    let delta = region.change();
    println!("SLOT frames={FRAMES} {delta:?}");
    assert_eq!(delta, Stats::default());
}

#[test]
fn zero_alloc() {
    // A positive control catches an inactive allocator before asserting zeros.
    let probe = Region::new(ALLOCATOR);
    drop(black_box(vec![0_u8; 1024]));
    let control = probe.change();
    assert!(control.allocations > 0 && control.bytes_allocated >= 1024);
    println!("CONTROL {control:?}");
    check_preset();
    let pool = PoolPresets::for_sports_1080p().v210_inputs[0].build();
    let slot = LatestFrameSlot::new();
    for _ in 0..pool.stats().capacity {
        drop(pool.try_acquire_shared().unwrap());
    }
    assert_eq!(pool.stats().in_use, 0);
    let warmup = pool.stats().total_acquires;
    check_pool(&pool);
    check_slot(&pool, &slot);
    let stats = pool.stats();
    assert_eq!(stats.total_acquires, warmup + CYCLES + FRAMES);
    assert_eq!(stats.acquire_failures, 0);
    println!("DRAINED {stats:?}");
}
