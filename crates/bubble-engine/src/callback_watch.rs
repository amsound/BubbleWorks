//! Tells from the timing of the device's callbacks whether the output must have run
//! short (B-112). cpal reports no output underruns on WASAPI, so on Windows this is the
//! only way Bubble learns the device ran dry; on macOS it stands beside CoreAudio's own
//! overload notice (reported as an xrun).
//!
//! Pure arithmetic on numbers the callback already has (its arrival time, the frames it
//! asks for, cpal's playback instant), so it is tested with made-up timings. It runs on
//! the audio thread: no allocation, no locks, a few integer operations per callback.
//!
//! What cpal 0.18 hands the callback, by backend:
//!
//! * **WASAPI** (shared mode, event driven). Each callback is asked for exactly the free
//!   space of the shared buffer: `GetBufferSize() − GetCurrentPadding()`. The engine
//!   (audiodg) takes one device period (usually 10 ms) from that buffer at each of its
//!   passes and signals Bubble; the buffer holds a little over two periods by default
//!   (more with a fixed buffer size set). The stream starts empty (cpal writes nothing
//!   before `Start`), so the first callback asks for the whole buffer. A callback asking
//!   for the whole buffer again means it was empty: an engine pass found less than a
//!   period and played silence for the rest. `playback` is `callback + (frames written −
//!   device position) / rate + stream latency`, with `callback` the QPC time paired with
//!   that position, and the device position "increments at a uniform rate" after Start
//!   (Microsoft's IAudioClock documentation), so from one callback to the next `playback`
//!   moves on by exactly the frames last written, until the position passes everything
//!   written (the queue is empty all the way to the speaker): then `playback` jumps ahead.
//! * **CoreAudio**. Every callback asks for the device's IO buffer size (fixed);
//!   `callback` is the IO cycle's `mHostTime` (on the device's own timeline, not the
//!   moment the callback ran) and `playback` is that plus the buffer and safety offset.
//!   When an IO cycle overloads, the HAL skips ahead, and the next timestamp jumps by
//!   more than the frames last delivered.
//!
//! So, "starved" (an audible gap, counted as a dropout while a voice plays):
//!
//! * On a backend whose callbacks vary in size (WASAPI): the callback asked for the whole
//!   buffer (its size learnt from the first callbacks). When the buffer is an exact
//!   multiple of the usual callback, the buffer can also run exactly empty at a pass
//!   without a gap yet; then the callback must also have come at least a period after
//!   the buffer would have lasted. A skip in `playback` alone is *not* taken as starved
//!   there: on WASAPI it is a QPC time plus `(written − position)`, so the jitter of the
//!   device position (USB devices step by about 1 ms, Bluetooth more, a stale position
//!   now and then) goes straight into it. It is counted as a "position jump" (logged).
//! * On a fixed-size backend (CoreAudio): the playback timeline skipped, this callback's
//!   first frame playing later than the previous callback's last frame ended, by more
//!   than a quarter of the usual callback (at least 1 ms). Its timestamps come from the
//!   HAL's sample clock, so noise is far smaller; a real skip is a whole IO cycle.
//!
//! The largest skip in callbacks judged fine is kept too, so the logs show the noise
//! level each device really has.
//!
//! And "late but absorbed" (log only, a counter): on WASAPI, more than half the buffer
//! beyond one period had drained; elsewhere, the callback came half a buffer later than
//! the previous buffer lasted.
//!
//! Not judged: the first half second of a stream (it starts empty, and the first passes
//! are irregular on both backends: silence then anyway). A gap of more than two seconds
//! starts the learning again: with a voice playing it is the worst gap of a show (a
//! machine-wide stall) and counts as a dropout; with nothing playing it is logged (the
//! computer slept, or the system stopped the stream).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Two reports of a device running short this close together (ms) are one event, kept
/// for the whole device (every stream of the process on it): CoreAudio's overload
/// notice, the same notice heard by each stream, and the timeline skip the overload
/// leaves. The skip shows at the next callback (at most one buffer, 43 ms at 2048
/// frames), and the notice comes through CoreAudio's listener thread, which can be held
/// up behind other notices; a quarter second covers both, and two real overloads that
/// close are one stretch of trouble to the ear anyway.
pub(crate) const SAME_EVENT_MS: u64 = 250;

