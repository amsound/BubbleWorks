//! Counting and logging audio dropouts (B-112, B-123): what the engines counted since the
//! last look, each counted dropout as one log line with its kind, when it happened and
//! what was last started, so "I heard it at 14:32:10" can be matched; and the quieter
//! signs (late callbacks, a short handover from head to disk) as log lines of their own.
//!
//! Only audible dropouts count (the alert "Audio dropouts" and the soak):
//! the device running dry while a voice played (seen in the callback timing, or CoreAudio's
//! overload notice, or an xrun the system reported), and a long file read too late.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bubble_control::LastStart;
use bubble_engine::{
    Diagnostics, DropoutEvent, DropoutKind, EngineStatus, StreamEvent, StreamReport, clock,
};

use super::Core;
use crate::alerts::Event;

/// A handover from head to disk with less audio in hand than this is logged. The ring
/// is filled 4 s ahead and the head lasts 2 s, so the ring is normally full at the
/// handover; under a second in hand means the reader was well behind (or the play
/// started near the end of its head).
pub const SAFE_MARGIN: Duration = Duration::from_secs(1);
/// What was not heard is logged at most this often (late callbacks can come in runs).
const NOTES_EVERY: Duration = Duration::from_secs(10);

/// Audio health figures for this run (the soak's health line).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioHealth {
    /// Counted dropouts by kind: the device ran dry while playing as the callback timing
    /// shows; it stopped asking for audio for over 2 s while playing (stalled, or found
    /// stuck and reopened); CoreAudio overloads while playing; underruns the system
    /// reported; and long files read late.
    pub device_starved: u64,
    pub stalled: u64,
    pub overloads: u64,
    pub xruns: u64,
    pub disk_late: u64,
    /// Callbacks that came late but in time (nothing heard).
    pub late_callbacks: u64,
    /// The least audio in hand at a handover from head to disk this run.
    pub slowest_margin: Option<Duration>,
}

/// At most this many dropout lines a minute; the rest are counted in one line.
const LINES_A_MINUTE: u32 = 20;
/// At most this many disk stream lines a minute (many plays each a little behind).
const STREAM_LINES_A_MINUTE: u32 = 10;

/// What was last seen of one engine.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    /// Which engine (its status's address): a rebuilt engine starts from zero.
    engine: usize,
    d: Diagnostics,
    /// Where reading its dropout events got to.
    events: bubble_engine::EventMark,
    /// Found stuck and counted then: the stall its callback reports if it comes back
    /// before the stream is closed is the same gap, not counted again.
    stuck: Swallow,
}

/// Counts and events of one already counted stall still to be passed over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Swallow {
    count: u64,
    events: u64,
}

impl Swallow {
    /// Passes over what was already counted: takes up to the owed number of stall
    /// counts off `stalls_new`, and the owed stall events out of `events`.
    fn apply(&mut self, stalls_new: &mut u64, events: &mut Vec<DropoutEvent>) {
        let take = self.count.min(*stalls_new);
        *stalls_new -= take;
        self.count -= take;
        while self.events > 0 {
            let Some(at) = events.iter().position(|e| e.kind == DropoutKind::Stall) else {
                break;
            };
            events.remove(at);
            self.events -= 1;
        }
    }
}

/// What is logged now and then rather than at once: none of it was heard.
#[derive(Debug, Default)]
struct Notes {
    late: u64,
    late_worst_us: u64,
    jumps: u64,
    jump_worst_us: u64,
    noise_us: u64,
    silent_starves: u64,
    quiet_overloads: u64,
    quiet_overload_ms: Option<u64>,
    pauses: u64,
}

impl Notes {
    fn any(&self) -> bool {
        self.late + self.jumps + self.silent_starves + self.quiet_overloads + self.pauses > 0
    }
}

/// Dropout bookkeeping kept between looks.
#[derive(Debug, Default)]
pub struct DropoutWatch {
    seen: Vec<Seen>,
    notes: Notes,
    notes_logged: Option<Instant>,
    /// The minute dropout lines are being counted in, the lines logged in it, and the
    /// ones held back.
    lines_from: Option<Instant>,
    lines: u32,
    held: u64,
    /// The same for the disk stream lines (handovers, running out).
    stream_lines: u32,
    stream_held: u64,
}

