//! Output test signals (D-75): a line-up tone or a spoken ident for one output, one
//! buffer per channel of it, all the same length so they loop together.
//!
//! - Tone, mono: 1 kHz at −18 dBFS without a break.
//! - Tone, stereo: GLITS (EBU Tech 3304): 1 kHz at −18 dBFS in a 4 s cycle, the left
//!   channel broken once for 250 ms, the right twice.
//! - Tone, 5.1: BLITS (EBU Tech 3304): each channel named by its own tone in turn, left
//!   and right at 1 kHz with the left broken, then all six at 2 kHz, −24 dBFS; 13.4 s.
//! - Ident: each channel's name and then its number, spoken only on that channel.
//!
//! Timings and levels were measured from the EBU reference files. Every tone segment
//! starts at zero phase and lasts a whole number of half cycles, so nothing clicks, and
//! each buffer holds whole cycles, so the loop is seamless.


/// What a test plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestSignal {
    Tone,
    Ident,
}

/// −18 dBFS and −24 dBFS as peak amplitudes.
const LINE_UP: f32 = 0.125_892_54;
const LOWER: f32 = 0.063_095_73;

/// The buffers for an output of `channels` channels at `rate`: one per channel.
pub fn test_buffers(signal: TestSignal, channels: u16, rate: u32) -> Vec<Vec<f32>> {
    let channels = channels.max(1) as usize;
    match signal {
        TestSignal::Tone => match channels {
            1 => vec![steady_tone(rate)],
            2 => glits(rate),
            6 => blits(rate),
            n => vec![steady_tone(rate); n],
        },
        TestSignal::Ident => ident(channels, rate),
    }
}

/// Seconds to samples at `rate`.
fn at(rate: u32, s: f32) -> usize {
    (s as f64 * rate as f64).round() as usize
}

/// Adds a sine of `freq` at `amp` from `from` to `to` seconds, starting at zero phase.
fn tone(buf: &mut [f32], rate: u32, freq: f32, amp: f32, from: f32, to: f32) {
    let (a, b) = (at(rate, from), at(rate, to).min(buf.len()));
    let w = std::f64::consts::TAU * freq as f64 / rate as f64;
    for (n, s) in buf[a.min(b)..b].iter_mut().enumerate() {
        *s += amp * (w * n as f64).sin() as f32;
    }
}

