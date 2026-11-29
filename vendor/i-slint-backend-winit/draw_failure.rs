// Bubble: what happens when a window can't be drawn. Whole file is Bubble's, not Slint's.
//
// Slint ends the event loop on any drawing error, and Bubble would then relaunch, which
// stops the audio. Drawing is not allowed to do that. A window that fails to draw is
// logged (once per kind of error), skips the frame, and tries again a little later. After
// a few failures in a row its graphics (window, surface, GL context) are thrown away and
// rebuilt, with growing waits between attempts. The app is told when that has happened
// and when it has given up (it keeps trying slowly), so it can tell the operator.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use i_slint_core::timers::{Timer, TimerMode};

/// What the app is told about a window whose drawing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawTrouble {
    /// The window's graphics were rebuilt (the window is a new one, with a new handle).
    Recreated,
    /// Several rebuilds did not help. The backend carries on trying slowly.
    GaveUp,
    /// The window draws again after trouble.
    Recovered,
}

/// Set by the first frame any window presents. Before it, a drawing error still ends
/// the event loop (the app then relaunches with the other renderer); that is the
/// start-up fallback, and nothing is playing yet.
static FRAME_PRESENTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn frame_presented() {
    if !FRAME_PRESENTED.load(Ordering::Relaxed) {
        FRAME_PRESENTED.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn app_is_running() -> bool {
    FRAME_PRESENTED.load(Ordering::Relaxed)
}

/// Writes a line to the app's log (or stderr when there is none).
pub(crate) fn log(msg: &str) {
    match crate::LOG_HOOK.get() {
        Some(log) => log(msg),
        None => eprintln!("Bubble: {msg}"),
    }
}

/// Logs a problem the first time this kind of it is seen; later ones are not repeated,
/// so a window failing sixty times a second can't fill the log. The kind is the text
/// without its digits and cut short, so errors that differ only in a number or an address
/// count as one.
pub(crate) fn log_once(text: &str) {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let kind: String = text.chars().filter(|c| !c.is_ascii_digit()).take(60).collect();
    let Ok(mut seen) = SEEN.lock() else { return };
    if seen.iter().any(|s| *s == kind) || seen.len() >= 32 {
        return;
    }
    seen.push(kind);
    drop(seen);
    log(text);
}

/// How many times the graphics are rebuilt quickly before the app is told it is not
/// working. After that, one more attempt a minute.
const QUICK_RECOVERIES: u32 = 3;
/// Failures in a row before the graphics are rebuilt.
const FAILURES_BEFORE_RECOVERY: u32 = 3;
/// A pause this long between failures ends the spell: the next failure starts afresh.
const SPELL_GAP: Duration = Duration::from_secs(10);

/// Wait after the n-th rebuild before the next one is allowed.
fn recovery_backoff(done: u32) -> Duration {
    match done {
        0 => Duration::from_secs(1),
        1 => Duration::from_secs(3),
        2 => Duration::from_secs(8),
        _ => Duration::from_secs(60),
    }
}

/// Wait before drawing again after the n-th failure in a row (100 ms, 200 ms, ... 2 s;
/// 5 s once the app has been told it is not working).
fn retry_delay(streak: u32, gave_up: bool) -> Duration {
    if gave_up {
        return Duration::from_secs(5);
    }
    Duration::from_millis(100u64 << streak.saturating_sub(1).min(5)).min(Duration::from_secs(2))
}

#[derive(Default)]
pub(crate) struct DrawFailures {
    /// Frames that failed in a row.
    streak: Cell<u32>,
    last_failure: Cell<Option<Instant>>,
    /// Rebuilds tried in this spell of trouble.
    recoveries: Cell<u32>,
    next_recovery: Cell<Option<Instant>>,
    gave_up: Cell<bool>,
    /// The graphics were thrown away and the window is waiting to be created again.
    recreating: Cell<bool>,
    /// No drawing before this moment (the wait after a failure).
    backing_off_until: Cell<Option<Instant>>,
    timer: Timer,
    /// Wait before the next look at a window that is still being recreated.
    recreate_wait: Cell<u32>,
    /// When a rebuild first had to wait (a menu open).
    deferred_since: Cell<Option<Instant>>,
    /// Looks at the window being recreated that found it still missing.
    misses: Cell<u32>,
}

impl DrawFailures {
    /// True while a failed window is waiting before its next try: the frame is skipped.
    /// Cheap when all is well (one load).
    pub(crate) fn skip_frame(&self) -> bool {
        if self.streak.get() == 0 {
            return false;
        }
        match self.backing_off_until.get() {
            Some(t) if Instant::now() < t => true,
            _ => false,
        }
    }

    /// The wait is over (called when the timer fires), so the next frame is really drawn.
    pub(crate) fn end_backoff(&self) {
        self.backing_off_until.set(None);
    }

    pub(crate) fn recreating(&self) -> bool {
        self.recreating.get()
    }

    /// A frame was presented. Returns true if the app was told this window had given up.
    pub(crate) fn succeeded(&self) -> Option<bool> {
        if self.streak.get() == 0 {
            return None;
        }
        let told = self.gave_up.get();
        self.streak.set(0);
        self.recoveries.set(0);
        self.next_recovery.set(None);
        self.gave_up.set(false);
        self.backing_off_until.set(None);
        self.timer.stop();
        Some(told)
    }

    /// Records a failed frame; returns how long to wait before trying again and whether
    /// the app should now be told that recovery has not worked.
    pub(crate) fn failed(&self) -> (Duration, bool) {
        let now = Instant::now();
        if self.last_failure.get().is_some_and(|t| now.duration_since(t) > SPELL_GAP) {
            self.streak.set(0);
            self.recoveries.set(0);
            self.next_recovery.set(None);
            self.gave_up.set(false);
        }
        self.last_failure.set(Some(now));
        let streak = self.streak.get().saturating_add(1);
        self.streak.set(streak);
        let tell = !self.gave_up.get() && self.recoveries.get() >= QUICK_RECOVERIES;
        if tell {
            self.gave_up.set(true);
        }
        let delay = retry_delay(streak, self.gave_up.get());
        self.backing_off_until.set(Some(now + delay));
        (delay, tell)
    }

    /// Whether a rebuild is waiting to happen (failures piled up, and no wait pending).
    pub(crate) fn recovery_wanted(&self) -> bool {
        self.streak.get() >= FAILURES_BEFORE_RECOVERY
            && self.next_recovery.get().is_none_or(|t| Instant::now() >= t)
    }

    /// A rebuild was refused for now. True if it may wait longer; false once it has
    /// waited a minute (then it goes ahead whatever the app says).
    pub(crate) fn defer_rebuild(&self) -> bool {
        let since = self.deferred_since.get().unwrap_or_else(|| {
            self.deferred_since.set(Some(Instant::now()));
            Instant::now()
        });
        since.elapsed() < Duration::from_secs(60)
    }

    /// Whether the graphics should be rebuilt now; if so, counts it.
    pub(crate) fn recovery_due(&self) -> bool {
        if self.streak.get() < FAILURES_BEFORE_RECOVERY {
            return false;
        }
        let now = Instant::now();
        if self.next_recovery.get().is_some_and(|t| now < t) {
            return false;
        }
        self.deferred_since.set(None);
        let done = self.recoveries.get();
        self.recoveries.set(done + 1);
        self.next_recovery.set(Some(now + recovery_backoff(done)));
        true
    }

    pub(crate) fn recoveries(&self) -> u32 {
        self.recoveries.get()
    }

    pub(crate) fn start_recreating(&self) {
        self.recreating.set(true);
        self.recreate_wait.set(0);
        self.misses.set(0);
        self.backing_off_until.set(None);
    }

    /// The new window exists. Returns whether one was being waited for.
    pub(crate) fn recreated(&self) -> bool {
        self.recreate_wait.set(0);
        self.recreating.replace(false)
    }

    /// The window being recreated is still missing at a look. Returns true once, when it
    /// has been missing for long enough that the app should be told.
    pub(crate) fn missed(&self) -> bool {
        let n = self.misses.get().saturating_add(1);
        self.misses.set(n);
        if n >= 4 && !self.gave_up.get() {
            self.gave_up.set(true);
            return true;
        }
        false
    }

    /// The wait before looking again at a window that did not come back (2 s, 4 s ... 30 s).
    pub(crate) fn next_recreate_wait(&self) -> Duration {
        let n = self.recreate_wait.get();
        self.recreate_wait.set(n.saturating_add(1));
        Duration::from_secs(2u64 << n.min(4)).min(Duration::from_secs(30))
    }

    pub(crate) fn after(&self, delay: Duration, f: impl FnMut() + 'static) {
        self.timer.start(TimerMode::SingleShot, delay, f);
    }
}