/// Claims the moment `now_ms` in `last` unless an event within `window_ms` of it is
/// there already. True when this is a new event. One compare-and-swap, never a loop: if
/// another thread claimed meanwhile, that claim stands and this is the same event.
/// Real-time safe.
pub(crate) fn claim_event(last: &AtomicU64, now_ms: u64, window_ms: u64) -> bool {
    let cur = last.load(Relaxed);
    if cur != 0 && cur.abs_diff(now_ms) < window_ms {
        return false;
    }
    last.compare_exchange(cur, now_ms, Relaxed, Relaxed).is_ok()
}

/// CoreAudio overload notices this soon after a stream is made are its start-up (one
/// comes about 20 ms after play as a matter of course, while silent): not counted.
pub(crate) const OVERLOAD_START_MS: u64 = 1000;

/// What a CoreAudio overload notice is taken for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum Overload {
    /// In the stream's first second: logged, not counted.
    StartUp,
    /// Already counted on this device (another stream heard it, or the timeline skip it
    /// left was counted first): ignored.
    Repeat,
    /// Nothing was playing on the device: logged, not counted.
    Silent,
    /// A dropout.
    Counted,
}

/// Judges an overload notice at `now_ms` for a stream made at `started_ms`.
/// `device_last` is the device's last counted event (shared by its streams);
/// `device_playing` whether any stream on the device was playing then (a silent
/// stream's notice must not swallow a playing one's). Real-time safe.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn judge_overload(
    now_ms: u64,
    started_ms: u64,
    device_last: &AtomicU64,
    device_playing: bool,
) -> Overload {
    if now_ms.saturating_sub(started_ms) < OVERLOAD_START_MS {
        return Overload::StartUp;
    }
    if !device_playing {
        return Overload::Silent;
    }
    if !claim_event(device_last, now_ms, SAME_EVENT_MS) {
        return Overload::Repeat;
    }
    Overload::Counted
}

/// What a callback's verdict means for the count, given whether a voice was playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Heard {
    Nothing,
    Late { interval_ns: u64 },
    /// The playback position jumped on a WASAPI-like device: noise, logged.
    Jumped { skip_ns: u64 },
    /// The device ran dry with a voice playing: a dropout (once claimed for the device).
    Starved {
        interval_ns: u64,
        frames: u32,
        skip_ns: u64,
    },
    /// The device ran dry with nothing playing: logged.
    StarvedSilent,
    /// No callback for over two seconds with a voice playing: a dropout.
    Stall { gap_ns: u64 },
    /// The same with nothing playing (sleep): logged.
    Pause,
}

/// Turns a verdict into what was heard.
pub(crate) fn heard(v: Verdict, playing: bool) -> Heard {
    match v {
        Verdict::Warmup | Verdict::Fine | Verdict::Starved { first: false, .. } => Heard::Nothing,
        Verdict::Late { interval_ns, .. } => Heard::Late { interval_ns },
        Verdict::Jumped { skip_ns } => Heard::Jumped { skip_ns },
        Verdict::Starved {
            first: true,
            interval_ns,
            frames,
            skip_ns,
        } => {
            if playing {
                Heard::Starved {
                    interval_ns,
                    frames,
                    skip_ns,
                }
            } else {
                Heard::StarvedSilent
            }
        }
        Verdict::Paused { gap_ns } => {
            if playing {
                Heard::Stall { gap_ns }
            } else {
                Heard::Pause
            }
        }
    }
}

/// A callback gap longer than this is a pause (sleep, a stopped stream), not a dropout.
pub(crate) const PAUSE_NS: u64 = 2_000_000_000;
/// Callbacks in the first this long of a stream (or after a pause) only learn sizes.
const WARMUP_NS: u64 = 500_000_000;
/// ... and at least this many of them.
const WARMUP_CALLBACKS: u32 = 4;
/// Callbacks over which the usual size is learnt again (a device can change its buffer).
const WINDOW: u32 = 256;
/// The least timeline skip counted, whatever the callback size.
const MIN_SKIP_NS: u64 = 1_000_000;

