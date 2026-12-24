//! `BUBBLE_AUDIT_SCRIPT=places`: whether real windows open where they should (D-86). The
//! main window is checked at the place its preferences give it (B-148), then put at a few
//! places on its screen, and at each the tool windows are opened and their frames read back
//! from the system. The Playout log is also moved, closed and opened again. Whatever is
//! wrong is a note in results.json, and so is any check that did not run: none means all is
//! well. A run that stops early leaves no results.json. Every frame read is in the log.

use super::*;
use crate::places::GAP;

/// Where the main window is put, by the edge of the usable screen it is against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Spot {
    Middle,
    Left,
    Right,
    Top,
    Bottom,
    /// Filling the usable screen, as a maximised window does.
    Filling,
    /// A third of it off the screen's right side.
    OffRight,
}

const SPOTS: [Spot; 7] =
    [Spot::Middle, Spot::Left, Spot::Right, Spot::Top, Spot::Bottom, Spot::Filling, Spot::OffRight];

#[derive(Clone, Copy, Debug)]
pub(super) enum Tool {
    Setup,
    Settings,
    Log,
}

/// A window waited for.
#[derive(Clone, Copy)]
pub(super) enum Awaited {
    Main,
    Tool(Tool),
    /// The Speed bar of the tile in this cell.
    Bar(usize),
}

#[derive(Clone, Copy)]
pub(super) enum PlacesStep {
    /// Waits for a window to be made and to keep still (`ready`).
    Ready(Awaited),
    /// The main window is where its preferences said.
    MainOpened,
    MoveMain(Spot),
    /// The main window is where `MoveMain` put it.
    MainAt(Spot),
    /// Moves and sizes the Playout log, as by hand.
    MoveLog,
    /// The Playout log is where `MoveLog` put it: after which of its openings.
    LogAt(&'static str),
    Check(Tool, Spot),
    /// Opens quick edit on the tile in this cell.
    OpenQuick(usize),
    /// Opens the Speed bar of the tile in this cell.
    OpenBar(usize),
    /// Checks the Speed bar last opened, for the tile in this cell, with quick edit open
    /// or not.
    CheckBar(usize, Spot, bool),
}

/// The cells whose Speed bar is also opened with quick edit there.
const WITH_QUICK: [usize; 3] = [0, 21, 8];

/// The place `audit::prepare` saves for the main window in this script: x, y, width, height.
pub(crate) const SAVED: (f32, f32, f32, f32) = (120.0, 100.0, 900.0, 480.0);

/// How often a window waited for is looked at.
pub(super) const LOOK_EVERY: Duration = Duration::from_millis(100);
/// How many looks in a row must find it in the same place: longer than `window::settle`
/// takes to put one right.
const STILL: u32 = 5;
/// How long it is waited for before it is checked as it is.
const PATIENCE: Duration = Duration::from_secs(15);

thread_local! {
    static WAITING: Cell<Option<Waiting>> = const { Cell::new(None) };
    /// The checks that have run.
    static RAN: Cell<usize> = const { Cell::new(0) };
}

/// Looks at a window until it keeps still.
#[derive(Clone, Copy)]
struct Waiting {
    since: Instant,
    last: Option<Area>,
    same: u32,
}

impl Waiting {
    fn new(now: Instant) -> Self {
        Waiting { since: now, last: None, same: 0 }
    }

