//! One process, one test: the allocator counts all threads.
#![forbid(unsafe_code)]

use audio::AudioProcessor;
use skmix_core::{ChannelId, ControlCommand, FramePool, FrameRate, MasterClock, VirtualClock};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::{alloc::System, hint::black_box};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn four_sinc_lanes_controls_and_program_buffer_never_allocate() {
    let fps = FrameRate::Fps60;
    let pool = FramePool::new("program", 2, 800 * 8);
    let mut processor = AudioProcessor::new(fps, pool.clone()).unwrap();
    let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
    let mut process = |i: usize| {
        processor.command(ControlCommand::Cut(ChannelId::ALL[i % 4]));
        processor.command(ControlCommand::SetAudioMute(i % 7 == 0));
        processor.command(ControlCommand::SetAudioGainDb(-3.0));
        for id in ChannelId::ALL {
            processor.push_stereo(id, &[[0.25, -0.5]; 800]);
        }
        let frame = processor.render(clock.tick(), [true; 4]).unwrap();
        black_box(frame);
    };
    for i in 0..5 {
        process(i);
    }
    let measured = Region::new(ALLOCATOR);
    for i in 0..64 {
        process(i);
    }
    let delta = measured.change();
    assert_eq!(delta.allocations, 0);
    assert_eq!(delta.reallocations, 0);
    assert_eq!(delta.deallocations, 0);
    assert_eq!(pool.stats().in_use, 0);
    assert_eq!(pool.stats().total_acquires, 69);
    assert!(processor.stats().inputs[..4].iter().all(|lane| lane.ready));
}
