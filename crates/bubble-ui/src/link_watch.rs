//! Tests of what the vendored winit backend does about a Mac window whose display link stops
//! calling (B-129, the tiles stood still): here, as a vendored crate's own tests are not run.
//! A window that keeps asking for its next frame, as with a tile playing, on a link and a
//! clock the test works.

use i_slint_backend_winit::link_watch::{Look, State};
use std::time::{Duration, Instant};

/// Between the calls of a link on a 60 Hz screen.
const FRAME: Duration = Duration::from_millis(16);

struct Window {
    now: Instant,
    state: State,
    /// How often the link has called, whether it does, and when it next will.
    ticks: u64,
    works: bool,
    next_tick: Instant,
    /// Whether a link made now would work: not while the screen is off.
    new_ones_work: bool,
    /// As macOS has it (covered, or the screen off), and as the app has it.
    visible: bool,
    hidden: bool,
    /// The watch's timer, while it runs.
    look: Option<Instant>,
    /// When frames were drawn: by the link, and by the watch without it.
    by_link: Vec<Instant>,
    without: Vec<Instant>,
    links_made: Vec<Instant>,
    back: u32,
}

impl Window {
    fn new() -> Self {
        let now = Instant::now();
        let mut w = Window {
            now,
            state: State::default(),
            ticks: 0,
            works: true,
            next_tick: now + FRAME,
            new_ones_work: true,
            visible: true,
            hidden: false,
            look: None,
            by_link: Vec::new(),
            without: Vec::new(),
            links_made: Vec::new(),
            back: 0,
        };
        w.redraw();
        w
    }

    /// The next frame is asked for (`Watch::redraw_requested`).
    fn redraw(&mut self) {
        if self.look.is_none() {
            self.back += u32::from(self.state.heard(self.ticks));
            self.look = Some(self.now + self.state.first_look());
        }
    }

    /// The watch's timer goes off (`watch::look`); the next frame is always pending.
    fn look(&mut self) {
        self.back += u32::from(self.state.heard(self.ticks));
        let again = match self.state.look(self.hidden, true) {
            Look::Rest => None,
            Look::Again(after) => Some(after),
            Look::Stopped => {
                let s = self.state.stopped(self.visible, self.now);
                if s.new_link {
                    self.links_made.push(self.now);
                    self.works = self.new_ones_work;
                    self.next_tick = self.now + FRAME;
                }
                self.without.push(self.now);
                Some(s.again)
            }
        };
        self.look = again.map(|after| self.now + after);
    }

    fn pass(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += Duration::from_millis(1);
            if self.now >= self.next_tick {
                self.next_tick = self.now + FRAME;
                if self.works && !self.hidden {
                    self.ticks += 1;
                    self.by_link.push(self.now);
                    self.redraw();
                }
            }
            if self.look.is_some_and(|t| self.now >= t) {
                self.look();
            }
        }
    }

    /// The longest the window has gone without a frame since `from`, in ms.
    fn longest_still(&self, from: Instant) -> u128 {
        let mut all: Vec<_> = self.by_link.iter().chain(&self.without).copied().filter(|t| *t > from).collect();
        all.sort();
        all.insert(0, from);
        all.push(self.now);
        all.windows(2).map(|w| (w[1] - w[0]).as_millis()).max().unwrap()
    }
}

#[test]
fn a_link_that_works_is_left_alone() {
    let mut w = Window::new();
    w.pass(5_000);
    assert!(w.by_link.len() > 290);
    assert_eq!((w.without.len(), w.links_made.len(), w.back), (0, 0, 0));
    // A moment without a call, a tenth of a second and more, is no reason either.
    w.works = false;
    w.pass(150);
    w.works = true;
    w.pass(1_000);
    assert_eq!((w.without.len(), w.links_made.len(), w.back), (0, 0, 0));
}

