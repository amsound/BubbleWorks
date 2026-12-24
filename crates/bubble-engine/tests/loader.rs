//! Loader tests against generated test signals (`common/signals.rs`, B-109).

#[path = "common/signals.rs"]
mod signals;

use std::path::PathBuf;

use bubble_engine::loader::{decode_file, load_for_engine, resample};

/// A generated test signal (B-109): see `signals.rs` for the names.
fn test_file(name: &str) -> PathBuf {
    signals::signal(name)
}

fn dbfs(x: f32) -> f32 {
    20.0 * x.log10()
}

#[test]
fn decodes_wav_with_expected_level_and_format() {
    // 1 kHz tone, 16-bit, 48 kHz, both channels, −18 dBFS.
    let a = decode_file(&test_file("1kHz_16_48_AB_M18.wav")).unwrap();
    assert_eq!(a.sample_rate, 48_000);
    assert_eq!(a.channels, 2);
    let peak = a.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!((dbfs(peak) + 18.0).abs() < 0.1, "peak {} dBFS", dbfs(peak));
}

#[test]
fn decodes_mono_and_multichannel() {
    // "_A_" files are stereo with signal on channel A only; the DTMF files are true mono.
    let a_only = decode_file(&test_file("1kHz_16_44_A_0.wav")).unwrap();
    assert_eq!((a_only.channels, a_only.sample_rate), (2, 44_100));
    let right_peak = a_only
        .samples
        .iter()
        .skip(1)
        .step_by(2)
        .fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(right_peak < 1e-4, "channel B silent");
    let mono = decode_file(&test_file("DTMF1_48_A_M18.wav")).unwrap();
    assert_eq!((mono.channels, mono.sample_rate), (1, 48_000));
    let six = decode_file(&test_file("Ident_6Ch.wav")).unwrap();
    assert_eq!(six.channels, 6);
}

#[test]
fn resamples_to_engine_rate_preserving_duration_and_level() {
    let src = decode_file(&test_file("1kHz_16_44_AB_0.wav")).unwrap();
    let secs = src.frames() as f64 / src.sample_rate as f64;
    let out = resample(src, 48_000).unwrap();
    assert_eq!(out.sample_rate, 48_000);
    let out_secs = out.frames() as f64 / 48_000.0;
    assert!((out_secs - secs).abs() < 0.002, "{secs} vs {out_secs}");
    // Level preserved within 0.2 dB (0 dBFS tone; ignore filter edges).
    let mid = &out.samples[out.samples.len() / 4..out.samples.len() * 3 / 4];
    let peak = mid.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(dbfs(peak).abs() < 0.2, "peak {} dBFS", dbfs(peak));
}

#[test]
fn every_test_wav_loads_for_engine() {
    // Mono, stereo and 5.1 at the common rates, 16-bit, and 24-bit and float at two.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut n = 0;
    let mut formats = Vec::new();
    for ch in [1u16, 2, 6] {
        for rate in [8_000u32, 11_025, 22_050, 44_100, 48_000, 96_000] {
            formats.push((ch, rate, 16u16, false));
        }
        for rate in [44_100u32, 48_000] {
            formats.push((ch, rate, 24, false));
            formats.push((ch, rate, 32, true));
        }
    }
    for (ch, rate, bits, float) in formats {
        let p = dir.join(format!("{ch}ch_{rate}_{bits}{}.wav", if float { "f" } else { "" }));
        signals::write_wav(&p, rate, ch, bits, float, 0.25, |i, c| {
            0.5 * (std::f64::consts::TAU * 440.0 * (c + 1) as f64 * i as f64 / rate as f64).sin()
        });
        let buf = load_for_engine(&p, 48_000).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(buf.frames() > 0, "{}", p.display());
        assert_eq!(buf.sample_rate(), 48_000);
        n += 1;
    }
    assert_eq!(n, 30);
}

#[test]
fn missing_and_non_audio_files_error_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(decode_file(&dir.join("does-not-exist.wav")).is_err());
    // Not audio (as a waveform peak file is).
    let junk = dir.join("1kHz_16_44_A_0.pk");
    std::fs::write(&junk, (0..4096u32).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>()).unwrap();
    assert!(decode_file(&junk).is_err());
}

