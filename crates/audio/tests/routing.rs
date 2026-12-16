#![forbid(unsafe_code)]
use audio::{AudioProcessor, RAMP_SAMPLES};
use skmix_config::{AudioConfig, AudioInputConfig};
use skmix_core::{
    AudioBusId, AudioFrame, AudioInputId, ChannelId, ChannelMatrix2x2 as Matrix,
    ControlCommand as Cmd, FramePool, FrameRate, MasterClock, TelemetrySnapshot, VirtualClock,
};
use std::f64::consts::TAU;

const A: AudioInputId = AudioInputId::ALL[0];
const B: AudioInputId = AudioInputId::ALL[1];
const RATE: FrameRate = FrameRate::Fps50;

fn decode(frame: &AudioFrame, i: usize) -> [f32; 2] {
    std::array::from_fn(|c| {
        let p = 8 * i + 4 * c;
        f32::from_le_bytes(frame.buffer.as_slice()[p..p + 4].try_into().unwrap())
    })
}

fn sample(hz: f64, i: u32) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    let value = (0.4 * (TAU * hz * f64::from(i) / 48_000.0).sin()) as f32;
    value
}

#[test]
fn stereo_swap_dual_mono_and_independent_crosspoints() {
    let custom = Matrix {
        l_to_l: true,
        l_to_r: true,
        r_to_l: true,
        r_to_r: false,
    };
    for i in 0..4800 {
        let l = sample(1000.0, i);
        let r = sample(440.0, i);
        let sum = (l + r) * 0.5;
        for (matrix, want) in [
            (Matrix::STEREO, [l, r]),
            (Matrix::SWAP, [r, l]),
            (Matrix::MONO_L, [l, l]),
            (Matrix::MONO_R, [r, r]),
            (Matrix::MONO_SUM, [sum, sum]),
            (custom, [sum, l]),
        ] {
            let got = matrix.apply([l, r]);
            assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits));
        }
    }
    assert!(Matrix::MONO_SUM
        .apply([1.0, 1.0])
        .iter()
        .all(|v| (*v - 1.0).abs() < f32::EPSILON));
}

fn isolated_processor() -> AudioProcessor {
    let cfg = AudioConfig {
        inputs: [AudioInputConfig::default(); 5],
        ..AudioConfig::default()
    };
    let mut p = AudioProcessor::new(RATE, FramePool::new("program", 9, 960 * 8)).unwrap();
    p.configure(cfg);
    p
}

fn tone_triad(
    p: &mut AudioProcessor,
    clock: &mut MasterClock<VirtualClock>,
    tones: [f64; 3],
    n: &mut u32,
    count: usize,
) -> [AudioFrame; 3] {
    for (i, hz) in tones.into_iter().enumerate() {
        let values = (0..count)
            .map(|pos| [sample(hz, *n + u32::try_from(pos).unwrap()); 2])
            .collect::<Vec<_>>();
        p.push_input(AudioInputId::ALL[i], &values);
    }
    *n += u32::try_from(count).unwrap();
    p.render_buses(clock.tick(), [true; 4]).unwrap()
}

fn amplitude(frame: &AudioFrame, hz: f64) -> f64 {
    let mut x = 0.0;
    let mut y = 0.0;
    for i in 0..960_u16 {
        let phase = TAU * hz * f64::from(i) / 48_000.0;
        let s = f64::from(decode(frame, usize::from(i))[0]);
        x += s * phase.sin();
        y += s * phase.cos();
    }
    x.hypot(y) / 480.0
}

