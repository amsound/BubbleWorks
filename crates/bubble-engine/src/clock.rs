//! One clock for the whole process, so a moment stamped on the audio thread (a dropout,
//! a stream's handover) can be set against one stamped elsewhere (a Play) without the
//! audio thread doing more than read the time.
//!
//! The origin is set off the audio thread ([`crate::Engine::new`], [`crate::Streamer::new`])
//! before any callback runs; there, reading it is one atomic load.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

static ORIGIN: OnceLock<Instant> = OnceLock::new();

/// The clock's zero. Sets it on first use (never first used on the audio thread).
pub fn origin() -> Instant {
    *ORIGIN.get_or_init(Instant::now)
}

/// Milliseconds since the origin, at least 1 (0 is kept for "never" in atomics).
/// Real-time safe once the origin is set; 1 before then.
pub fn now_ms() -> u64 {
    ORIGIN
        .get()
        .map_or(1, |o| (o.elapsed().as_millis() as u64).max(1))
}

/// Milliseconds since the origin of `t` (at least 1).
pub fn ms_of(t: Instant) -> u64 {
    (t.saturating_duration_since(origin()).as_millis() as u64).max(1)
}

/// The moment `ms` (as from [`now_ms`]) names.
pub fn instant(ms: u64) -> Instant {
    origin() + Duration::from_millis(ms)
}
