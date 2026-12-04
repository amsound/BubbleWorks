//! Helpers shared by the tests of this crate (compiled for tests only).

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

/// Runs `f` on its own thread and waits at most `limit` for it. A test that deadlocks or
/// hangs then fails with a message instead of stalling the whole run (the stuck thread is
/// left behind; the test process ends anyway). A panic inside `f` is passed on as it is.
pub(crate) fn with_watchdog<T: Send + 'static>(
    what: &str,
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name(format!("watched: {what}"))
        .spawn(move || {
            let _ = tx.send(f());
        })
        .expect("spawn the watched thread");
    match rx.recv_timeout(limit) {
        Ok(v) => {
            let _ = thread.join();
            v
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!("{what}: no answer within {limit:?} (a deadlock or a hang)")
        }
        Err(RecvTimeoutError::Disconnected) => match thread.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => unreachable!("the watched thread ended without a result"),
        },
    }
}

/// `BUBBLE_REPEAT=N` (default 1) runs a concurrency test N times in a row, to soak it on a
/// PC: `$env:BUBBLE_REPEAT = 200; cargo test -p bubble-core writer`. A test opts in by
/// calling `repeat(once)` with its body as a function.
pub(crate) fn repeat(once: fn()) {
    let n = std::env::var("BUBBLE_REPEAT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1);
    for i in 1..=n {
        if n > 1 {
            eprintln!("BUBBLE_REPEAT: run {i} of {n}");
        }
        once();
    }
}

/// A short 16-bit mono WAV file, as bytes: `frames` frames of a quiet tone at `rate` Hz.
/// Written by hand so the tests need no audio library and no fixture files.
pub(crate) fn wav_bytes(frames: u32, rate: u32) -> Vec<u8> {
    wav_bytes_channels(frames, rate, 1)
}

/// As [`wav_bytes`], with `channels` channels (the same tone on each).
pub(crate) fn wav_bytes_channels(frames: u32, rate: u32, channels: u16) -> Vec<u8> {
    let ch = channels as u32;
    let data_len = frames * 2 * ch;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&channels.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2 * ch).to_le_bytes());
    b.extend_from_slice(&(2 * channels).to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for n in 0..frames {
        let s = ((n as f32 * 440.0 / rate as f32 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
        for _ in 0..channels {
            b.extend_from_slice(&s.to_le_bytes());
        }
    }
    b
}