/// A 1 kHz line-up tone holding a whole number of cycles (48 samples at 48 kHz,
/// 441 at 44.1 kHz), repeated to about a second.
fn steady_tone(rate: u32) -> Vec<f32> {
    let g = gcd(rate, 1000);
    let period = (rate / g) as usize;
    let cycles = (1000 / g) as f64;
    let reps = (rate as usize).div_ceil(period).max(1);
    (0..period * reps)
        .map(|n| {
            // The phase within the period, so rounding never builds up over the second.
            let k = n % period;
            LINE_UP * (std::f64::consts::TAU * cycles * k as f64 / period as f64).sin() as f32
        })
        .collect()
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// GLITS: 4 s of 1 kHz on both channels; left silent 3.75–4.0 s, right silent
/// 0.25–0.5 s and 0.75–1.0 s (the reference's steady cycle).
fn glits(rate: u32) -> Vec<Vec<f32>> {
    let len = at(rate, 4.0);
    let mut l = vec![0.0; len];
    let mut r = vec![0.0; len];
    tone(&mut l, rate, 1000.0, LINE_UP, 0.0, 4.0);
    tone(&mut r, rate, 1000.0, LINE_UP, 0.0, 4.0);
    silence(&mut l, rate, 3.75, 4.0);
    silence(&mut r, rate, 0.25, 0.5);
    silence(&mut r, rate, 0.75, 1.0);
    vec![l, r]
}

fn silence(buf: &mut [f32], rate: u32, from: f32, to: f32) {
    let (a, b) = (at(rate, from), at(rate, to).min(buf.len()));
    buf[a.min(b)..b].fill(0.0);
}

/// BLITS, 13.4 s: L, R (880 Hz), C (1320 Hz), LFE (82.5 Hz), Ls, Rs (660 Hz) for 0.6 s
/// each, 0.2 s apart; then L and R at 1 kHz from 4.8 s, the left broken for 0.3 s
/// four times; then all six at 2 kHz, −24 dBFS, 10.2–13.2 s.
fn blits(rate: u32) -> Vec<Vec<f32>> {
    let len = at(rate, 13.4);
    let mut ch = vec![vec![0.0; len]; 6];
    let names = [880.0, 880.0, 1320.0, 82.5, 660.0, 660.0];
    for (c, f) in names.into_iter().enumerate() {
        let from = c as f32 * 0.8;
        tone(&mut ch[c], rate, f, LINE_UP, from, from + 0.6);
    }
    for (from, to) in [(4.8, 5.8), (6.1, 6.4), (6.7, 7.0), (7.3, 7.6), (7.9, 9.9)] {
        tone(&mut ch[0], rate, 1000.0, LINE_UP, from, to);
    }
    tone(&mut ch[1], rate, 1000.0, LINE_UP, 4.8, 9.9);
    for c in &mut ch {
        tone(c, rate, 2000.0, LOWER, 10.2, 13.2);
    }
    ch
}

/// The voice clips (48 kHz, 16-bit, mono), cut from the owner's Voice Ident recordings,
/// each with 20 ms either side and 5 ms fades; one gain per recording, so its loudest
/// clip peaks at −10 dBFS. Stereo has its own recording (2026-12-19, a better cadence).
const VOICE: &[u8] = include_bytes!("../assets/ident_48k_s16.pcm");
const VOICE_RATE: u32 = 48_000;

/// Where each clip lies in [`VOICE`] (start, length, in samples).
#[derive(Clone, Copy)]
enum Clip {
    Mono,
    Channel(u8),
    /// The 5.1 names.
    Left2,
    Right2,
    Centre,
    Lfe,
    LeftSurround,
    RightSurround,
    /// The stereo recording: "Left channel, right channel, channel 1, channel 2".
    Stereo(u8),
}

fn clip_range(c: Clip) -> (usize, usize) {
    match c {
        Clip::Mono => (0, 25200),
        Clip::Channel(n) => [
            (25200, 35760),
            (60960, 41039),
            (101999, 42000),
            (143999, 39600),
            (183599, 42960),
            (226559, 43440),
        ][(n.clamp(1, 6) - 1) as usize],
        Clip::Left2 => (269999, 41520),
        Clip::Right2 => (311519, 36720),
        Clip::Centre => (348239, 31920),
        Clip::Lfe => (380159, 48720),
        Clip::LeftSurround => (428879, 47760),
        Clip::RightSurround => (476639, 44640),
        Clip::Stereo(n) => [(521279, 37440), (558719, 37920), (596639, 38400), (635039, 39360)]
            [(n.min(3)) as usize],
    }
}

/// Where each stereo clip starts in the owner's recording (48 kHz samples from the
/// first): the stereo ident keeps its spacing, which is its cadence.
const STEREO_AT: [usize; 4] = [0, 45120, 94080, 138720];

/// A clip at `rate` (Catmull-Rom resampling when that is not 48 kHz).
fn clip(c: Clip, rate: u32) -> Vec<f32> {
    let (start, len) = clip_range(c);
    let src: Vec<f32> = VOICE
        .as_chunks::<2>()
        .0
        .iter()
        .skip(start)
        .take(len)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
        .collect();
    if rate == VOICE_RATE || src.is_empty() {
        return src;
    }
    let step = VOICE_RATE as f64 / rate as f64;
    let out_len = (src.len() as f64 / step).floor() as usize;
    let get = |i: isize| src[i.clamp(0, src.len() as isize - 1) as usize];
    (0..out_len)
        .map(|n| {
            let x = n as f64 * step;
            let i = x.floor() as isize;
            let t = (x - i as f64) as f32;
            let (p0, p1, p2, p3) = (get(i - 1), get(i), get(i + 1), get(i + 2));
            p1 + 0.5
                * t
                * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)))
        })
        .collect()
}

/// The ident: names first, then numbers, each clip on its own channel only, 0.35 s
/// apart, with 1.5 s before it starts again.
fn ident(channels: usize, rate: u32) -> Vec<Vec<f32>> {
    if channels == 2 {
        return stereo_ident(rate);
    }
    let mut order: Vec<(Clip, usize)> = match channels {
        1 => vec![(Clip::Mono, 0)],
        6 => vec![
            (Clip::Left2, 0),
            (Clip::Right2, 1),
            (Clip::Centre, 2),
            (Clip::Lfe, 3),
            (Clip::LeftSurround, 4),
            (Clip::RightSurround, 5),
        ],
        _ => Vec::new(),
    };
    order.extend((0..channels.min(6)).map(|c| (Clip::Channel(c as u8 + 1), c)));
    let gap = at(rate, 0.35);
    let clips: Vec<(Vec<f32>, usize)> = order.into_iter().map(|(c, ch)| (clip(c, rate), ch)).collect();
    let len = clips.iter().map(|(c, _)| c.len() + gap).sum::<usize>() + at(rate, 1.5);
    let mut out = vec![vec![0.0; len]; channels];
    let mut pos = 0;
    for (c, ch) in clips {
        out[ch][pos..pos + c.len()].copy_from_slice(&c);
        pos += c.len() + gap;
    }
    out
}