#[test]
fn three_buses_are_synchronous_and_isolated() {
    let mut clock = MasterClock::with_strategy(RATE, VirtualClock::new());
    let mut p = isolated_processor();
    for bus in AudioBusId::ALL {
        let id = AudioInputId::ALL[bus.index()];
        p.command(Cmd::SetInputBusSend(id, bus, true));
    }
    let tones = [1000.0, 440.0, 2000.0];
    let mut n = 0;
    drop(tone_triad(&mut p, &mut clock, tones, &mut n, 1792 + 960));
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for i in 1..=5 {
        let frames = tone_triad(&mut p, &mut clock, tones, &mut n, 960);
        for (b, frame) in frames.iter().enumerate() {
            assert_eq!(frame.sequence, i);
            assert_eq!(frame.pts.0, i64::try_from(i).unwrap() * 1800);
            assert_eq!(frame.capture_instant, frames[0].capture_instant);
            assert_eq!(frame.num_samples_per_channel, 960);
            for j in 0..960 {
                let [l, r] = decode(frame, j);
                assert_eq!(l.to_bits(), r.to_bits());
                samples[b].push(l);
            }
        }
        assert!((amplitude(&frames[0], tones[0]) - 0.4).abs() < 1e-4);
    }
    // A 100 ms integral contains whole periods of all three test tones.
    let mut worst = f64::NEG_INFINITY;
    for (bus, pcm) in samples.iter().enumerate() {
        let amps = tones.map(|hz| {
            let mut x = 0.0;
            let mut y = 0.0;
            for (i, &sample) in pcm.iter().enumerate() {
                let phase = TAU * hz * f64::from(u16::try_from(i).unwrap()) / 48_000.0;
                x += f64::from(sample) * phase.sin();
                y += f64::from(sample) * phase.cos();
            }
            x.hypot(y) / 2400.0
        });
        assert!((amps[bus] - 0.4).abs() < 1e-4);
        for (index, amp) in amps.iter().enumerate() {
            if index != bus {
                worst = worst.max(20.0 * (amp / amps[bus]).log10());
            }
        }
    }
    println!("3 tones 1000/440/2000 Hz, worst PCM leakage = {worst:.3} dB");
    assert!(worst < -90.0);
}

#[test]
fn send_mute_afv_gain_matrix_and_signal_loss_leave_other_sources_continuous() {
    let mut p = isolated_processor();
    let mut clock = MasterClock::with_strategy(RATE, VirtualClock::new());
    let bus = AudioBusId::BusA;
    let ext = AudioInputId::ExternalCpal;
    p.command(Cmd::SetInputBusSend(A, bus, true));
    p.command(Cmd::SetInputBusSend(ext, bus, true));
    for (id, sample) in [(A, [0.25, 0.125]), (B, [0.125; 2]), (ext, [0.125; 2])] {
        p.push_input(id, &[sample; 1792]);
    }
    let mut render = |p: &mut AudioProcessor, live: bool| {
        p.push_input(A, &[[0.25, 0.125]; 960]);
        p.push_input(B, &[[0.125; 2]; 960]);
        p.push_input(ext, &[[0.125; 2]; 960]);
        p.render_buses(clock.tick(), [live, true, false, false])
            .unwrap()
    };
    drop(render(&mut p, true));
    let mut last = 0.375;
    let mut jumps = 0;
    for (cmd, target, live) in [
        (Cmd::SetInputBusSend(B, bus, true), 0.50, true),
        (Cmd::SetInputMute(B, true), 0.375, true),
        (Cmd::SetInputAfv(A, true), 0.375, true),
        (Cmd::Cut(ChannelId::ALL[1]), 0.125, true),
        (Cmd::Cut(ChannelId::ALL[0]), 0.375, true),
        (Cmd::SetInputChannelMatrix(A, Matrix::SWAP), 0.25, true),
        (Cmd::SetInputGainDb(A, 6.020_6), 0.375, true),
        (Cmd::SetBusMute(bus, true), 0.0, true),
        (Cmd::SetBusMute(bus, false), 0.375, true),
        (Cmd::SetBusGainDb(bus, -6.020_6), 0.1875, true),
        (Cmd::SetInputBusSend(B, bus, false), 0.0625, false),
    ] {
        p.command(cmd);
        let frames = render(&mut p, live);
        let step = (target - last) / 240.0;
        for i in 0..960 {
            let value = decode(&frames[1], i)[0];
            let diff = value - last;
            let slope = if i < RAMP_SAMPLES { step } else { 0.0 };
            if (diff - slope).abs() > 1e-5 {
                jumps += 1;
            }
            last = value;
        }
        assert!((last - target).abs() < 1e-5);
        assert!(frames[0].buffer.as_slice().iter().all(|v| *v == 0));
    }
    println!("Input/matrix/AFV/send/bus/signal-loss ramps: discontinuities={jumps}");
    assert_eq!(jumps, 0);
    let mut snapshot = TelemetrySnapshot::new(ChannelId::ALL[0], RATE);
    p.stats().write_telemetry(&mut snapshot);
    assert_eq!(snapshot.audio_inputs[4].sends, [false, true, false]);
    assert!(snapshot.audio_inputs[0].afv);
    assert!(snapshot.audio_buses[1].levels.peak_dbfs[0].is_finite());
    assert_eq!(snapshot.audio_buses[1].clipped_samples, 0);
}