/// "1.23 s" or "850 ms".
fn span(d: Duration) -> String {
    if d >= Duration::from_secs(1) {
        format!("{:.2} s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

/// The wall-clock time of `at_ms` (the engine's clock), as "14:32:10.123".
fn wall(at_ms: Option<u64>) -> String {
    let now = Instant::now();
    let at = at_ms
        .map(clock::instant)
        .filter(|t| *t <= now)
        .unwrap_or(now);
    let ago = jiff::SignedDuration::try_from(now - at).unwrap_or_default();
    jiff::Zoned::now()
        .checked_sub(ago)
        .map(|z| z.strftime("%H:%M:%S%.3f").to_string())
        .unwrap_or_default()
}

/// When an event at `at_ms` (the engine's clock) happened, by the wall clock, and how
/// long after the last Play: "at 14:32:10.123, 2.41 s after the last Play (Bed, bed.wav)".
pub fn when_text(at_ms: Option<u64>, last: Option<&LastStart>) -> String {
    let at = at_ms
        .map(clock::instant)
        .filter(|t| *t <= Instant::now())
        .unwrap_or_else(Instant::now);
    let play = match last {
        Some(l) if l.at <= at => format!(
            "{} after the last Play ({}, {})",
            span(at - l.at),
            l.label,
            l.file
        ),
        Some(l) => format!(
            "{} before the last Play ({}, {})",
            span(l.at - at),
            l.label,
            l.file
        ),
        None => "no Play yet".to_string(),
    };
    format!("at {}, {play}", wall(at_ms))
}

/// The counters' summary at the end of a dropout line (as before: scripts read it).
fn summary(d: &Diagnostics) -> String {
    let budget_us = d.last_callback_frames as u64 * 1_000_000 / d.sample_rate.max(1) as u64;
    format!(
        "xruns {}, overloads {}, starved {}, stalled {}, disk late {} ({} frames), \
         late callbacks {}, longest callback {} µs of {} µs",
        d.xruns,
        d.overloads,
        d.device_starved,
        d.device_stalls,
        d.stream_underruns,
        d.stream_underrun_frames,
        d.late_callbacks,
        d.max_process_ns / 1000,
        budget_us
    )
}

/// What one dropout was, from its own details.
pub fn event_text(e: &DropoutEvent, device: &str, rate: u32) -> String {
    let ms = |frames: u64| frames as f64 * 1000.0 / rate.max(1) as f64;
    match e.kind {
        DropoutKind::Starved => {
            let mut t = format!(
                "device starved on {device}: callback {:.1} ms after the last (usual {:.1} ms), \
                 asked for {} of {} frames",
                e.a as f64 / 1000.0,
                ms(e.e as u64),
                e.c,
                e.d
            );
            if e.b > 0 {
                t.push_str(&format!(", playback skipped {:.1} ms", e.b as f64 / 1000.0));
            }
            t
        }
        DropoutKind::Stall => format!(
            "device stalled on {device}: no callback for {:.2} s while playing",
            e.a as f64 / 1_000_000.0
        ),
        DropoutKind::Overload => format!("audio system overload on {device}"),
        DropoutKind::Xrun => format!("device ran short on {device} (reported by the system)"),
        DropoutKind::DiskLate => format!(
            "disk late on {device} (long file read late: {} voice(s) ran out, {:.0} ms silent \
             in that block)",
            e.c,
            ms(e.a)
        ),
    }
}

/// The playout log's word for a dropout.
fn playout_text(e: &DropoutEvent, rate: u32) -> String {
    match e.kind {
        DropoutKind::Starved | DropoutKind::Xrun => "Device ran short".into(),
        DropoutKind::Stall => "Device stalled".into(),
        DropoutKind::Overload => "Audio system overload".into(),
        DropoutKind::DiskLate => format!(
            "Long file read late \u{b7} {} ms lost",
            e.a * 1000 / rate.max(1) as u64
        ),
    }
}

impl Core {
    /// A dropout line, unless this minute has had its share.
    fn dropout_line(&mut self, line: &str) {
        let w = &mut self.dropout_watch;
        if w.lines < LINES_A_MINUTE {
            w.lines += 1;
            crate::log::info(line);
        } else {
            w.held += 1;
        }
    }

    /// Counts and logs what the engines counted since the last look. Runs with
    /// [`Core::watch_audio`].
    pub(super) fn count_dropouts(&mut self, statuses: &[Arc<EngineStatus>]) {
        // A new minute for dropout lines: say how many were held back.
        let w = &mut self.dropout_watch;
        if w.lines_from.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            if w.held > 0 {
                crate::log::info(&format!(
                    "audio dropout: {} more line(s) not logged in the last minute ({} so far)",
                    w.held, self.dropouts
                ));
            }
            if w.stream_held > 0 {
                crate::log::info(&format!(
                    "disk stream: {} more line(s) not logged in the last minute",
                    w.stream_held
                ));
            }
            w.lines_from = Some(Instant::now());
            w.lines = 0;
            w.held = 0;
            w.stream_lines = 0;
            w.stream_held = 0;
        }
        let (last, reports) = {
            let c = self.lock();
            (c.last_start().cloned(), c.take_stream_reports())
        };
        let old = std::mem::take(&mut self.dropout_watch.seen);
        let mut seen = Vec::with_capacity(statuses.len());
        let mut playout: Vec<String> = Vec::new();
        // For the alert.
        let mut came = 0;
        for (i, st) in statuses.iter().enumerate() {
            let engine = Arc::as_ptr(st) as usize;
            let before = old.iter().find(|s| s.engine == engine).copied().unwrap_or(Seen {
                engine,
                ..Default::default()
            });
            let d = st.diagnostics();
            let new = |now: u64, then: u64| now.saturating_sub(then);
            let mut stuck = before.stuck;
            let mut stalls_new = new(d.device_stalls, before.d.device_stalls);
            let mut no_events = Vec::new();
            stuck.apply(&mut stalls_new, &mut no_events);
            let device_new = new(d.device_starved, before.d.device_starved)
                + stalls_new
                + new(d.overloads, before.d.overloads)
                + new(d.xruns, before.d.xruns);
            let disk_new = new(d.stream_underruns, before.d.stream_underruns);
            let events_new = st.dropout_events_since(before.events);
            let mut events_seen = before.events;
            let device = || {
                self.audio
                    .get(i)
                    .map_or_else(|| format!("output {i}"), |a| a.device_name.clone())
            };

            // Counted: each dropout with its own details.
            if device_new + disk_new > 0 || events_new {
                let h = &mut self.audio_health;
                h.device_starved += new(d.device_starved, before.d.device_starved);
                h.stalled += stalls_new;
                h.overloads += new(d.overloads, before.d.overloads);
                h.xruns += new(d.xruns, before.d.xruns);
                h.disk_late += disk_new;
                let mut shown = self.dropouts;
                self.dropouts += device_new + disk_new;
                came += device_new + disk_new;
                let name = device();
                let (mut events, missing, next) = st.dropout_events(before.events);
                events_seen = next;
                stuck.apply(&mut 0, &mut events);
                let slow = if events.iter().any(|e| e.kind == DropoutKind::DiskLate) {
                    self.lock()
                        .take_slowest_read()
                        .map_or(String::new(), |(d, what, file)| {
                            format!("; slowest disk step {} ms {what} {file}", d.as_millis())
                        })
                } else {
                    String::new()
                };
                for e in &events {
                    let weight = if e.kind == DropoutKind::DiskLate {
                        (e.c as u64).max(1)
                    } else {
                        1
                    };
                    shown = (shown + weight).min(self.dropouts);
                    let slow = if e.kind == DropoutKind::DiskLate { slow.as_str() } else { "" };
                    let line = format!(
                        "audio dropout ({shown} so far): {}; {}; {}{slow}",
                        event_text(e, &name, d.sample_rate),
                        when_text(Some(e.at_ms), last.as_ref()),
                        summary(&d)
                    );
                    self.dropout_line(&line);
                    if playout.len() < 5 {
                        playout.push(playout_text(e, d.sample_rate));
                    }
                }
                if missing > 0 {
                    let line = format!(
                        "audio dropout: {missing} more on {name} since the last look, without \
                         details (more than {} at once); {}",
                        bubble_engine::events::EVENTS_KEPT,
                        summary(&d)
                    );
                    self.dropout_line(&line);
                }
            }
            seen.push(Seen {
                engine,
                d,
                events: events_seen,
                stuck,
            });

            // Not heard: gathered for the next note.
            let n = &mut self.dropout_watch.notes;
            n.late += new(d.late_callbacks, before.d.late_callbacks);
            n.jumps += new(d.position_jumps, before.d.position_jumps);
            n.silent_starves += new(d.device_starved_silent, before.d.device_starved_silent);
            n.pauses += new(d.device_pauses, before.d.device_pauses);
            let quiet = new(d.overloads_quiet, before.d.overloads_quiet);
            if quiet > 0 {
                n.quiet_overloads += quiet;
                n.quiet_overload_ms = st.last_overload_ms();
            }
            n.late_worst_us = n.late_worst_us.max(st.take_late_worst_us());
            n.jump_worst_us = n.jump_worst_us.max(st.take_jump_worst_us());
            n.noise_us = n.noise_us.max(st.take_skip_noise_us());
            self.audio_health.late_callbacks += new(d.late_callbacks, before.d.late_callbacks);
        }
        self.dropout_watch.seen = seen;
        self.happened(Event::Dropouts(came));
        self.log_notes(last.as_ref());
        for r in &reports {
            self.log_stream_report(r);
        }
        if !playout.is_empty() {
            let mut c = self.lock();
            for p in playout {
                c.log_dropout(p);
            }
        }
    }

    /// What was not heard (late callbacks, position jumps, running short in silence,
    /// overloads at a stream's start, pauses): one line at most every 10 s.
    fn log_notes(&mut self, last: Option<&LastStart>) {
        let w = &mut self.dropout_watch;
        if !w.notes.any() || w.notes_logged.is_some_and(|t| t.elapsed() < NOTES_EVERY) {
            return;
        }
        let n = std::mem::take(&mut w.notes);
        w.notes_logged = Some(Instant::now());
        let mut parts = Vec::new();
        if n.late > 0 {
            parts.push(format!(
                "late callbacks {} (the longest {:.1} ms after the one before)",
                n.late,
                n.late_worst_us as f64 / 1000.0
            ));
        }
        if n.jumps > 0 {
            parts.push(format!(
                "playback position jumps {} (the largest {:.1} ms)",
                n.jumps,
                n.jump_worst_us as f64 / 1000.0
            ));
        }
        parts.push(format!(
            "timeline wobble in good callbacks up to {:.1} ms",
            n.noise_us as f64 / 1000.0
        ));
        if n.silent_starves > 0 {
            parts.push(format!("ran short with nothing playing {}", n.silent_starves));
        }
        if n.quiet_overloads > 0 {
            parts.push(format!(
                "audio system overloads at a stream's start or with nothing playing {} (the \
                 latest {})",
                n.quiet_overloads,
                when_text(n.quiet_overload_ms, last)
            ));
        }
        if n.pauses > 0 {
            parts.push(format!(
                "stopped asking for audio for over 2 s with nothing playing {} (the computer \
                 slept, or the system stopped the stream)",
                n.pauses
            ));
        }
        crate::log::info(&format!(
            "audio notes since the last (nothing heard): {}",
            parts.join("; ")
        ));
    }

    /// A disk stream line, unless this minute has had its share.
    fn stream_line(&mut self, line: &str) {
        let w = &mut self.dropout_watch;
        if w.stream_lines < STREAM_LINES_A_MINUTE {
            w.stream_lines += 1;
            crate::log::info(line);
        } else {
            w.stream_held += 1;
        }
    }

    /// A stream that stopped calling back with a voice playing, about to be reopened by
    /// the stuck-stream watch: a dropout, counted here once. The engine is marked, so if
    /// the driver recovers before the stream is closed, the stall its callback then
    /// reports is passed over once rather than counted again; had it come back before
    /// the watch looked, the watch would not have taken it for stuck.
    pub(super) fn count_stuck(
        &mut self,
        index: usize,
        status: &Arc<EngineStatus>,
        silent_since: Instant,
    ) {
        // Its own stall report, should the driver come back while the replacement opens.
        let engine = Arc::as_ptr(status) as usize;
        if let Some(s) = self
            .dropout_watch
            .seen
            .iter_mut()
            .find(|s| s.engine == engine)
        {
            s.stuck.count += 1;
            s.stuck.events += 1;
        }
        let last = self.lock().last_start().cloned();
        let name = self
            .audio
            .get(index)
            .map_or_else(|| format!("output {index}"), |a| a.device_name.clone());
        self.dropouts += 1;
        self.audio_health.stalled += 1;
        self.happened(Event::Dropouts(1));
        let line = format!(
            "audio dropout ({} so far): device stopped responding on {name}: no callback for \
             {} while playing, reopening it; silent since {}",
            self.dropouts,
            span(silent_since.elapsed()),
            when_text(Some(clock::ms_of(silent_since)), last.as_ref())
        );
        self.dropout_line(&line);
        self.lock().log_dropout("Device stopped responding".into());
    }

    /// One handover or underrun of a streamed play: logged when the handover had less
    /// than [`SAFE_MARGIN`] in hand; the first time a play ran out, and how many times
    /// in all when it ends (when more than once).
    fn log_stream_report(&mut self, r: &StreamReport) {
        let reader = format!(
            "reader's first data {}, full {}",
            r.first_data.map_or("not yet".to_string(), |d| format!("{} after Play", span(d))),
            r.full.map_or("not yet".to_string(), |d| format!("{} after Play", span(d))),
        );
        let wall = wall(Some(r.at_ms));
        match r.kind {
            StreamEvent::Handover => {
                let h = &mut self.audio_health;
                h.slowest_margin = Some(h.slowest_margin.map_or(r.margin, |m| m.min(r.margin)));
                if r.margin < SAFE_MARGIN {
                    self.stream_line(&format!(
                        "disk stream handover with {} in hand: {}, {} after Play, at {wall}; \
                         {reader}",
                        span(r.margin),
                        r.file,
                        span(r.since_play)
                    ));
                }
            }
            StreamEvent::Underrun => {
                self.stream_line(&format!(
                    "disk stream ran out: {}, {} after Play, at {wall}; {reader}",
                    r.file,
                    span(r.since_play)
                ));
            }
            StreamEvent::Ended { underruns } => {
                self.stream_line(&format!(
                    "disk stream ran out {underruns} times in one play of {}, the last {} after \
                     Play, at {wall}",
                    r.file,
                    span(r.since_play)
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_text_says_the_moment_and_the_play() {
        let last = LastStart {
            at: Instant::now() - Duration::from_millis(2_500),
            label: "Bed".into(),
            file: "bed.wav".into(),
        };
        let at = clock::ms_of(Instant::now() - Duration::from_millis(100));
        let t = when_text(Some(at), Some(&last));
        assert!(t.starts_with("at "), "{t}");
        // "at 14:32:10.123, 2.40 s after the last Play (Bed, bed.wav)"
        let clock_part = &t[3..t.find(',').unwrap()];
        assert_eq!(clock_part.len(), 12, "{t}");
        assert!(t.contains(" s after the last Play (Bed, bed.wav)"), "{t}");
        assert!(when_text(None, None).ends_with("no Play yet"));
        // A Play after the event.
        let later = LastStart {
            at: clock::instant(1) + Duration::from_millis(50),
            ..last
        };
        assert!(when_text(Some(1), Some(&later)).contains("before the last Play"));
    }

    #[test]
    fn each_dropout_says_its_own_details() {
        let starved = DropoutEvent {
            kind: DropoutKind::Starved,
            at_ms: 1,
            a: 31_000,
            b: 0,
            c: 1056,
            d: 1056,
            e: 480,
        };
        assert_eq!(
            event_text(&starved, "Speakers", 48_000),
            "device starved on Speakers: callback 31.0 ms after the last (usual 10.0 ms), \
             asked for 1056 of 1056 frames"
        );
        let stall = DropoutEvent {
            kind: DropoutKind::Stall,
            a: 2_600_000,
            ..starved
        };
        assert_eq!(
            event_text(&stall, "Speakers", 48_000),
            "device stalled on Speakers: no callback for 2.60 s while playing"
        );
        let disk = DropoutEvent {
            kind: DropoutKind::DiskLate,
            a: 4_800,
            c: 1,
            ..starved
        };
        assert_eq!(playout_text(&disk, 48_000), "Long file read late \u{b7} 100 ms lost");
    }

    fn stall(at_ms: u64) -> DropoutEvent {
        DropoutEvent {
            kind: DropoutKind::Stall,
            at_ms,
            a: 2_400_000,
            b: 0,
            c: 0,
            d: 0,
            e: 0,
        }
    }

    #[test]
    fn a_stall_already_counted_as_stuck_is_passed_over_once() {
        let mut owed = Swallow { count: 1, events: 1 };
        // The old callback came back: its stall count and event arrive in one look.
        let mut stalls_new = 1;
        let starved = DropoutEvent {
            kind: DropoutKind::Starved,
            ..stall(10)
        };
        let mut events = vec![starved, stall(20)];
        owed.apply(&mut stalls_new, &mut events);
        assert_eq!(stalls_new, 0);
        assert_eq!(events, vec![starved]);
        assert_eq!(owed, Swallow::default());
        // A later stall is a new one and counts.
        let mut stalls_new = 1;
        let mut events = vec![stall(30)];
        owed.apply(&mut stalls_new, &mut events);
        assert_eq!((stalls_new, events.len()), (1, 1));
    }

    #[test]
    fn a_stall_whose_count_and_event_come_apart_is_passed_over_once() {
        // The count read in one look, the event (pushed first) only seen in it too, or
        // the other way round: each part is passed over on its own.
        let mut owed = Swallow { count: 1, events: 1 };
        let mut events = vec![stall(20)];
        owed.apply(&mut 0, &mut events);
        assert!(events.is_empty());
        assert_eq!(owed, Swallow { count: 1, events: 0 });
        let mut stalls_new = 1;
        owed.apply(&mut stalls_new, &mut Vec::new());
        assert_eq!(stalls_new, 0);
        assert_eq!(owed, Swallow::default());
    }

    #[test]
    fn spans_read_naturally() {
        assert_eq!(span(Duration::from_millis(850)), "850 ms");
        assert_eq!(span(Duration::from_millis(2_410)), "2.41 s");
    }
}
