//! Test signals made on the spot, so no test needs audio from anywhere else (B-109).
//!
//! Each is named as the reference files the tests once read were, and has their format
//! and length:
//!
//! - `<tone>_<bits>_<rate>_<legs>_<level>.wav`, e.g. `1kHz_16_48_AB_M18.wav`: a sine of
//!   `<tone>` (`100Hz`, `1kHz`…), 20 s, `<bits>`-bit at `<rate>` kHz (11, 22, 44, 48, 96),
//!   stereo on both legs (`AB`) or on the left only (`A`), peaking at `<level>` dBFS
//!   (`0`, `M18` for −18).
//! - `ding_<bits>_<rate>_AB.wav`: a short decaying chime (0.916 s), stereo.
//! - `DTMF1_48_A_M18.wav`: the DTMF "1" pair, 0.28 s, mono, −18 dBFS.
//! - `Ident_6Ch.wav`: six channels, a different tone on each, 5.837 s at 44.1 kHz.
//!
//! Files are written once into a folder under the system temp folder and kept for the
//! next run (they are always the same), so the tests leave nothing new behind.

#![allow(dead_code)]

use std::collections::HashSet;
use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The folder the signals are kept in (bump the version when a signal changes).
pub fn signals_dir() -> PathBuf {
    std::env::temp_dir().join("bubble-test-signals-v1")
}

/// The path of the signal `name`, made if it is not there yet.
pub fn signal(name: &str) -> PathBuf {
    static MADE: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let dir = signals_dir();
    let path = dir.join(name);
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let made = made.get_or_insert_with(HashSet::new);
    if made.contains(name) {
        return path;
    }
    let spec = Spec::parse(name);
    if !path.metadata().is_ok_and(|m| m.len() == spec.file_len()) {
        std::fs::create_dir_all(&dir).unwrap();
        // Written beside it and renamed: another test program may be reading it.
        let tmp = dir.join(format!("{name}.{}.part", std::process::id()));
        spec.write(&tmp);
        // A few tries: a virus scanner may hold a new file open for a moment.
        let mut tries = 0;
        while let Err(e) = std::fs::rename(&tmp, &path) {
            tries += 1;
            if path.exists() && tries >= 3 {
                let _ = std::fs::remove_file(&tmp);
                break;
            }
            assert!(tries < 50, "could not write {}: {e}", path.display());
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    made.insert(name.to_string());
    path
}

/// A WAV file of `secs` seconds: `channels` legs, `bits` (8, 16, 24 or 32 integer, or
/// 32 float with `float`), each sample `f(frame, channel)` in −1..1.
pub fn write_wav(
    path: &Path,
    rate: u32,
    channels: u16,
    bits: u16,
    float: bool,
    secs: f64,
    f: impl Fn(u64, u16) -> f64,
) {
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: bits,
        sample_format: if float {
            hound::SampleFormat::Float
        } else {
            hound::SampleFormat::Int
        },
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    let frames = (secs * rate as f64).round() as u64;
    let full = ((1i64 << (bits - 1)) - 1) as f64;
    for n in 0..frames {
        for ch in 0..channels {
            let x = f(n, ch).clamp(-1.0, 1.0);
            if float {
                w.write_sample(x as f32).unwrap();
            } else if bits == 8 {
                w.write_sample((x * full).round() as i8).unwrap();
            } else {
                w.write_sample((x * full).round() as i32).unwrap();
            }
        }
    }
    w.finalize().unwrap();
}

enum Kind {
    Tone { hz: f64, left_only: bool, level_db: f64 },
    Ding,
    Dtmf,
    Ident,
}

struct Spec {
    kind: Kind,
    bits: u16,
    rate: u32,
    channels: u16,
    secs: f64,
}

impl Spec {
    fn parse(name: &str) -> Spec {
        let stem = name
            .strip_suffix(".wav")
            .unwrap_or_else(|| panic!("not a test signal: {name}"));
        let rate_of = |k: &str| match k {
            "11" => 11_025,
            "22" => 22_050,
            "44" => 44_100,
            "48" => 48_000,
            "96" => 96_000,
            _ => panic!("no rate {k} in {name}"),
        };
        let parts: Vec<&str> = stem.split('_').collect();
        match parts.as_slice() {
            ["Ident", "6Ch"] => Spec { kind: Kind::Ident, bits: 16, rate: 44_100, channels: 6, secs: 5.837 },
            ["DTMF1", "48", "A", "M18"] => Spec { kind: Kind::Dtmf, bits: 16, rate: 48_000, channels: 1, secs: 0.28 },
            ["ding", bits, rate, "AB"] => Spec {
                kind: Kind::Ding,
                bits: bits.parse().unwrap(),
                rate: rate_of(rate),
                channels: 2,
                secs: 0.916,
            },
            [tone, bits, rate, legs, level] => {
                let hz = if let Some(k) = tone.strip_suffix("kHz") {
                    k.parse::<f64>().unwrap() * 1000.0
                } else {
                    tone.strip_suffix("Hz").unwrap_or_else(|| panic!("no tone in {name}")).parse().unwrap()
                };
                let level_db = match level.strip_prefix('M') {
                    Some(db) => -db.parse::<f64>().unwrap(),
                    None => level.parse().unwrap(),
                };
                Spec {
                    kind: Kind::Tone { hz, left_only: *legs == "A", level_db },
                    bits: bits.parse().unwrap(),
                    rate: rate_of(rate),
                    channels: 2,
                    secs: 20.0,
                }
            }
            _ => panic!("not a test signal: {name}"),
        }
    }

    fn frames(&self) -> u64 {
        (self.secs * self.rate as f64).round() as u64
    }

    /// The size hound writes: a 44-byte header (68 for its extensible header, used past
    /// two channels or 16 bits) and the samples.
    fn file_len(&self) -> u64 {
        let ext = self.channels > 2 || self.bits > 16;
        (if ext { 68 } else { 44 }) + self.frames() * self.channels as u64 * (self.bits / 8) as u64
    }

    fn write(&self, path: &Path) {
        let rate = self.rate as f64;
        match self.kind {
            Kind::Tone { hz, left_only, level_db } => {
                let a = 10f64.powf(level_db / 20.0);
                write_wav(path, self.rate, 2, self.bits, false, self.secs, |n, ch| {
                    if left_only && ch == 1 { 0.0 } else { a * (TAU * hz * n as f64 / rate).sin() }
                })
            }
            Kind::Ding => write_wav(path, self.rate, 2, self.bits, false, self.secs, |n, _| {
                let t = n as f64 / rate;
                0.5 * (-t * 5.0).exp() * ((TAU * 880.0 * t).sin() + 0.3 * (TAU * 1760.0 * t).sin()) / 1.3
            }),
            Kind::Dtmf => {
                let a = 10f64.powf(-18.0 / 20.0) / 2.0;
                write_wav(path, self.rate, 1, self.bits, false, self.secs, |n, _| {
                    let t = n as f64 / rate;
                    a * ((TAU * 697.0 * t).sin() + (TAU * 1209.0 * t).sin())
                })
            }
            Kind::Ident => write_wav(path, self.rate, 6, self.bits, false, self.secs, |n, ch| {
                0.25 * (TAU * 200.0 * (ch + 1) as f64 * n as f64 / rate).sin()
            }),
        }
    }
}
