use super::*;

fn tone(hz: f32, peak: f32, stereo: bool) -> Vec<Stereo> {
    let amplitude = 10.0_f32.powf(peak / 20.0);
    (0..4800_u16)
        .map(|i| {
            let v = amplitude * (std::f32::consts::TAU * hz * f32::from(i) / 48_000.0).sin();
            [v, if stereo { v } else { 0.0 }]
        })
        .collect()
}

#[test]
fn stereo_mono_r128_vectors_absolute_relative_gate_and_reset() {
    for (stereo, reference) in [(true, -23.0), (false, -26.0)] {
        let mut meter = Loudness::new();
        let mut out = AudioBusMetrics::default();
        let signal = tone(1000.0, -23.0, stereo);
        for i in 1..=30 {
            meter.process(&signal, &mut out);
            assert_eq!(out.momentary_lufs.is_finite(), i >= 4);
            assert_eq!(out.short_term_lufs.is_finite(), i >= 30);
            assert_eq!(out.integrated_lufs.is_finite(), i >= 4);
        }
        let values = [out.momentary_lufs, out.short_term_lufs, out.integrated_lufs];
        println!(
            "1 kHz peak -23 dBFS stereo={stereo} M/S/I={values:.5?} dBTP={:.5?}",
            out.true_peak_dbtp
        );
        assert!(values.iter().all(|l| (*l - reference).abs() < 0.1));
        assert!((out.true_peak_dbtp[0] + 23.0).abs() < 0.25);
        if stereo {
            let silence = vec![[0.0; 2]; HOP];
            for _ in 0..100 {
                meter.process(&silence, &mut out);
            }
            println!("EBU gate after 10s of silence I={:.5}", out.integrated_lufs);
            assert!((out.integrated_lufs - reference).abs() < 0.4);
            assert!(out.short_term_lufs < -70.0);
        }
        let previous = out.short_term_lufs;
        meter.reset();
        meter.process(&signal[..800], &mut out);
        assert_eq!(out.integrated_lufs, f32::NEG_INFINITY);
        assert_eq!(out.short_term_lufs.to_bits(), previous.to_bits());
        let mut gate = Integrated::new();
        for _ in 0..100 {
            gate.submit(1.0e-8);
        }
        assert_eq!(gate.reading, f64::NEG_INFINITY);
        gate.submit(1.0);
        // Above -70 LUFS but below the relative gate.
        for _ in 0..5 {
            gate.submit(1.0e-4);
        }
        assert!((gate.reading + 0.691).abs() < 1e-10);
        gate.reset();
        gate.submit(1.0e-4);
        assert!((gate.reading + 40.691).abs() < 1e-10);
    }
}

#[test]
fn fourfold_true_peak_detects_inter_sample_over_with_block_boundary_state() {
    // Peaks of a 12 kHz sinusoid offset by pi/4 lie between samples.
    let mut meter = Loudness::new();
    let mut out = AudioBusMetrics::default();
    let data = [[0.8, 0.0], [0.8, 0.0], [-0.8, 0.0], [-0.8, 0.0]];
    for _ in 0..10 {
        meter.process(&data, &mut out);
    }
    assert!(out.true_peak_dbtp[0] > 0.0);
    assert_eq!(out.true_peak_dbtp[1], f32::NEG_INFINITY);
    assert_eq!(out.clipped_samples, 0);
    meter.process(&[[1.01, -1.02], [0.0, 0.0]], &mut out);
    assert_eq!(out.clipped_samples, 2);
    meter.reset();
    meter.process(&data, &mut out);
    assert_eq!(out.clipped_samples, 2);
}