#[test]
fn a_link_that_stops_is_replaced_and_the_window_goes_on_drawing() {
    let mut w = Window::new();
    w.pass(1_000);
    let stopped = w.now;
    w.works = false;
    w.pass(3_000);
    assert!(w.longest_still(stopped) <= 420, "still for {} ms", w.longest_still(stopped));
    assert_eq!(w.links_made.len(), 1);
    assert!(w.links_made[0] - stopped < Duration::from_secs(1));
    // The new one does the drawing from then on, and is known to work.
    assert!(*w.without.last().unwrap() <= w.links_made[0] + Duration::from_millis(50));
    assert_eq!(w.back, 1);
    // Should it stop as well, that is seen as well.
    let stopped = w.now;
    w.works = false;
    w.pass(3_000);
    assert_eq!((w.links_made.len(), w.back), (2, 2));
    assert!(w.longest_still(stopped) <= 420);
}

#[test]
fn a_new_link_that_does_not_call_is_not_replaced_all_the_time() {
    let mut w = Window::new();
    w.works = false;
    w.new_ones_work = false;
    w.pass(1_000);
    let from = w.now;
    w.pass(10_000);
    // Drawn all the while at some 30 frames a second, with a new link every 2 s.
    assert!(w.longest_still(from) <= 40, "still for {} ms", w.longest_still(from));
    assert!((5..=6).contains(&w.links_made.len()), "{} links", w.links_made.len());
    assert!(w.links_made.windows(2).all(|l| l[1] - l[0] >= Duration::from_secs(2)));
    // The next one works.
    w.new_ones_work = true;
    w.pass(2_500);
    assert_eq!(w.back, 1);
    let (drawn, links) = (w.without.len(), w.links_made.len());
    w.pass(3_000);
    assert_eq!((w.without.len(), w.links_made.len()), (drawn, links));
}

#[test]
fn a_covered_window_keeps_its_link_and_is_drawn_now_and_then() {
    let mut w = Window::new();
    w.pass(1_000);
    // macOS stops the link itself while nothing of the window shows.
    w.visible = false;
    w.works = false;
    let covered = w.now;
    w.pass(60_000);
    assert!(w.links_made.is_empty());
    assert!((200..=260).contains(&w.without.len()), "{} frames in a minute", w.without.len());
    assert!(w.longest_still(covered) <= 420);
    // Uncovered, macOS takes a moment to start it again: still the same link.
    w.visible = true;
    let back = w.now;
    w.pass(200);
    w.works = true;
    w.pass(2_000);
    assert!(w.links_made.is_empty());
    assert!(w.longest_still(back) <= 260, "still for {} ms", w.longest_still(back));
    let drawn = w.without.len();
    w.pass(2_000);
    assert_eq!(w.without.len(), drawn, "drawn by the link alone again");
}

/// The fault as it was: the link was made, or lost, while the screen was off, and never
/// called again once it was on.
#[test]
fn a_screen_that_was_off_comes_back_with_the_tiles_moving() {
    let mut w = Window::new();
    w.pass(1_000);
    w.visible = false;
    w.works = false;
    w.new_ones_work = false;
    w.pass(3_600_000);
    assert!(w.links_made.is_empty(), "no use while the screen is off");
    w.visible = true;
    w.new_ones_work = true;
    let on = w.now;
    w.pass(3_000);
    assert!(w.longest_still(on) <= 260, "still for {} ms", w.longest_still(on));
    assert_eq!(w.links_made.len(), 1);
    assert!(w.links_made[0] - on <= Duration::from_millis(600));
    assert_eq!(w.back, 1);
    let drawn = w.without.len();
    w.pass(2_000);
    assert_eq!(w.without.len(), drawn, "the new link does the drawing");
}

#[test]
fn a_window_hidden_by_the_app_is_not_drawn_and_is_watched_again_once_shown() {
    let mut w = Window::new();
    w.pass(1_000);
    w.hidden = true;
    w.works = false;
    w.pass(10_000);
    assert_eq!((w.without.len(), w.links_made.len()), (0, 0));
    assert!(w.look.is_none(), "looked at for nothing");
    // Shown, with its link gone silent: the first redraw starts the watch.
    w.hidden = false;
    let shown = w.now;
    w.redraw();
    w.pass(3_000);
    assert!(w.longest_still(shown) <= 420);
    assert_eq!((w.links_made.len(), w.back), (1, 1));
}