    /// Whether the wait is over, with its frame (None: not made yet) as it is `now`.
    fn over(&mut self, frame: Option<Area>, now: Instant) -> bool {
        let still = frame.is_some() && frame == self.last;
        self.same = if still { self.same + 1 } else { 0 };
        self.last = frame;
        self.same >= STILL || now - self.since >= PATIENCE
    }
}

/// Whether the wait for a window is over. Called again every `LOOK_EVERY` until it is.
pub(super) fn ready(app: &Rc<RefCell<App>>, what: Awaited) -> bool {
    let mut w = WAITING.get().unwrap_or_else(|| Waiting::new(Instant::now()));
    let frame = app.try_borrow().ok().and_then(|a| {
        let ui = a.ui.upgrade()?;
        let win = match what {
            Awaited::Main => Some(ui.window()),
            Awaited::Tool(tool) => tool_window(&a, tool),
            Awaited::Bar(cell) => last_bar(&a, cell).map(|b| b.win.window()),
        };
        window::real_frame(win?, ui.window())
    });
    let over = w.over(frame, Instant::now());
    WAITING.set((!over).then_some(w));
    over
}

fn tool_window(a: &App, tool: Tool) -> Option<&slint::Window> {
    match tool {
        Tool::Setup => a.setup.as_ref().map(|s| s.win.window()),
        Tool::Settings => a.settings.as_ref().map(|s| s.win.window()),
        Tool::Log => a.playout_log.as_ref().map(|l| l.win.window()),
    }
}

/// The Speed bar last opened, if it is for the tile in this cell.
fn last_bar(a: &App, cell: usize) -> Option<&speedbar::SpeedBar> {
    let id = a.ids.get(cell).copied().flatten()?;
    a.speed_bars.last().filter(|b| b.id == id)
}

/// Whether a step looks for faults, so has to have run for the audit to say all is well.
fn is_check(step: &PlacesStep) -> bool {
    use PlacesStep::*;
    match step {
        MainOpened | MainAt(_) | LogAt(_) | Check(..) | CheckBar(..) => true,
        Ready(_) | MoveMain(_) | MoveLog | OpenQuick(_) | OpenBar(_) => false,
    }
}

/// At the end of a run: a note if any check of this script did not run.
pub(super) fn missing() -> Vec<String> {
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() != Ok("places") {
        return Vec::new();
    }
    log_info(&format!("audit: {} checks ran", RAN.get()));
    not_all_ran(RAN.get(), &script())
}

fn not_all_ran(ran: usize, script: &[Step]) -> Vec<String> {
    let all = script.iter().filter(|s| matches!(s, Step::Places(p) if is_check(p))).count();
    if ran == all { Vec::new() } else { vec![format!("NOT FINISHED: {ran} of {all} checks ran")] }
}

pub(super) fn script() -> Vec<Step> {
    use PlacesStep::*;
    let ready = |what| Step::Places(Ready(what));
    let mut v = vec![Step::Wait(2500), ready(Awaited::Main), Step::Places(MainOpened)];
    for spot in SPOTS {
        v.extend([Step::Places(MoveMain(spot)), ready(Awaited::Main), Step::Places(MainAt(spot))]);
        for (tool, open, close) in [
            (Tool::Setup, Step::OpenSetup, Step::CloseSetup),
            (Tool::Settings, Step::OpenSettings, Step::CloseSettings),
            (Tool::Log, Step::OpenLog, Step::CloseLog),
        ] {
            v.extend([open, ready(Awaited::Tool(tool)), Step::Places(Check(tool, spot))]);
            // Left somewhere else, the log opens there from then on: the first time, and
            // again, as a small shift adds up.
            if matches!((tool, spot), (Tool::Log, Spot::Middle)) {
                let log = || ready(Awaited::Tool(Tool::Log));
                v.extend([Step::Places(MoveLog), log(), Step::Places(LogAt("moved"))]);
                for time in ["opened again", "opened a third time"] {
                    v.extend([Step::CloseLog, Step::Wait(400), Step::OpenLog, log(), Step::Places(LogAt(time))]);
                }
            }
            v.extend([close, Step::Wait(400)]);
        }
        // The page is 6 × 4. The corners (the last cells are empty, so the ends of the last
        // row's tiles), then two neighbours in the middle.
        let bar = |cell, quick| {
            [Step::Places(OpenBar(cell)), ready(Awaited::Bar(cell)), Step::Places(CheckBar(cell, spot, quick))]
        };
        for cells in [&[0, 5, 18, 21][..], &[8, 9][..]] {
            v.extend(cells.iter().flat_map(|&cell| bar(cell, false)));
            v.extend([Step::CloseSpeedBar, Step::Wait(400)]);
        }
        // With quick edit open on the tile: one in a corner, one low down, one in the middle.
        for cell in WITH_QUICK {
            v.push(Step::Places(OpenQuick(cell)));
            v.extend(bar(cell, true));
            v.extend([Step::CloseSpeedBar, Step::CloseQuickEdit, Step::Wait(400)]);
        }
    }
    v
}

pub(super) fn run(a: &mut App, step: PlacesStep) {
    let Some(ui) = a.ui.upgrade() else { return };
    let main = ui.window();
    if is_check(&step) {
        RAN.set(RAN.get() + 1);
    }
    let note = |what: &str, faults: Vec<String>| {
        for f in faults {
            log_info(&format!("audit: {what}: {f}"));
            with_audit(|au| au.notes.push(format!("{what}: {f}")));
        }
    };
    if let PlacesStep::MainOpened = step {
        let faults = window::place(&ui).map_or(vec!["it has no place".into()], |p| {
            log_info(&format!("audit: main window opened: {p:?}, saved as {SAVED:?}"));
            main_faults((p.x, p.y, p.w, p.h), SAVED)
        });
        return note("main window opened", faults);
    }
    let (Some(screen), Some(m)) = (window::usable_screen(main), window::real_frame(main, main)) else {
        return note("main window", vec!["the system gave no frame or screen for it".into()]);
    };
    match step {
        PlacesStep::MainOpened | PlacesStep::Ready(_) => {}
        PlacesStep::MoveMain(spot) => {
            // The Playout log opens over the main window again, not where it was closed.
            a.log_place = None;
            window::move_main(&ui, &wanted(spot, &screen));
        }
        PlacesStep::MainAt(spot) => {
            log_info(&format!("audit: main window {spot:?}: {m:?}, screen {screen:?}"));
            note(&format!("main window {spot:?}"), not_at(&m, &wanted(spot, &screen)));
        }
        PlacesStep::MoveLog => match tool_window(a, Tool::Log) {
            Some(w) => window::move_tool(w, main, &log_by_hand(&screen)),
            None => note("Log", vec!["it is not open to be moved".into()]),
        },
        PlacesStep::LogAt(when) => {
            let what = format!("Log {when}");
            let Some(at) = tool_window(a, Tool::Log).and_then(|w| window::real_frame(w, main)) else {
                return note(&what, vec!["it did not open".into()]);
            };
            log_info(&format!("audit: {what}: {at:?}"));
            note(&what, not_at(&at, &log_by_hand(&screen)));
        }
        PlacesStep::Check(tool, spot) => {
            let what = format!("{tool:?} with the main window {spot:?}");
            // Its inside, and the least height it may be given on a short screen.
            let (full, least) = match tool {
                Tool::Setup => ((860.0, 652.0), 616.0),
                Tool::Settings => ((920.0, 588.0), 420.0),
                Tool::Log => ((940.0, 480.0), 260.0),
            };
            let Some((w, at)) = tool_window(a, tool).and_then(|w| Some((w, window::real_frame(w, main)?))) else {
                return note(&what, vec!["it did not open".into()]);
            };
            let size = w.size().to_logical(w.scale_factor());
            log_info(&format!("audit: {what}: {at:?}, inside {size:?}, main {m:?}, screen {screen:?}"));
            note(&what, tool_faults(&at, (size.width, size.height), full, least, &m, &screen));
        }
        PlacesStep::OpenQuick(cell) => match a.ids.get(cell).copied().flatten() {
            Some(id) => {
                a.edit_mode = true;
                a.selected = Some(id);
                a.open_quick_edit(id, cell as i32);
            }
            None => note(&format!("tile {cell}"), vec!["there is none".into()]),
        },
        PlacesStep::OpenBar(cell) => match a.ids.get(cell).copied().flatten() {
            Some(id) => a.open_speed_bar(id),
            None => note(&format!("tile {cell}"), vec!["there is none".into()]),
        },
        PlacesStep::CheckBar(cell, spot, with_quick) => {
            let and = if with_quick { " and quick edit open" } else { "" };
            let what = format!("Speed bar of tile {cell} with the main window {spot:?}{and}");
            let id = a.ids.get(cell).copied().flatten();
            let real = |b: &speedbar::SpeedBar| window::real_frame(b.win.window(), main);
            let bar = last_bar(a, cell);
            let desk = |a: Area| window::area_on_desktop(main, a);
            let (Some(bar), Some(tile)) = (bar, id.and_then(|id| a.tile_area(&ui, id)).and_then(desk)) else {
                return note(&what, vec!["it did not open".into()]);
            };
            let Some(at) = real(bar) else {
                return note(&what, vec!["it has no window".into()]);
            };
            let others: Vec<Area> =
                a.speed_bars.iter().filter(|b| b.id != bar.id).filter_map(real).collect();
            let quick = a.quick_edit_area(&ui).and_then(desk);
            log_info(&format!("audit: {what}: {at:?}, tile {tile:?}, quick edit {quick:?}, others {others:?}, screen {screen:?}"));
            let mut faults = bar_faults(&at, &tile, quick.as_ref(), &others, &screen);
            if quick.is_some() != with_quick {
                faults.push("quick edit is not as it should be for this check".into());
            }
            if let Some(put) = bar.opened_at
                && (off(at.x, put.x) || off(at.y, put.y))
            {
                faults.push(format!("at {:.0},{:.0}, not where it was put, {:.0},{:.0}", at.x, at.y, put.x, put.y));
            }
            note(&what, faults);
        }
    }
}

/// How far a frame may be from where it should be. Windows and their borders are whole
/// pixels, so at 100 to 200 % a side is up to 0.5 off, and the edges of two windows up to 1
/// between them; a Mac made a window 1 wider than asked for. An error of 1.3 is noticed.
const NEAR: f32 = 1.25;

fn off(a: f32, b: f32) -> bool {
    (a - b).abs() > NEAR
}

/// The main window's frame for a spot: smaller than the screen, so that there is a middle
/// and room at each side, but never under its least size.
fn wanted(spot: Spot, s: &Area) -> Area {
    let (w, h) = match spot {
        Spot::Filling => (s.w, s.h),
        _ => ((s.w * 0.7).max(700.0), (s.h * 0.75).max(490.0)),
    };
    let (mid_x, mid_y) = (s.x + (s.w - w) / 2.0, s.y + (s.h - h) / 2.0);
    let (x, y) = match spot {
        Spot::Middle | Spot::Filling => (mid_x, mid_y),
        Spot::Left => (s.x, mid_y),
        Spot::Right => (s.right() - w, mid_y),
        Spot::Top => (mid_x, s.y),
        Spot::Bottom => (mid_x, s.bottom() - h),
        Spot::OffRight => (s.right() - w * 2.0 / 3.0, mid_y),
    };
    Area { x, y, w, h }
}

/// Where the Playout log is left: up on the left, well off the middle, and smaller.
fn log_by_hand(s: &Area) -> Area {
    Area { x: s.x + 40.0, y: s.y + 60.0, w: 760.0, h: 360.0 }
}

fn not_at(at: &Area, put: &Area) -> Vec<String> {
    let wrong = off(at.x, put.x) || off(at.y, put.y) || off(at.w, put.w) || off(at.h, put.h);
    if wrong { vec![format!("at {at:?}, not where it was put, {put:?}")] } else { Vec::new() }
}

fn main_faults(at: (f32, f32, f32, f32), saved: (f32, f32, f32, f32)) -> Vec<String> {
    let wrong = [(at.0, saved.0), (at.1, saved.1), (at.2, saved.2), (at.3, saved.3)]
        .iter()
        .any(|(a, b)| off(*a, *b));
    if wrong { vec![format!("at {at:?}, saved as {saved:?}")] } else { Vec::new() }
}

fn off_screen(at: &Area, s: &Area) -> bool {
    at.x < s.x - NEAR || at.y < s.y - NEAR || at.right() > s.right() + NEAR || at.bottom() > s.bottom() + NEAR
}

/// What is wrong with a window that opens over the main one: `at` its frame, `size` its
/// inside, `full` what that should be, `least` its least height on a short screen.
fn tool_faults(at: &Area, size: (f32, f32), full: (f32, f32), least: f32, main: &Area, s: &Area) -> Vec<String> {
    let mut out = Vec::new();
    let bar = at.h - size.1;
    let (fits_w, fits_h) = (s.w + NEAR >= at.w, s.h + NEAR >= least + bar);
    if off_screen(at, s) && fits_w && fits_h {
        out.push(format!("off the screen: {at:?} on {s:?}"));
    }
    if size.0 > full.0 + NEAR || (size.0 < full.0 - NEAR && s.w > full.0 + 2.0 * NEAR) {
        out.push(format!("{:.0} wide, not {:.0}", size.0, full.0));
    }
    let tall = full.1.min(s.h - bar).max(least);
    if off(size.1, tall) {
        out.push(format!("{:.0} high, not {tall:.0}", size.1));
    }
    // Centred, or against the edge of the screen that stops it. One longer than the screen
    // starts where the screen does, so its title bar can be reached.
    let centred = |lo: f32, len: f32, m_lo: f32, m_len: f32, s_lo: f32, s_len: f32| {
        if len > s_len {
            return !off(lo, s_lo);
        }
        let aside = lo + len / 2.0 - m_lo - m_len / 2.0;
        !off(aside, 0.0)
            || (aside > 0.0 && !off(lo, s_lo))
            || (aside < 0.0 && !off(lo + len, s_lo + s_len))
    };
    if !centred(at.x, at.w, main.x, main.w, s.x, s.w) || !centred(at.y, at.h, main.y, main.h, s.y, s.h) {
        out.push(format!("off centre: {at:?} over {main:?}"));
    }
    out
}

/// What is wrong with a Speed bar's place, by D-86's rules. Worked out apart from
/// `places::speed_bar`: against the places right below and above the tile, and when those
/// are taken against places all over the screen. `quick`: quick edit, while open.
fn bar_faults(at: &Area, tile: &Area, quick: Option<&Area>, others: &[Area], s: &Area) -> Vec<String> {
    // Whether two overlap by more than `by` each way. A pixel's touch from rounding is no
    // overlap; a place said to be free has as much to spare.
    let over = |a: &Area, b: &Area, by: f32| {
        a.right().min(b.right()) - a.x.max(b.x) > by && a.bottom().min(b.bottom()) - a.y.max(b.y) > by
    };
    let on = |b: &Area| over(at, b, NEAR);
    let free = |a: &Area, quick: Option<&Area>| {
        !others.iter().chain(quick).chain([tile]).any(|b| over(a, b, -NEAR))
    };
    // Places all over the screen.
    let along = |lo: f32, room: f32| {
        (0..).map(move |n| n as f32 * 8.0).take_while(move |d| *d < room).chain([room.max(0.0)]).map(move |d| lo + d)
    };
    let all: Vec<Area> = along(s.y, s.h - at.h)
        .flat_map(|y| along(s.x, s.w - at.w).map(move |x| Area { x, y, ..*at }))
        .collect();
    let mut out = Vec::new();
    if off_screen(at, s) {
        out.push(format!("off the screen: {at:?} on {s:?}"));
    }
    let on_quick = quick.is_some_and(on);
    // Nowhere clear of quick edit: then it may be covered.
    let quick = quick.filter(|_| !on_quick || all.iter().any(|a| free(a, quick)));
    if on_quick && quick.is_some() {
        out.push(format!("over quick edit: {at:?}, {quick:?}"));
    }
    let (on_tile, on_bar) = (on(tile), others.iter().any(on));
    if on_tile || on_bar {
        // Nor clear of the tile and the other bars: then it may cover something.
        if all.iter().any(|a| free(a, None)) {
            out.push(format!("over its tile or another Speed bar: {at:?}, tile {tile:?}, others {others:?}"));
        }
        return out;
    }
    // Right below its tile, or else right above, over its middle or as near as the screen
    // lets. One that is free only by a hair may be used or not.
    let x = (tile.x + (tile.w - at.w) / 2.0).min(s.right() - at.w).max(s.x);
    for y in [tile.bottom() + GAP, tile.y - GAP - at.h] {
        let plain = Area { x, y, ..*at };
        if !off(at.x, x) && !off(at.y, y) {
            return out;
        }
        let fits = y >= s.y + NEAR && plain.bottom() <= s.bottom() - NEAR && plain.apart(tile) < GAP + NEAR;
        if fits && free(&plain, quick) {
            out.push(format!("not right against its tile: {at:?}, tile {tile:?}, with {plain:?} free"));
            return out;
        }
    }
    let away = |a: &Area| (a.apart(tile) - GAP).abs();
    if let Some(a) = all.iter().filter(|a| free(a, quick)).min_by(|a, b| away(a).total_cmp(&away(b)))
        && away(at) > away(a) + 2.0 * NEAR
    {
        out.push(format!("far from its tile: {at:?}, tile {tile:?}, with {a:?} free"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    /// A Surface Go 3's usable screen at 150 %.
    const SMALL: Area = Area { x: 0.0, y: 0.0, w: 1280.0, h: 672.0 };

    #[test]
    fn the_audit_notices_a_window_in_the_wrong_place() {
        let main = area(200.0, 100.0, 896.0, 504.0);
        let full = (940.0, 480.0);
        let faults = |at: Area| tool_faults(&at, (at.w, at.h - 32.0), full, 260.0, &main, &SMALL);
        let good = area(178.0, 96.0, 940.0, 512.0);
        assert!(faults(good).is_empty(), "{:?}", faults(good));
        // As the Playout log opened before B-139 was fixed, 150 too far right.
        assert_eq!(faults(area(328.0, 96.0, 940.0, 512.0)).len(), 1);
        assert_eq!(faults(area(178.0, 170.0, 940.0, 512.0)).len(), 2);
        assert_eq!(faults(area(218.0, 96.0, 860.0, 512.0)).len(), 1);
        // Against the edge of the screen that stops it.
        let left = area(0.0, 100.0, 700.0, 504.0);
        let at = area(0.0, 96.0, 940.0, 512.0);
        assert!(tool_faults(&at, (940.0, 480.0), full, 260.0, &left, &SMALL).is_empty());
        // Tile setup at 150 %: 640 high is right, 652 hangs off the bottom (B-141).
        let setup = |h: f32| {
            tool_faults(&area(210.0, 0.0, 860.0, h + 32.0), (860.0, h), (860.0, 652.0), 616.0, &SMALL, &SMALL)
        };
        assert!(setup(640.0).is_empty(), "{:?}", setup(640.0));
        assert!(!setup(652.0).is_empty());
        assert!(!setup(600.0).is_empty());
        // Off the screen's left with room to spare.
        assert!(!faults(area(-20.0, 96.0, 940.0, 512.0)).is_empty());
        // A usable screen 10 too short for Tile setup at its least, with the main window at
        // the bottom: against the top is right, anywhere else is not.
        let short = area(0.0, 0.0, 1097.0, 638.0);
        let low = wanted(Spot::Bottom, &short);
        let setup = |y: f32| {
            let at = area((1097.0 - 860.0) / 2.0, y, 860.0, 648.0);
            tool_faults(&at, (860.0, 616.0), (860.0, 652.0), 616.0, &low, &short)
        };
        assert!(setup(0.0).is_empty(), "{:?}", setup(0.0));
        assert_eq!(setup(-10.0).len(), 1);
        assert_eq!(setup(69.0).len(), 1);
        // The main window a title bar higher than saved (B-148).
        assert!(main_faults(SAVED, SAVED).is_empty());
        assert_eq!(main_faults((SAVED.0, SAVED.1 - 28.0, SAVED.2, SAVED.3), SAVED).len(), 1);
        // Or not moved, or the wrong size; the Playout log a title bar up when reopened.
        for spot in SPOTS {
            let put = wanted(spot, &SMALL);
            assert!(not_at(&put, &put).is_empty());
            assert_eq!(not_at(&Area { h: put.h - 30.0, ..put }, &put).len(), 1);
            assert_eq!(not_at(&wanted(if spot == Spot::Left { Spot::Right } else { Spot::Left }, &SMALL), &put).len(), 1);
        }
        let log = log_by_hand(&SMALL);
        assert_eq!(not_at(&Area { y: log.y - 28.0, ..log }, &log).len(), 1);
    }

    /// A window that takes long to be made is waited for; one that never comes is not for ever.
    #[test]
    fn the_audit_waits_for_a_window_until_it_is_still() {
        let start = Instant::now();
        let at = |n: u32| start + LOOK_EVERY * n;
        let mut w = Waiting::new(start);
        let (first, last) = (area(0.0, 0.0, 900.0, 500.0), area(50.0, 40.0, 900.0, 500.0));
        // Made after 4 s, and moved to its place 200 ms later.
        assert!((0..40).all(|n| !w.over(None, at(n))));
        assert!((40..42).all(|n| !w.over(Some(first), at(n))));
        assert!((42..42 + STILL).all(|n| !w.over(Some(last), at(n))));
        assert!(w.over(Some(last), at(42 + STILL)));
        let mut w = Waiting::new(start);
        assert!(!w.over(None, at(149)));
        assert!(w.over(None, at(150)));
    }

    /// Longer than `window::settle` takes to look a second time (150 ms).
    const _: () = assert!(LOOK_EVERY.as_millis() * STILL as u128 > 300);

    #[test]
    fn a_run_that_misses_a_check_does_not_pass() {
        let script = script();
        // One for the opening; at each spot the main window, three tools, six bars and those
        // with quick edit open; and three for the Playout log left elsewhere.
        let all = 1 + SPOTS.len() * (1 + 3 + 6 + WITH_QUICK.len()) + 3;
        assert!(not_all_ran(all, &script).is_empty(), "{:?}", not_all_ran(all, &script));
        for ran in [0, 1, all - 1] {
            assert_eq!(not_all_ran(ran, &script).len(), 1);
        }
        // Each opening is waited for right before it is looked at.
        for (i, step) in script.iter().enumerate() {
            if matches!(step, Step::Places(p) if is_check(p)) {
                assert!(matches!(script[i - 1], Step::Places(PlacesStep::Ready(_))), "step {i}");
            }
        }
    }

    #[test]
    fn the_audit_notices_a_speed_bar_in_the_wrong_place() {
        let tile = area(600.0, 200.0, 150.0, 100.0);
        let bar = |x: f32, y: f32| area(x, y, 360.0, 156.0);
        let faults = |x: f32, y: f32, others: &[Area]| bar_faults(&bar(x, y), &tile, None, others, &SMALL);
        assert!(faults(495.0, 308.0, &[]).is_empty(), "{:?}", faults(495.0, 308.0, &[]));
        assert_eq!(faults(495.0, 250.0, &[]).len(), 1, "on its tile");
        assert_eq!(faults(495.0, 36.0, &[]).len(), 1, "above, with room below");
        assert_eq!(faults(495.0, 416.0, &[]).len(), 1, "a tile's height off");
        assert_eq!(faults(390.0, 308.0, &[]).len(), 1, "to the side");
        assert_eq!(faults(495.0, 530.0, &[]).len(), 2, "off the screen and far from its tile");
        // Another bar below: above is right, on the bar or further off is not.
        let below = [bar(495.0, 308.0)];
        assert!(faults(495.0, 36.0, &below).is_empty(), "{:?}", faults(495.0, 36.0, &below));
        assert_eq!(faults(495.0, 330.0, &below).len(), 1, "on another");
        assert_eq!(faults(495.0, 464.0, &below).len(), 1, "further off than above");
        // Both taken: the nearest free one is right.
        let taken = [bar(495.0, 36.0), bar(495.0, 308.0)];
        let at = places::speed_bar((360.0, 156.0), &SMALL, &SMALL, Some(tile), None, &taken);
        assert!(faults(at.x, at.y, &taken).is_empty(), "{:?}", faults(at.x, at.y, &taken));
        assert_eq!(faults(0.0, 516.0, &taken).len(), 1, "further off than it need");
        // Quick edit open where it covers a bar below or above its tile.
        let quick = area(766.0, 60.0, 296.0, 403.0);
        let faults = |x: f32, y: f32| bar_faults(&bar(x, y), &tile, Some(&quick), &[], &SMALL);
        assert!(faults(390.0, 308.0).is_empty(), "{:?}", faults(390.0, 308.0));
        assert_eq!(faults(495.0, 308.0).len(), 1, "over quick edit");
        assert_eq!(faults(390.0, 416.0).len(), 1, "off it, but far");
    }

    /// 960 × 492 usable with bars all over it: nowhere is clear, so one may cover another.
    /// With a clear place it may not. The same for quick edit.
    #[test]
    fn the_audit_allows_an_overlap_only_when_nowhere_is_free() {
        let s = area(0.0, 0.0, 960.0, 492.0);
        let tile = area(400.0, 180.0, 150.0, 90.0);
        let full = [(0.0, 0.0), (600.0, 0.0), (300.0, 336.0)].map(|(x, y)| area(x, y, 360.0, 156.0));
        let at = area(390.0, 10.0, 360.0, 156.0);
        let mut over = full.to_vec();
        over.push(area(0.0, 200.0, 360.0, 156.0));
        over.push(area(600.0, 170.0, 360.0, 156.0));
        assert!(bar_faults(&at, &tile, None, &over, &s).is_empty());
        assert!(!bar_faults(&at, &tile, None, &full[1..2], &s).is_empty());
        let (at, everywhere) = (area(295.0, 278.0, 360.0, 156.0), area(100.0, 0.0, 860.0, 492.0));
        assert!(bar_faults(&at, &tile, Some(&everywhere), &[], &s).is_empty());
        assert!(!bar_faults(&at, &tile, Some(&area(566.0, 40.0, 296.0, 403.0)), &[], &s).is_empty());
    }

    /// A Windows 11 computer: its scale, what it says of a window's frame, and its screen.
    struct Pc {
        scale: f32,
        border: f32,
        top: f32,
        line: f32,
        screen: Area,
    }

    /// A Surface Pro 7 and a Surface Go 3. Worked out from the frames in the audit's logs, not
    /// read from the PCs: at 200 % a window put 7 (14 pixels) left of the screen's edge showed
    /// 1.5 (3 pixels) left of it, 2 wider and 30 higher than its inside.
    const PRO_7: Pc =
        Pc { scale: 2.0, border: 13.0, top: 58.0, line: 2.0, screen: Area { x: 0.0, y: 0.0, w: 1368.0, h: 864.0 } };
    const GO_3: Pc = Pc { scale: 1.5, border: 11.0, top: 45.0, line: 2.0, screen: SMALL };

    impl Pc {
        fn edges(&self) -> places::Edges {
            places::Edges::windows(self.border, self.top, self.line, self.scale)
        }

        /// What shows of a window with an inside of `w` × `h` put at `at`, in whole pixels.
        fn shows(&self, at: &Area, (w, h): (f32, f32)) -> Area {
            let (x, y) = self.edges().outer(at);
            let s = self.scale;
            let px = |v: f32| (v * s).round();
            Area {
                x: (px(x) + self.border - self.line) / s,
                y: px(y) / s,
                w: (px(w) + 2.0 * self.line) / s,
                h: (px(h) + self.top + self.line) / s,
            }
        }

        /// Opens a Speed bar and returns what shows of it.
        fn speed_bar(&self, main: &Area, tile: Area, quick: Option<Area>, others: &[Area]) -> Area {
            const INSIDE: (f32, f32) = (360.0, 124.0);
            let size = self.edges().shown(INSIDE);
            self.shows(&places::speed_bar(size, &self.screen, main, Some(tile), quick, others), INSIDE)
        }
    }

    /// What is used when Windows will not say is its own size where that is known.
    #[test]
    fn the_sizes_used_without_windows_are_near_its_own() {
        for pc in [PRO_7, GO_3] {
            assert_eq!(places::Edges::nearly(pc.scale), (pc.border, pc.top), "at {}", pc.scale);
        }
        assert_eq!(places::Edges::nearly(1.0), (8.0, 31.0), "as before at 100 %");
    }

    /// Quick edit for a tile, with the main window's frame there on a Pro 7.
    fn quick_on_the_pro_7(main: &Area, tile: &Area) -> Area {
        places::quick_edit(tile, &area(main.x + 1.0, main.y + 54.5, main.w - 2.0, main.h - 116.0))
    }

    /// Seen by the owner on a Surface Pro 7 (200 %), with the frames from its audit (B-196):
    /// near the edges a bar opened a tile's height off its tile, to keep off the place quick
    /// edit would have, though it was not open. The four bars of each spot, in order.
    #[test]
    fn a_speed_bar_opens_right_against_its_tile_at_the_edges() {
        const W: f32 = 220.66667;
        for (main, tiles, went) in [
            (
                area(0.0, 0.0, 1368.0, 864.0),
                [(7.0, 54.5), (1140.5, 54.5), (7.0, 619.0), (687.0, 619.0)].map(|(x, y)| area(x, y, W, 182.125)),
                [(0.0, 427.0), (1006.0, 427.0), (362.0, 457.0), (561.5, 303.0)],
            ),
            (
                area(205.0, 216.0, 957.5, 648.0),
                [(212.0, 270.5), (1003.5, 270.5), (212.0, 673.0), (687.0, 673.0)].map(|(x, y)| area(x, y, 152.25, 128.125)),
                [(18.5, 406.5), (987.5, 406.5), (380.5, 511.0), (388.5, 357.0)],
            ),
        ] {
            let (mut open, mut before): (Vec<Area>, Vec<Area>) = Default::default();
            for (n, (tile, (was_x, was_y))) in tiles.into_iter().zip(went).enumerate() {
                // The two upper ones right below their tiles, the two lower ones right above,
                // over the middle as near as the screen lets.
                let at = PRO_7.speed_bar(&main, tile, None, &[]);
                let y = if n < 2 { tile.bottom() + GAP } else { tile.y - GAP - at.h };
                let x = (tile.x + (tile.w - at.w) / 2.0).clamp(0.0, 1368.0 - at.w);
                assert!((at.x - x).abs() <= 0.5 && (at.y - y).abs() <= 0.5, "bar {n}: {at:?}, tile {tile:?}");
                // With the ones before it open, still against its tile: above or below, or
                // beside it where others are in the way (the lower two at the bottom).
                let at = PRO_7.speed_bar(&main, tile, None, &open);
                let what = format!("bar {n} over {main:?}: {at:?}, tile {tile:?}, others {open:?}");
                assert!((at.apart(&tile) - GAP).abs() <= 0.5, "{what}");
                assert!(bar_faults(&at, &tile, None, &open, &PRO_7.screen).is_empty(), "{what}");
                open.push(at);
                // Where each was is noticed as wrong now.
                let was = area(was_x, was_y, 362.0, 154.0);
                assert!(!bar_faults(&was, &tile, None, &before, &PRO_7.screen).is_empty(), "{n}: {was:?}");
                before.push(was);
            }
        }
    }

    /// With quick edit open it is kept clear of, right against the tile where that can be.
    #[test]
    fn a_speed_bar_keeps_off_quick_edit_while_it_is_open() {
        // Tile 8 with the main window in the middle, and tile 0 with it filling the screen,
        // where nowhere right below or above the tile is clear.
        for (main, tile, against) in [
            (area(205.0, 108.0, 957.5, 648.0), area(528.5, 296.5, 152.25, 128.125), true),
            (area(0.0, 0.0, 1368.0, 864.0), area(7.0, 54.5, 220.66667, 182.125), false),
        ] {
            let quick = quick_on_the_pro_7(&main, &tile);
            let closed = PRO_7.speed_bar(&main, tile, None, &[]);
            assert!(closed.covers(&quick) > 1000.0, "it plays no part while closed: {closed:?}");
            let at = PRO_7.speed_bar(&main, tile, Some(quick), &[]);
            // Up to half a pixel's strip of it, from rounding.
            assert!(at.covers(&quick) <= 0.25 * at.h, "{at:?} over {quick:?}");
            assert_eq!((at.apart(&tile) - GAP).abs() <= 0.5, against, "{at:?}, tile {tile:?}");
            let faults = bar_faults(&at, &tile, Some(&quick), &[], &PRO_7.screen);
            assert!(faults.is_empty(), "{faults:?}");
        }
        // No room clear of it on a cramped screen: right against the tile all the same.
        let s = area(0.0, 0.0, 700.0, 480.0);
        let (tile, quick) = (area(200.0, 180.0, 90.0, 80.0), area(306.0, 20.0, 296.0, 403.0));
        let at = places::speed_bar((360.0, 156.0), &s, &s, Some(tile), Some(quick), &[]);
        assert_eq!((at.x, at.y), (65.0, 268.0));
        assert!(bar_faults(&at, &tile, Some(&quick), &[], &s).is_empty());
    }

    /// From the same audit: the bars already open were counted without the line round them, so
    /// the next one, with room only right against one, lay over its edge.
    #[test]
    fn a_speed_bar_against_another_does_not_lie_over_its_edge() {
        // Tile 18 with the main window at the bottom, and filling the screen.
        for (main, tile, others) in [
            (
                area(203.5, 216.0, 957.5, 648.0),
                area(210.5, 673.0, 152.25, 128.125),
                [area(15.5, 406.5, 362.0, 154.0), area(984.5, 406.5, 362.0, 154.0)],
            ),
            (
                area(-1.5, 0.0, 1368.0, 864.0),
                area(5.5, 619.0, 220.66667, 182.125),
                [area(-1.5, 427.0, 362.0, 154.0), area(1004.5, 427.0, 362.0, 154.0)],
            ),
        ] {
            let quick = quick_on_the_pro_7(&main, &tile);
            // Bubble knows them by their insides, below a title bar of 29.
            let known = others.map(|o| {
                let inside = area(o.x + 1.0, o.y + 29.0, 360.0, 124.0);
                PRO_7.edges().around(&inside, o.y)
            });
            assert_eq!(known, others);
            for quick in [None, Some(quick)] {
                let at = PRO_7.speed_bar(&main, tile, quick, &known);
                for o in &others {
                    assert_eq!(at.covers(o), 0.0, "{at:?} over {o:?}");
                }
                let faults = bar_faults(&at, &tile, quick.as_ref(), &others, &PRO_7.screen);
                assert!(faults.is_empty(), "{faults:?}");
            }
        }
    }

    /// What shows is where it was put, to the pixel, at each scale (it was 1.5 to the left).
    #[test]
    fn a_window_shows_where_it_was_put_at_every_scale() {
        // The other scales with sizes near Windows' own.
        let near = [1.0, 1.25, 1.75].map(|scale| {
            let (border, top) = places::Edges::nearly(scale);
            let line = if scale < 1.5 { 1.0 } else { 2.0 };
            Pc { scale, border, top, line, screen: area(0.0, 0.0, 1920.0 / scale, 1200.0 / scale) }
        });
        for pc in near.into_iter().chain([PRO_7, GO_3]) {
            let (w, h) = pc.edges().shown((860.0, 652.0));
            for (x, y) in [(0.0, 0.0), (pc.screen.w - w, 10.0), (204.0, 60.0)] {
                let put = area(x, y, w, h);
                let at = pc.shows(&put, (860.0, 652.0));
                for (a, b) in [(at.x, x), (at.y, y), (at.w, w), (at.h, h)] {
                    assert!((a - b).abs() <= 0.5 / pc.scale + 0.001, "{at:?}, put at {put:?}");
                }
            }
        }
    }

    /// The error found on the Surfaces: every window 1.5 (at 150 %: 1.33) too far left.
    #[test]
    fn the_audit_notices_a_window_a_little_to_the_side() {
        let put = area(300.0, 100.0, 862.0, 684.0);
        let screen = area(0.0, 0.0, 1368.0, 864.0);
        for by in [1.33, 1.5] {
            let at = area(put.x - by, put.y, put.w, put.h);
            assert_eq!(not_at(&at, &put).len(), 1, "{by}");
            let edge = area(-by, put.y, put.w, put.h);
            assert!(off_screen(&edge, &screen), "{by}");
        }
        // Windows' and a Mac's whole pixels are no fault.
        assert!(not_at(&area(299.5, 100.5, 863.0, 684.5), &put).is_empty());
    }

    /// The Speed bars the audit opens at each spot, and whether with quick edit open.
    const BARS: [(i32, bool); 9] = [
        (0, false),
        (5, false),
        (18, false),
        (21, false),
        (8, false),
        (9, false),
        (WITH_QUICK[0] as i32, true),
        (WITH_QUICK[1] as i32, true),
        (WITH_QUICK[2] as i32, true),
    ];

    /// Windows in whole pixels, as Windows makes them at each scale, are no fault either.
    #[test]
    fn the_audit_passes_windows_in_whole_pixels() {
        // Usable screens in pixels.
        for (scale, w, h) in [
            (1.0, 1920.0, 1032.0),
            (1.0, 1366.0, 728.0),
            (1.25, 1920.0, 1020.0),
            (1.5, 1920.0, 1008.0),
            (1.5, 1920.0, 1280.0),
            (1.75, 1920.0, 996.0),
            (1.75, 2880.0, 1716.0),
            (2.0, 2736.0, 1728.0),
        ] {
            for line in [1.0, 2.0] {
                let (border, top) = places::Edges::nearly(scale);
                let s = area(0.0, 0.0, w / scale, h / scale);
                let pc = Pc { scale, border, top, line, screen: s };
                let e = pc.edges();
                for spot in SPOTS {
                    let what = format!("{spot:?} at {scale}, a line of {line}");
                    let to = wanted(spot, &s);
                    let m = pc.shows(&to, (to.w - 2.0 * e.line, to.h - e.title));
                    assert!(not_at(&m, &to).is_empty(), "main window {what}: {m:?}, {to:?}");
                    for (full, least) in [((860.0, 652.0), 616.0), ((920.0, 588.0), 420.0), ((940.0, 480.0), 260.0)] {
                        let inside = (full.0, places::side_that_fits(full.1, least, e.title, s.h));
                        let at = pc.shows(&places::over(&m, &s, e.shown(inside)), inside);
                        let px = |v: f32| (v * scale).round() / scale;
                        let faults = tool_faults(&at, (px(inside.0), px(inside.1)), full, least, &m, &s);
                        assert!(faults.is_empty(), "{full:?} {what}: {faults:?}");
                    }
                    let wall = area(m.x + e.line, m.y + 58.0, m.w - 2.0 * e.line, m.h - 120.0);
                    let (w, h) = ((wall.w - 42.0) / 6.0, (wall.h - 18.0) / 4.0);
                    let mut open: Vec<Area> = Vec::new();
                    for (cell, with_quick) in BARS {
                        if cell == 8 || with_quick {
                            open.clear();
                        }
                        let (c, r) = ((cell % 6) as f32, (cell / 6) as f32);
                        let tile = area(wall.x + 6.0 + (w + 6.0) * c, wall.y + (h + 6.0) * r, w, h);
                        let quick = with_quick.then(|| places::quick_edit(&tile, &wall));
                        let put = places::speed_bar(e.shown((360.0, 124.0)), &s, &m, Some(tile), quick, &open);
                        let at = pc.shows(&put, (360.0, 124.0));
                        assert!(not_at(&at, &put).is_empty(), "tile {cell} {what}: {at:?}, {put:?}");
                        let faults = bar_faults(&at, &tile, quick.as_ref(), &open, &s);
                        assert!(faults.is_empty(), "tile {cell} {what}: {faults:?}");
                        open.push(at);
                    }
                }
            }
        }
    }

    /// The faults looked for are the ones `places` avoids: whatever it works out passes.
    #[test]
    fn the_audit_passes_what_the_rules_work_out() {
        for s in [
            SMALL,
            area(0.0, 25.0, 1470.0, 850.0),
            area(-1920.0, -300.0, 1920.0, 1032.0),
            area(0.0, 0.0, 1097.0, 638.0),
            area(0.0, 0.0, 1097.0, 569.0),
            area(0.0, 0.0, 960.0, 492.0),
        ] {
            for spot in SPOTS {
                let m = wanted(spot, &s);
                for (full, least) in [((860.0, 652.0), 616.0), ((920.0, 588.0), 420.0), ((940.0, 480.0), 260.0)] {
                    let h = places::side_that_fits(full.1, least, 32.0, s.h);
                    let at = places::over(&m, &s, (full.0, h + 32.0));
                    let faults = tool_faults(&at, (full.0, h), full, least, &m, &s);
                    assert!(faults.is_empty(), "{spot:?} {full:?} on {s:?}: {faults:?}");
                }
                let wall = area(m.x, m.y + 58.0, m.w, m.h - 52.0 - 68.0);
                let (w, h) = ((m.w - 42.0) / 6.0, (wall.h - 18.0) / 4.0);
                let mut open: Vec<Area> = Vec::new();
                for (cell, with_quick) in BARS {
                    if cell == 8 || with_quick {
                        open.clear();
                    }
                    let (c, r) = ((cell % 6) as f32, (cell / 6) as f32);
                    let tile = area(wall.x + 6.0 + (w + 6.0) * c, wall.y + (h + 6.0) * r, w, h);
                    let quick = with_quick.then(|| places::quick_edit(&tile, &wall));
                    let at = places::speed_bar((360.0, 156.0), &s, &m, Some(tile), quick, &open);
                    let faults = bar_faults(&at, &tile, quick.as_ref(), &open, &s);
                    assert!(faults.is_empty(), "{spot:?} tile {cell} on {s:?}: {faults:?}");
                    open.push(at);
                }
            }
        }
    }
}
