//! Why the interface stalls (B-052): the interface thread notes what it is doing (an
//! update, other work, a window event, drawing, or waiting on Windows), and a watchdog
//! thread logs it while a stall is under way, with whether a window is being moved or
//! resized or a menu is open. A pause of the whole PC (sleep) is told apart: it is not
//! a stall of Bubble's.
//!
//! The interface's own "interface stalled" line comes after the stall, when it can run
//! again; these lines come during it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// What the interface thread is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Phase {
    /// Outside Bubble's own code: in Slint or Windows (the event loop, layout, drawing a
    /// window other than the main one, a timer not run through the App).
    Waiting = 0,
    /// The regular update (`App::tick`).
    Update = 1,
    /// Other work on the App: input, a callback from a window.
    Work = 2,
    /// Drawing the main window.
    Drawing = 3,
}

impl Phase {
    fn from(v: u8) -> Phase {
        match v {
            1 => Phase::Update,
            2 => Phase::Work,
            3 => Phase::Drawing,
            _ => Phase::Waiting,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Phase::Waiting => {
                "outside Bubble's own code (in Slint or Windows: the event loop, layout, \
                 or drawing a window other than the main one)"
            }
            Phase::Update => "in the regular update",
            Phase::Work => "handling input or a window's callback",
            Phase::Drawing => "drawing the main window",
        }
    }
}

static PHASE: AtomicU8 = AtomicU8::new(0);
/// When the phase began, in ms since start.
static PHASE_AT: AtomicU64 = AtomicU64::new(0);
/// The last update, in ms since start (0: none yet, so nothing is watched).
static LAST_TICK: AtomicU64 = AtomicU64::new(0);
/// The update interval then, in ms.
static EXPECTED: AtomicU64 = AtomicU64::new(1000);
/// A Bubble window is being moved or resized (Windows runs its own loop then).
pub static MOVING: AtomicBool = AtomicBool::new(false);
/// A tool window's own menu is open (Windows runs its own loop then too).
pub static TOOL_MENU: AtomicBool = AtomicBool::new(false);
/// When the watchdog last saw the whole PC pause, in ms since start.
static PAUSED_AT: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Sets the phase until the guard drops, then puts the one before back.
pub fn enter(p: Phase) -> PhaseGuard {
    let before = PHASE.swap(p as u8, Relaxed);
    if before != p as u8 {
        PHASE_AT.store(now_ms(), Relaxed);
    }
    PhaseGuard(before)
}

pub struct PhaseGuard(u8);

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if PHASE.swap(self.0, Relaxed) != self.0 {
            PHASE_AT.store(now_ms(), Relaxed);
        }
    }
}

/// Drawing the main window begins or ends (from its rendering notifier).
pub fn drawing(on: bool) {
    PHASE.store(if on { Phase::Drawing } else { Phase::Waiting } as u8, Relaxed);
    PHASE_AT.store(now_ms(), Relaxed);
}

/// Bubble is quitting: nothing more is watched.
pub fn stop() {
    STOPPED.store(true, Relaxed);
    LAST_TICK.store(0, Relaxed);
}

static STOPPED: AtomicBool = AtomicBool::new(false);

/// An update ran; the next is due within `expected`.
pub fn ticked(expected: Duration) {
    if STOPPED.load(Relaxed) {
        return;
    }
    EXPECTED.store(expected.as_millis() as u64, Relaxed);
    LAST_TICK.store(now_ms().max(1), Relaxed);
}

/// Whether the whole PC paused (sleep) within this long ago: for the interface's own
/// stall line.
pub fn pc_paused_within(d: Duration) -> bool {
    let at = PAUSED_AT.load(Relaxed);
    at != 0 && now_ms().saturating_sub(at) <= d.as_millis() as u64
}

/// Starts the watchdog thread (once).
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("bubble-stall-watch".into())
        .spawn(watch);
}

fn watch() {
    const STEP: Duration = Duration::from_millis(200);
    // A stall is reported when an update is this much later than expected, then again
    // once it passes 5 s.
    const LATE: u64 = 1000;
    let mut last = Instant::now();
    // The update the reports are about, and how many were made.
    let mut reported = (0u64, 0u8);
    loop {
        std::thread::sleep(STEP);
        let woke = last.elapsed();
        last = Instant::now();
        let now = now_ms();
        // This thread slept far longer than asked: the whole PC was paused.
        if woke > STEP + Duration::from_millis(1500) {
            PAUSED_AT.store(now, Relaxed);
            // The update before the pause is not reported as a stall of Bubble's: the
            // interface needs a moment to run again after a wake.
            reported = (LAST_TICK.load(Relaxed), 2);
            bubble_core::log::info(&format!(
                "the whole PC stopped for about {:.1} s (sleep, or the system stalled)",
                woke.as_secs_f32()
            ));
            continue;
        }
        let tick = LAST_TICK.load(Relaxed);
        if tick == 0 {
            continue;
        }
        let late = now.saturating_sub(tick);
        let expected = EXPECTED.load(Relaxed);
        if late < expected + LATE {
            continue;
        }
        let n = if reported.0 == tick { reported.1 } else { 0 };
        let due = match n {
            0 => true,
            1 => late >= 5000,
            _ => false,
        };
        if !due {
            continue;
        }
        reported = (tick, n + 1);
        let phase = Phase::from(PHASE.load(Relaxed));
        let since = now.saturating_sub(PHASE_AT.load(Relaxed));
        let mut also = String::new();
        if MOVING.load(Relaxed) {
            also += "; a window is being moved or resized";
        }
        if crate::window::MENU_OPEN.load(Relaxed) || TOOL_MENU.load(Relaxed) {
            also += "; a menu is open";
        }
        bubble_core::log::info(&format!(
            "interface stall under way: {late} ms since the last update ({expected} ms \
             expected); the interface thread has been {} for {since} ms{also}",
            phase.text()
        ));
    }
}