/// What one callback says about the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Still learning (start of a stream, or after a pause).
    Warmup,
    Fine,
    /// Came late, but the buffer held: nothing was heard.
    Late { interval_ns: u64, frames: u32 },
    /// WASAPI-like device: the playback timeline moved on by more than the frames last
    /// written, but the buffer did not empty: the device position's noise.
    Jumped { skip_ns: u64 },
    /// The device ran dry before this callback: a gap was heard. `first` for the first
    /// callback of a run of starved ones (one dropout per run).
    Starved {
        first: bool,
        interval_ns: u64,
        frames: u32,
        skip_ns: u64,
    },
    /// No callback for longer than [`PAUSE_NS`].
    Paused { gap_ns: u64 },
}

#[derive(Clone, Copy, Debug)]
struct Prev {
    arrival_ns: u64,
    frames: u32,
    playback_ns: Option<u64>,
}

/// The state of one stream's watch. Lives in the stream's callback.
#[derive(Debug)]
pub(crate) struct CallbackWatch {
    rate: u64,
    prev: Option<Prev>,
    warming: bool,
    warm_from: u64,
    warm_count: u32,
    /// The usual callback size (the least lately).
    usual: u32,
    /// The largest callback: on WASAPI, the whole buffer.
    full: u32,
    win_min: u32,
    win_count: u32,
    starving: bool,
    /// Callback sizes vary with how empty the buffer is (WASAPI): settled at the end
    /// of the learning, so a fixed-size device that later changes its buffer is not
    /// taken for one.
    vary: bool,
    /// The largest timeline skip in callbacks judged fine this window, and the last
    /// window's, ready to be published.
    noise_ns: u64,
    noise_ready: Option<u64>,
}

impl CallbackWatch {
    pub(crate) fn new(sample_rate: u32) -> Self {
        CallbackWatch {
            rate: sample_rate.max(1) as u64,
            prev: None,
            warming: true,
            warm_from: 0,
            warm_count: 0,
            usual: 0,
            full: 0,
            win_min: u32::MAX,
            win_count: 0,
            starving: false,
            vary: false,
            noise_ns: 0,
            noise_ready: None,
        }
    }

    /// Frames' duration in nanoseconds.
    fn dur(&self, frames: u64) -> u64 {
        frames * 1_000_000_000 / self.rate
    }

    /// The largest timeline skip in fine callbacks over the last window of callbacks,
    /// once per window. Real-time safe.
    pub(crate) fn take_window_noise(&mut self) -> Option<u64> {
        self.noise_ready.take()
    }

    /// The whole buffer, once learnt (0 before).
    pub(crate) fn buffer_frames(&self) -> u32 {
        if self.warming { 0 } else { self.full }
    }

    /// The usual callback size, once learnt (0 before).
    pub(crate) fn usual_frames(&self) -> u32 {
        if self.warming { 0 } else { self.usual }
    }

    fn start_learning(&mut self, arrival_ns: u64, frames: u32) {
        self.warming = true;
        self.warm_from = arrival_ns;
        self.warm_count = 1;
        self.usual = frames;
        self.full = frames;
        self.starving = false;
    }

    /// Whether callbacks vary in size enough to say how full the buffer was (WASAPI).
    fn sizes_vary(&self) -> bool {
        self.full as u64 * 2 >= self.usual as u64 * 3
    }

    /// Whether the whole buffer is (about) a whole number of usual callbacks.
    fn full_is_multiple(&self) -> bool {
        let usual = self.usual.max(1);
        let k = (self.full + usual / 2) / usual;
        let tolerance = (usual / 100).max(2);
        k >= 2 && self.full.abs_diff(k * usual) <= tolerance
    }

