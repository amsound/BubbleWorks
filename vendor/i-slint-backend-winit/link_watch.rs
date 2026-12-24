// Bubble: a new file. What is done about a window's display link that stops calling (B-129;
// the link itself is in `frame_throttle/apple_display_link.rs`). Kept apart from it, with no
// native calls, so it can be tested without a window or a screen (the tests are in Bubble's
// `link_watch.rs`: the tests of a vendored crate are not run).

use std::time::{Duration, Instant};

/// How often a pending redraw is looked at.
const LOOK: Duration = Duration::from_millis(100);
/// Looks without a call before the link counts as stopped.
const MISSES: u32 = 3;
/// Between frames drawn without the link, on screen and (as far as macOS says) not.
const DRAW: Duration = Duration::from_millis(33);
const DRAW_HIDDEN: Duration = Duration::from_millis(250);
/// How long a link may stay silent once its window is on screen.
const GRACE: Duration = Duration::from_millis(300);
/// Between new links, should a new one not call either.
const RENEW: Duration = Duration::from_secs(2);

/// What is known of one window's link.
#[derive(Default)]
pub struct State {
    ticks: u64,
    misses: u32,
    // Since when the window has been on screen with the link not calling.
    seen_stopped: Option<Instant>,
    renewed: Option<Instant>,
    logged: bool,
}

/// What one look at a window comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Nothing is waiting for the link: no more looks until the next redraw.
    Rest,
    /// Too soon to say: look again after this.
    Again(Duration),
    /// The link has stopped (`State::stopped` says what to do).
    Stopped,
}

/// What to do for a link that has stopped, besides drawing the frame without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped {
    /// Put a new link in its place.
    pub new_link: bool,
    /// It is the first new one since the link last called (for the log).
    pub first: bool,
    /// When to look next.
    pub again: Duration,
}

impl State {
    /// Takes in how often the link has called; any call shows that it works. Whether it had
    /// been given up on and calls again.
    pub fn heard(&mut self, ticks: u64) -> bool {
        if self.ticks == ticks {
            return false;
        }
        self.ticks = ticks;
        self.misses = 0;
        self.seen_stopped = None;
        std::mem::replace(&mut self.logged, false)
    }

    /// How soon to look at a redraw just asked for: a link known to have stopped is not
    /// given the whole wait again.
    pub fn first_look(&self) -> Duration {
        if self.misses >= MISSES { DRAW } else { LOOK }
    }

    /// One look at the window: `hidden` by the app, and with a redraw still `pending`.
    pub fn look(&mut self, hidden: bool, pending: bool) -> Look {
        // A window hidden by the app is not drawn; once it is shown, the next redraw starts
        // the watch again.
        if hidden || !pending {
            return Look::Rest;
        }
        self.misses = self.misses.saturating_add(1);
        if self.misses < MISSES { Look::Again(LOOK) } else { Look::Stopped }
    }

    /// The link has stopped. `visible`: macOS says the window can be seen.
    pub fn stopped(&mut self, visible: bool, now: Instant) -> Stopped {
        // macOS itself stops the link of a window that can't be seen, and should start it
        // again: only one still silent a moment after the window is back is replaced.
        if !visible {
            self.seen_stopped = None;
        } else if self.seen_stopped.is_none() {
            self.seen_stopped = Some(now);
        }
        let since = |t: Instant| now.saturating_duration_since(t);
        let new_link = self.seen_stopped.is_some_and(|t| since(t) >= GRACE)
            && self.renewed.is_none_or(|t| since(t) >= RENEW);
        let mut first = false;
        if new_link {
            self.renewed = Some(now);
            first = !std::mem::replace(&mut self.logged, true);
        }
        Stopped { new_link, first, again: if visible { DRAW } else { DRAW_HIDDEN } }
    }
}