/// Stereo: the owner's recording as spoken, left channel then right channel, then
/// channel 1 and 2, each clip on its own channel, with 1.5 s before it starts again.
fn stereo_ident(rate: u32) -> Vec<Vec<f32>> {
    let place = |at: usize| (at as f64 * rate as f64 / VOICE_RATE as f64).round() as usize;
    let clips: Vec<(Vec<f32>, usize, usize)> = (0..4u8)
        .map(|n| (clip(Clip::Stereo(n), rate), usize::from(n % 2), place(STEREO_AT[n as usize])))
        .collect();
    let len = clips.iter().map(|(c, _, at)| at + c.len()).max().unwrap_or(0) + at(rate, 1.5);
    let mut out = vec![vec![0.0; len]; 2];
    for (c, ch, at) in clips {
        out[ch][at..at + c.len()].copy_from_slice(&c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn peak(b: &[f32]) -> f32 {
        b.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    #[test]
    fn mono_tone_is_line_up_level_and_loops_without_a_step() {
        for rate in [44_100, 48_000] {
            let b = &test_buffers(TestSignal::Tone, 1, rate)[0];
            assert!((peak(b) - LINE_UP).abs() < 1e-3, "{rate}: {}", peak(b));
            // The sample after the last is the first again: whole cycles.
            let next = LINE_UP * (TAU * 1000.0 * b.len() as f32 / rate as f32).sin();
            assert!((next - b[0]).abs() < 1e-3, "{rate}: {next} vs {}", b[0]);
            let jump = (b[0] - b[b.len() - 1]).abs();
            let step = LINE_UP * TAU * 1000.0 / rate as f32;
            assert!(jump <= step * 1.01, "{rate}: seam jump {jump}");
        }
    }

    #[test]
    fn glits_breaks_left_once_and_right_twice() {
        let rate = 48_000;
        let b = test_buffers(TestSignal::Tone, 2, rate);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].len(), 4 * rate as usize);
        let quiet = |c: &[f32], s: f32| peak(&c[at(rate, s)..at(rate, s + 0.2)]) < 1e-6;
        assert!(quiet(&b[0], 3.77) && !quiet(&b[0], 0.27));
        assert!(quiet(&b[1], 0.27) && quiet(&b[1], 0.77) && !quiet(&b[1], 0.52));
        assert!((peak(&b[0]) - LINE_UP).abs() < 1e-3);
    }

    #[test]
    fn blits_names_each_channel_in_turn() {
        let rate = 48_000;
        let b = test_buffers(TestSignal::Tone, 6, rate);
        assert_eq!(b.len(), 6);
        for (c, buf) in b.iter().enumerate() {
            let from = c as f32 * 0.8;
            let own = &buf[at(rate, from)..at(rate, from + 0.6)];
            assert!((peak(own) - LINE_UP).abs() < 2e-3, "channel {c}: {}", peak(own));
            let last = &buf[at(rate, 10.3)..at(rate, 13.1)];
            assert!((peak(last) - LOWER).abs() < 2e-3, "channel {c} at 2 kHz");
        }
        // Centre is quiet while left names itself.
        assert!(peak(&b[2][..at(rate, 0.6)]) < 1e-6);
    }

    #[test]
    fn ident_speaks_each_clip_on_its_own_channel_only() {
        for rate in [44_100, 48_000] {
            let b = test_buffers(TestSignal::Ident, 2, rate);
            let left = clip(Clip::Stereo(0), rate).len();
            // "Left channel" plays on the left; the right is silent meanwhile.
            assert!(peak(&b[0][..left]) > 0.05);
            assert!(peak(&b[1][..left]) < 1e-6);
            assert!(peak(&b[0]) <= 0.33, "peaks near −10 dBFS");
        }
        let six = test_buffers(TestSignal::Ident, 6, 48_000);
        assert!(six.iter().all(|c| peak(c) > 0.05), "every channel speaks");
    }
}