    /// One callback: when it ran (nanoseconds on any steady clock), how many frames it
    /// is asked for, and cpal's playback instant for its first frame (nanoseconds).
    pub(crate) fn observe(
        &mut self,
        arrival_ns: u64,
        frames: u32,
        playback_ns: Option<u64>,
    ) -> Verdict {
        if frames == 0 {
            return Verdict::Fine;
        }
        let now = Prev {
            arrival_ns,
            frames,
            playback_ns,
        };
        let Some(prev) = self.prev.replace(now) else {
            self.start_learning(arrival_ns, frames);
            return Verdict::Warmup;
        };
        let interval_ns = arrival_ns.saturating_sub(prev.arrival_ns);
        // How much later this callback's first frame plays than the last one's end.
        let skip_ns = match (prev.playback_ns, playback_ns) {
            (Some(a), Some(b)) => b.saturating_sub(a + self.dur(prev.frames as u64)),
            _ => 0,
        };
        // On a varying-size device (WASAPI) the playback skip carries the position's
        // noise, so only the time between callbacks says the device paused.
        if interval_ns > PAUSE_NS || (!self.vary && skip_ns > PAUSE_NS) {
            self.start_learning(arrival_ns, frames);
            return Verdict::Paused {
                gap_ns: interval_ns.max(skip_ns),
            };
        }
        if self.warming {
            self.warm_count += 1;
            self.usual = self.usual.min(frames);
            self.full = self.full.max(frames);
            if self.warm_count >= WARMUP_CALLBACKS
                && arrival_ns.saturating_sub(self.warm_from) >= WARMUP_NS
            {
                self.warming = false;
                self.vary = self.sizes_vary();
                self.win_min = u32::MAX;
                self.win_count = 0;
            }
            return Verdict::Warmup;
        }

        let vary = self.vary;
        let skipped = skip_ns > (self.dur(self.usual as u64) / 4).max(MIN_SKIP_NS);
        // When the buffer is a whole number of periods, a full-buffer request may be a
        // clean drain: it needs either the time (a period past what the buffer lasts,
        // from the last callback) or the playback timeline confirming the gap (the time
        // alone misses a gap after a late callback, which shortened the interval).
        let emptied = vary
            && frames >= self.full
            && (!self.full_is_multiple()
                || skipped
                || interval_ns
                    >= self.dur((self.full + self.usual - self.usual / 8) as u64));
        if vary {
            self.full = self.full.max(frames);
        }
        self.win_min = self.win_min.min(frames);
        self.win_count += 1;
        if self.win_count >= WINDOW {
            self.usual = self.win_min;
            if !vary {
                self.full = self.usual;
            }
            self.win_min = u32::MAX;
            self.win_count = 0;
            self.noise_ready = Some(self.noise_ns);
            self.noise_ns = 0;
        }

        // WASAPI-like: only the emptied buffer tells; a skip alone is position noise.
        let starved = if vary { emptied } else { skipped };
        if starved {
            let first = !self.starving;
            self.starving = true;
            return Verdict::Starved {
                first,
                interval_ns,
                frames,
                skip_ns,
            };
        }
        self.starving = false;
        if vary && skipped {
            return Verdict::Jumped { skip_ns };
        }
        self.noise_ns = self.noise_ns.max(skip_ns);
        let late = if vary {
            frames > self.usual && frames as u64 * 2 >= self.usual as u64 + self.full as u64
        } else {
            interval_ns * 2 >= self.dur(prev.frames as u64) * 3
        };
        if late {
            Verdict::Late {
                interval_ns,
                frames,
            }
        } else {
            Verdict::Fine
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const RATE: u32 = 48_000;

    fn dur(frames: u32) -> u64 {
        frames as u64 * 1_000_000_000 / RATE as u64
    }

    /// A WASAPI-like device: a shared buffer of `buffer` frames, an engine pass every
    /// `period` frames; each callback is asked for the free space. Keeps cpal's
    /// `playback` as the device does: on a continuous timeline unless the queue ran out.
    struct Wasapi {
        watch: CallbackWatch,
        t: u64,
        playback: u64,
        last_frames: u32,
    }

    impl Wasapi {
        fn new() -> Self {
            Wasapi {
                watch: CallbackWatch::new(RATE),
                t: 0,
                playback: 30 * MS,
                last_frames: 0,
            }
        }

        /// A callback `after` ns after the last, asked for `frames`; `gap` ns of silence
        /// went out before it (0 when the queue held).
        fn call(&mut self, after: u64, frames: u32, gap: u64) -> Verdict {
            self.t += after;
            if self.last_frames > 0 {
                self.playback += dur(self.last_frames) + gap;
            }
            self.last_frames = frames;
            self.watch.observe(self.t, frames, Some(self.playback))
        }

        /// Starts the stream and runs it on time past the warm-up.
        fn started(buffer: u32, period: u32) -> Self {
            let mut w = Wasapi::new();
            assert_eq!(w.call(0, buffer, 0), Verdict::Warmup);
            for _ in 0..60 {
                let v = w.call(dur(period), period, 0);
                assert!(matches!(v, Verdict::Warmup | Verdict::Fine), "{v:?}");
            }
            assert_eq!(w.call(dur(period), period, 0), Verdict::Fine);
            w
        }
    }

    #[test]
    fn wasapi_on_time_is_fine_and_learns_the_buffer() {
        let mut w = Wasapi::started(1056, 480);
        for _ in 0..1000 {
            assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        }
        assert_eq!(w.watch.buffer_frames(), 1056);
        assert_eq!(w.watch.usual_frames(), 480);
    }

    #[test]
    fn wasapi_jitter_and_rounding_are_fine() {
        let mut w = Wasapi::started(1056, 480);
        // Wakes a few ms late or early; the odd 528-frame callback (rounding).
        for (after, frames) in [(13 * MS, 480), (7 * MS, 480), (dur(528), 528), (dur(432), 480)] {
            assert_eq!(w.call(after, frames, 0), Verdict::Fine);
        }
    }

    #[test]
    fn wasapi_one_missed_pass_is_late_but_absorbed() {
        let mut w = Wasapi::started(1056, 480);
        let v = w.call(20 * MS, 960, 0);
        assert_eq!(
            v,
            Verdict::Late {
                interval_ns: 20 * MS,
                frames: 960
            }
        );
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
    }

    #[test]
    fn wasapi_an_empty_buffer_is_starved_once_per_run() {
        let mut w = Wasapi::started(1056, 480);
        let v = w.call(31 * MS, 1056, 0);
        assert!(
            matches!(v, Verdict::Starved { first: true, frames: 1056, .. }),
            "{v:?}"
        );
        // Still empty at the next: the same run, not a second dropout.
        assert!(matches!(
            w.call(31 * MS, 1056, 0),
            Verdict::Starved { first: false, .. }
        ));
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        // A new run later counts again.
        assert!(matches!(
            w.call(40 * MS, 1056, 0),
            Verdict::Starved { first: true, .. }
        ));
    }

    #[test]
    fn wasapi_queue_run_out_skips_the_timeline() {
        let mut w = Wasapi::started(1056, 480);
        // Held up long enough for the device to play past all that was written.
        let v = w.call(60 * MS, 1056, 25 * MS);
        assert!(
            matches!(v, Verdict::Starved { first: true, skip_ns, .. } if skip_ns == 25 * MS),
            "{v:?}"
        );
    }

    #[test]
    fn wasapi_buffer_a_whole_number_of_periods_needs_the_time_too() {
        // 960 = 2 × 480: the buffer can run exactly empty at a pass with nothing lost.
        let mut w = Wasapi::started(960, 480);
        assert!(matches!(w.call(25 * MS, 960, 0), Verdict::Late { .. }));
        assert!(matches!(w.call(dur(480), 480, 0), Verdict::Fine));
        // A whole period later than the buffer lasted: an engine pass found it empty.
        assert!(matches!(
            w.call(30 * MS, 960, 0),
            Verdict::Starved { first: true, .. }
        ));
    }

    #[test]
    fn wasapi_whole_periods_gap_after_a_late_callback_counts() {
        let mut w = Wasapi::started(960, 480);
        // A callback 6 ms late (the buffer held)...
        assert_eq!(w.call(16 * MS, 480, 0), Verdict::Fine);
        // ... then the buffer empties sooner after it than a whole buffer plus a period:
        // the time alone cannot tell, the timeline's skip does.
        let v = w.call(24 * MS, 960, 4 * MS);
        assert!(
            matches!(v, Verdict::Starved { first: true, skip_ns, .. } if skip_ns == 4 * MS),
            "{v:?}"
        );
        // Without the skip it stays late (a clean drain is possible).
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        assert!(matches!(w.call(24 * MS, 960, 0), Verdict::Late { .. }));
    }

    #[test]
    fn wasapi_a_huge_position_jump_is_not_a_pause() {
        let mut w = Wasapi::started(1056, 480);
        // A stale position makes the timeline leap 3 s on an on-time callback.
        let v = w.call(dur(480), 480, 3_000 * MS);
        assert_eq!(v, Verdict::Jumped { skip_ns: 3_000 * MS });
        assert_eq!(heard(v, true), Heard::Jumped { skip_ns: 3_000 * MS });
        // What it learnt stands: the buffer is still known, an empty one still counts.
        assert_eq!(w.watch.buffer_frames(), 1056);
        assert!(matches!(
            w.call(31 * MS, 1056, 0),
            Verdict::Starved { first: true, .. }
        ));
    }

    #[test]
    fn wasapi_large_fixed_buffer() {
        // A fixed buffer of 2048 frames, still a 10 ms period.
        let mut w = Wasapi::started(2048, 480);
        assert_eq!(w.call(20 * MS, 960, 0), Verdict::Fine);
        assert!(matches!(w.call(30 * MS, 1440, 0), Verdict::Late { .. }));
        assert!(matches!(
            w.call(45 * MS, 2048, 0),
            Verdict::Starved { first: true, .. }
        ));
    }

    /// A CoreAudio-like device: fixed callbacks; `playback` on the device timeline.
    struct Core {
        watch: CallbackWatch,
        t: u64,
        playback: u64,
        frames: u32,
        last_frames: u32,
    }

    impl Core {
        fn started(frames: u32) -> Self {
            let mut c = Core {
                watch: CallbackWatch::new(RATE),
                t: 0,
                playback: 0,
                frames,
                last_frames: 0,
            };
            assert_eq!(c.call(0, 0), Verdict::Warmup);
            for _ in 0..60 {
                let v = c.call(dur(frames), 0);
                assert!(matches!(v, Verdict::Warmup | Verdict::Fine), "{v:?}");
            }
            assert_eq!(c.call(dur(frames), 0), Verdict::Fine);
            c
        }

        /// A callback `after` ns after the last; the timeline moves on by the frames
        /// last delivered plus `skip`.
        fn call(&mut self, after: u64, skip: u64) -> Verdict {
            if self.last_frames > 0 {
                self.playback += dur(self.last_frames) + skip;
            }
            self.last_frames = self.frames;
            self.t += after;
            self.watch.observe(self.t, self.frames, Some(self.playback))
        }
    }

    #[test]
    fn coreaudio_steady_and_jitter_are_fine() {
        let mut c = Core::started(512);
        for i in 0..1000u64 {
            // The IO thread wakes up to ±2 ms off; timeline noise of a few µs.
            let jitter = (i % 5) * 1_000_000;
            let after = dur(512) + jitter - 2 * MS;
            assert_eq!(c.call(after, (i % 3) * 1_000), Verdict::Fine, "at {i}");
        }
        assert_eq!(c.watch.buffer_frames(), 512);
    }

    #[test]
    fn coreaudio_overload_skips_the_timeline() {
        let mut c = Core::started(512);
        let v = c.call(dur(512) * 2, dur(512));
        assert!(
            matches!(v, Verdict::Starved { first: true, frames: 512, .. }),
            "{v:?}"
        );
        assert_eq!(c.call(dur(512), 0), Verdict::Fine);
    }

    #[test]
    fn coreaudio_late_without_a_skip_is_absorbed() {
        let mut c = Core::started(512);
        let v = c.call(dur(512) * 8 / 5, 0);
        assert!(matches!(v, Verdict::Late { frames: 512, .. }), "{v:?}");
        // The next comes sooner to catch up: fine.
        assert_eq!(c.call(dur(512) * 2 / 5, 0), Verdict::Fine);
    }

    #[test]
    fn a_bigger_buffer_later_is_not_late() {
        let mut c = Core::started(512);
        c.frames = 1024;
        // The next callback is due when the last (512) has played...
        assert_eq!(c.call(dur(512), 0), Verdict::Fine);
        // ... and then every 1024.
        for _ in 0..300 {
            assert_eq!(c.call(dur(1024), 0), Verdict::Fine);
        }
    }

    #[test]
    fn the_start_is_never_counted() {
        let mut w = Wasapi::new();
        assert_eq!(w.call(0, 1056, 0), Verdict::Warmup);
        // Irregular first passes, even a skip, within the first half second.
        assert_eq!(w.call(40 * MS, 1056, 20 * MS), Verdict::Warmup);
        assert_eq!(w.call(MS, 480, 0), Verdict::Warmup);
        // Learning lasts half a second from the first callback, then counts.
        while w.t < 500 * MS {
            assert_eq!(w.call(dur(480), 480, 0), Verdict::Warmup);
        }
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        assert_eq!(w.watch.buffer_frames(), 1056);
    }

    #[test]
    fn a_sleep_is_a_pause_then_learning_again() {
        let mut w = Wasapi::started(1056, 480);
        let v = w.call(30_000 * MS, 1056, 30_000 * MS);
        assert!(matches!(v, Verdict::Paused { .. }), "{v:?}");
        assert_eq!(w.watch.buffer_frames(), 0);
        // The first callbacks after waking are not counted.
        assert_eq!(w.call(35 * MS, 1056, 0), Verdict::Warmup);
        for _ in 0..60 {
            w.call(dur(480), 480, 0);
        }
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        assert_eq!(w.watch.buffer_frames(), 1056);
    }

    #[test]
    fn without_timestamps_frames_still_tell() {
        let mut w = CallbackWatch::new(RATE);
        let mut t = 0;
        w.observe(t, 1056, None);
        for _ in 0..60 {
            t += dur(480);
            w.observe(t, 480, None);
        }
        t += 31 * MS;
        assert!(matches!(
            w.observe(t, 1056, None),
            Verdict::Starved { first: true, skip_ns: 0, .. }
        ));
    }

    #[test]
    fn one_event_is_claimed_once() {
        let last = AtomicU64::new(0);
        assert!(claim_event(&last, 5_000, SAME_EVENT_MS));
        // The other report of the same moment, before or after.
        assert!(!claim_event(&last, 5_060, SAME_EVENT_MS));
        assert!(!claim_event(&last, 4_950, SAME_EVENT_MS));
        assert!(claim_event(&last, 5_300, SAME_EVENT_MS));
        assert_eq!(last.load(Relaxed), 5_300);
    }

    #[test]
    fn overloads_at_stream_start_are_not_counted() {
        let device = AtomicU64::new(0);
        // About 20 ms after play, and anywhere in the first second.
        assert_eq!(judge_overload(10_020, 10_000, &device, true), Overload::StartUp);
        assert_eq!(judge_overload(10_999, 10_000, &device, true), Overload::StartUp);
        // A start-up notice claims nothing: the first real one counts.
        assert_eq!(judge_overload(11_000, 10_000, &device, true), Overload::Counted);
        // A stream remade (a rebuild) starts its own window.
        assert_eq!(judge_overload(20_100, 20_000, &device, true), Overload::StartUp);
    }

    #[test]
    fn one_overload_heard_by_two_streams_counts_once() {
        let device = AtomicU64::new(0);
        assert_eq!(judge_overload(5_000, 0, &device, true), Overload::Counted);
        assert_eq!(judge_overload(5_001, 0, &device, true), Overload::Repeat);
        // A notice held up behind others is still the same event.
        assert_eq!(judge_overload(5_200, 0, &device, true), Overload::Repeat);
        // Another overload later.
        assert_eq!(judge_overload(5_400, 0, &device, true), Overload::Counted);
    }

    #[test]
    fn an_overload_with_nothing_playing_on_the_device_is_logged_only() {
        let device = AtomicU64::new(0);
        assert_eq!(judge_overload(5_000, 0, &device, false), Overload::Silent);
        // It claims nothing: a playing stream's report of the same moment still counts.
        assert_eq!(device.load(Relaxed), 0);
        assert!(claim_event(&device, 5_010, SAME_EVENT_MS));
    }

    #[test]
    fn a_silent_streams_notice_does_not_swallow_a_playing_ones() {
        // Two streams on one device: A silent, B playing. Playing is judged for the
        // device, so whichever stream's notice comes first, the overload counts once.
        let device = AtomicU64::new(0);
        let device_playing = true;
        assert_eq!(judge_overload(5_000, 0, &device, device_playing), Overload::Counted);
        assert_eq!(judge_overload(5_002, 0, &device, device_playing), Overload::Repeat);
    }

    #[test]
    fn an_overload_and_its_timeline_skip_count_once_on_the_device() {
        let device = AtomicU64::new(0);
        // The skip seen first, by any engine on the device...
        assert!(claim_event(&device, 5_000, SAME_EVENT_MS));
        assert_eq!(judge_overload(5_120, 0, &device, true), Overload::Repeat);
        // ... or the notice first, then the skip.
        assert_eq!(judge_overload(8_000, 0, &device, true), Overload::Counted);
        assert!(!claim_event(&device, 8_030, SAME_EVENT_MS));
    }

    #[test]
    fn wasapi_position_jitter_is_a_jump_not_a_dropout() {
        let mut w = Wasapi::started(1056, 480);
        // A stale or stepping device position: the timeline seems to skip 3 ms though
        // the callback was on time and the buffer held.
        let v = w.call(dur(480), 480, 3_000_000);
        assert_eq!(v, Verdict::Jumped { skip_ns: 3_000_000 });
        assert_eq!(heard(v, true), Heard::Jumped { skip_ns: 3_000_000 });
        // Smaller steps (a USB device's ~1 ms) are only noise.
        assert_eq!(w.call(dur(480), 480, 1_000_000), Verdict::Fine);
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
        // A late callback with a jump: still not starved while the buffer held.
        assert!(matches!(w.call(20 * MS, 960, 3 * MS), Verdict::Jumped { .. }));
    }

    #[test]
    fn the_noise_in_fine_callbacks_is_kept_per_window() {
        let mut w = Wasapi::started(1056, 480);
        let mut noise = None;
        for i in 0..(2 * WINDOW) {
            // Small wobble, under the jump threshold.
            let wobble = if i == 10 { 400_000 } else { 50_000 };
            assert_eq!(w.call(dur(480), 480, wobble), Verdict::Fine);
            noise = noise.or(w.watch.take_window_noise());
        }
        assert_eq!(noise, Some(400_000));
    }

    #[test]
    fn a_long_gap_while_playing_is_a_dropout() {
        let mut w = Wasapi::started(1056, 480);
        let v = w.call(2_600 * MS, 1056, 2_500 * MS);
        assert!(matches!(v, Verdict::Paused { .. }), "{v:?}");
        // A machine-wide stall with a voice playing: the worst gap of the show.
        assert!(matches!(heard(v, true), Heard::Stall { gap_ns } if gap_ns >= 2_500 * MS));
        // The computer asleep, nothing playing: a note.
        assert_eq!(heard(v, false), Heard::Pause);
    }

    #[test]
    fn running_dry_in_silence_is_not_a_dropout() {
        let mut w = Wasapi::started(1056, 480);
        let v = w.call(31 * MS, 1056, 0);
        assert_eq!(heard(v, false), Heard::StarvedSilent);
        assert!(matches!(heard(v, true), Heard::Starved { frames: 1056, .. }));
        // The rest of a run is nothing new.
        let v = w.call(31 * MS, 1056, 0);
        assert_eq!(heard(v, true), Heard::Nothing);
    }

    #[test]
    fn an_empty_callback_changes_nothing() {
        let mut w = Wasapi::started(1056, 480);
        assert_eq!(w.watch.observe(w.t + MS, 0, None), Verdict::Fine);
        assert_eq!(w.call(dur(480), 480, 0), Verdict::Fine);
    }
}