#[test]
fn refuses_files_over_the_memory_limit() {
    use bubble_engine::loader::{LoadError, load_for_engine_limited};
    let path = test_file("1kHz_16_44_AB_M18.wav");
    // Resampling 44.1 → 48 kHz needs the decoded and resampled copies at once.
    let err = load_for_engine_limited(&path, 48_000, 10_000).unwrap_err();
    assert!(matches!(err, LoadError::TooLarge { .. }), "{err}");
    assert!(err.to_string().contains("too long to hold in memory"));
    let (buf, _) = load_for_engine_limited(&path, 48_000, u64::MAX).unwrap();
    assert_eq!(buf.sample_rate(), 48_000);
}

#[test]
fn a_file_that_cannot_be_opened_is_not_one_to_convert() {
    use bubble_engine::loader::needs_wav_conversion;
    // (Its own: another test counts what is in the shared one.)
    let dir = std::env::temp_dir().join(format!("bubble-not-opened-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["gone.wav", "gone.mp3"] {
        assert!(needs_wav_conversion(&dir.join(name), 48_000).is_err(), "{name}");
    }
    // One that opens and is no plain WAV still is: it may be a compressed one.
    let odd = dir.join("odd.wav");
    std::fs::write(&odd, b"RIFF, or not").unwrap();
    assert!(needs_wav_conversion(&odd, 48_000).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn converts_to_wav_at_the_engine_rate() {
    use bubble_engine::loader::{convert_to_wav, needs_wav_conversion};
    let dir = tempfile_dir();
    let src = test_file("1kHz_16_44_AB_M18.wav");
    assert!(needs_wav_conversion(&src, 48_000).unwrap(), "44.1 kHz WAV");
    assert!(!needs_wav_conversion(
        &test_file("1kHz_16_48_AB_M18.wav"),
        48_000
    )
    .unwrap());
    let dst = dir.join("tone.wav");
    let info = convert_to_wav(&src, &dst, 48_000).unwrap();
    assert_eq!((info.sample_rate, info.channels), (44_100, 2));
    assert!(
        !needs_wav_conversion(&dst, 48_000).unwrap(),
        "converted file is ready"
    );
    let a = decode_file(&dst).unwrap();
    assert_eq!(a.sample_rate, 48_000);
    let expect = info.frames as f64 * 48_000.0 / 44_100.0;
    assert!(
        (a.frames() as f64 - expect).abs() < 2.0,
        "{} vs {expect}",
        a.frames()
    );
    let peak = a.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        (dbfs(peak) + 18.0).abs() < 0.2,
        "level kept: {} dBFS",
        dbfs(peak)
    );
    assert!(
        std::fs::read_dir(&dir).unwrap().count() == 1,
        "no temporary file left"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

fn tempfile_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("bubble-wav-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A 1 kHz tone at −6 dBFS, `secs` long, written as a WAV of `bits` at `rate`.
fn tone_wav(path: &std::path::Path, rate: u32, bits: u16, secs: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: rate,
        bits_per_sample: bits,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    let full = (1i32 << (bits - 1)) as f32 - 1.0;
    for n in 0..(rate as f32 * secs) as usize {
        let v = (0.5 * (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / rate as f32).sin() * full) as i32;
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
}

#[test]
fn sixteen_bit_sources_stay_sixteen_bit_even_when_resampled() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [(48_000, 16, true), (44_100, 16, true), (44_100, 24, false), (48_000, 24, false)];
    for (rate, bits, sixteen) in cases {
        let path = dir.path().join(format!("t-{rate}-{bits}.wav"));
        tone_wav(&path, rate, bits, 0.5);
        let (buf, info) =
            bubble_engine::loader::load_for_engine_limited(&path, 48_000, u64::MAX).unwrap();
        assert_eq!(buf.is_16_bit(), sixteen, "{rate} Hz {bits}-bit");
        assert_eq!(info.sample_rate, rate);
        // The level survives (about −6 dBFS peak), resampled or not.
        let peak = (0..buf.frames()).map(|f| buf.sample(f * 2).abs()).fold(0.0f32, f32::max);
        assert!((dbfs(peak) + 6.0).abs() < 0.3, "{rate} Hz {bits}-bit peak {} dBFS", dbfs(peak));
    }
}

#[test]
fn a_resampled_source_that_overshoots_full_scale_stays_float() {
    // A full-scale 1 kHz square wave at 44.1 kHz: resampled to 48 kHz its edges ring
    // past full scale, which 16-bit would clip.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("square.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for n in 0..22_050 {
        let v: i16 = if (n / 22) % 2 == 0 { i16::MAX } else { -i16::MAX };
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
    let (buf, _) = bubble_engine::loader::load_for_engine_limited(&path, 48_000, u64::MAX).unwrap();
    assert!(!buf.is_16_bit(), "overshoot must not be clipped into 16-bit");
    let peak = (0..buf.frames()).map(|f| buf.sample(f * 2).abs()).fold(0.0f32, f32::max);
    assert!(peak > 1.0, "the resampled peak is kept: {peak}");
}

#[test]
fn twenty_four_bit_sources_stay_twenty_four_bit() {
    let dir = tempfile::tempdir().unwrap();
    for rate in [48_000, 44_100] {
        let path = dir.path().join(format!("t24-{rate}.wav"));
        tone_wav(&path, rate, 24, 0.5);
        let (buf, _) =
            bubble_engine::loader::load_for_engine_limited(&path, 48_000, u64::MAX).unwrap();
        assert!(buf.is_24_bit() && !buf.is_16_bit(), "{rate} Hz 24-bit kept as 24-bit");
        assert_eq!(buf.bytes(), buf.len() as u64 * 3, "three bytes a sample");
        let peak = (0..buf.frames()).map(|f| buf.sample(f * 2).abs()).fold(0.0f32, f32::max);
        assert!((dbfs(peak) + 6.0).abs() < 0.3, "{rate} Hz 24-bit peak {} dBFS", dbfs(peak));
    }
}

#[test]
fn packed_24_bit_samples_read_back_exactly() {
    use bubble_engine::buffer::SampleBuffer;
    let vals = vec![0, 1, -1, 8_388_607, -8_388_608, 123_456, -654_321, 4_000_000];
    let buf = SampleBuffer::from_interleaved_i24(48_000, 2, vals.clone());
    for (i, v) in vals.iter().enumerate() {
        assert_eq!(buf.sample(i), *v as f32 / 8_388_608.0, "sample {i}");
        assert_eq!(buf.frame(i / 2).get(i % 2), *v as f32 / 8_388_608.0, "frame read {i}");
    }
}

#[test]
fn only_mono_stereo_and_5_1_files_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    for ch in 1..=8u16 {
        let path = dir.path().join(format!("c{ch}.wav"));
        let spec = hound::WavSpec {
            channels: ch,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..4800 * ch as usize {
            w.write_sample(1000i16).unwrap();
        }
        w.finalize().unwrap();
        let r = load_for_engine(&path, 48_000);
        if matches!(ch, 1 | 2 | 6) {
            assert!(r.is_ok(), "{ch} channels: {:?}", r.err());
        } else {
            let Err(e) = r else {
                panic!("{ch} channels accepted");
            };
            let e = e.to_string();
            assert!(e.contains(&format!("{ch}-channel")), "{ch}: {e}");
        }
    }
}

#[test]
fn an_earlier_conversion_is_recognised_and_another_file_is_not() {
    use bubble_engine::loader::{convert_to_wav, is_conversion_of};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("Bed.wav");
    tone_wav(&src, 44_100, 16, 1.5);
    let dst = dir.path().join("Bed 48k.wav");
    convert_to_wav(&src, &dst, 48_000).unwrap();
    assert_eq!(is_conversion_of(&src, &dst, 48_000), Some(44_100));
    // At another engine rate it is not the one wanted.
    assert_eq!(is_conversion_of(&src, &dst, 44_100), None);
    // A different file of the same name (another length) is not taken for it.
    let other = dir.path().join("Other.wav");
    tone_wav(&other, 44_100, 16, 2.0);
    assert_eq!(is_conversion_of(&other, &dst, 48_000), None);
    // Nor is a missing one.
    assert_eq!(is_conversion_of(&src, &dir.path().join("none.wav"), 48_000), None);
}

#[test]
fn a_file_with_more_than_six_channels_is_refused_before_copying() {
    use bubble_engine::loader::check_playable;
    let dir = tempfile::tempdir().unwrap();
    let ok = dir.path().join("Stereo.wav");
    tone_wav(&ok, 48_000, 16, 0.1);
    assert!(check_playable(&ok).is_ok());
    let eight = dir.path().join("Eight.wav");
    let spec = hound::WavSpec {
        channels: 8,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&eight, spec).unwrap();
    for _ in 0..4800 * 8 {
        w.write_sample(0i16).unwrap();
    }
    w.finalize().unwrap();
    assert!(check_playable(&eight).is_err());
    let text = dir.path().join("notes.txt");
    std::fs::write(&text, b"not audio").unwrap();
    assert!(check_playable(&text).is_err());
}
