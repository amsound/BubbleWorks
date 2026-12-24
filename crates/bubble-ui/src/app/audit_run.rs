//! The graphics audit's script (see `crate::audit`): once start-up is over, a fixed
//! run of actions on the test session, timed from each action to the main window's next
//! finished frame, with drawing time and processor use per phase, and screenshots.
//! Results go to `results.json` in the audit folder (written last, so its presence means
//! the run finished), then Bubble quits.

use super::*;
#[path = "audit_places.rs"]
pub(crate) mod audit_places;
use std::rc::Weak;
use std::fmt::Write as _;

/// One step of the script.
#[derive(Clone)]
enum Step {
    /// Measure for this long (ms): frames, drawing time, processor use.
    Phase(&'static str, u64),
    /// Wait this long (ms) without measuring.
    Wait(u64),
    /// Show this page (0-based).
    Page(usize),
    /// Toggle Edit mode.
    Edit,
    /// Play the first N carts on the page shown.
    Play(usize),
    /// Play the Nth cart on the page shown (0-based).
    PlayAt(usize),
    StopAll,
    /// The progress style: 0 bar, 1 clock, 2 countdown only.
    Progress(u8),
    /// A screenshot of the main window, or of an open window.
    Shot(&'static str),
    OpenSetup,
    /// Cart Setup for the cart labelled "Lead silence".
    OpenSetupLead,
    /// One of Cart Setup's buttons ("top-and-tail", "zoom-fit").
    SetupAction(&'static str),
    CloseSetup,
    /// Play or pause in Cart Setup (its meters and playhead move).
    SetupPlay,
    /// Quick edit for the first cart (Edit mode), and closing it.
    QuickEdit,
    /// Quick edit for the Nth cart on the page (0-based; Edit mode).
    QuickEditAt(usize),
    /// The window's appearance: 1 light, 2 dark (not saved to the preferences).
    Appearance(i32),
    /// The appearance shown as Settings > Appearance shows it (not saved).
    Choose(bubble_core::prefs::Appearance),
    CloseQuickEdit,
    /// Edit mode on or off (not toggled).
    EditMode(bool),
    OpenSettings,
    /// Settings opened at a page (0 Appearance, 1 Playback, 2 Audio, 3 Controllers, …).
    OpenSettingsAt(i32),
    /// Settings: open the output at this row (-1: none).
    OpenOutput(i32),
    /// Step to next on, in a tile range From–To (0: Active page), moved on `n` tiles.
    Advance(u32, u32, i32),
    /// Edit mode on or off as the menu does it (Step to next's mark and the selection
    /// follow each other).
    EditByMenu,
    /// Settings: press a button of this computer's part (`action`) or the session's
    /// (`s-action`, when true).
    SettingsAction(&'static str, bool),
    CloseSettings,
    OpenSession,
    CloseSession,
    OpenLog,
    CloseLog,
    /// The first cart's Speed Bar, and closing it.
    OpenSpeedBar,
    CloseSpeedBar,
    /// One of the first Speed Bar's actions ("x0", "x1", "reset").
    SpeedAction(&'static str),
    /// Cart Setup's settings card shown or hidden (its chevron).
    SetupSettings(bool),
    /// Cart Setup resized to (width, height) in logical pixels.
    SetupSize(f32, f32),
    /// Opens the audit session again (its carts keep their ids), as Open does.
    Reopen,
    /// A mouse click in Cart Setup at (x, y) in logical pixels.
    SetupClick(f32, f32),
    /// Text typed into whatever has the keyboard in Cart Setup.
    SetupType(&'static str),
    /// Part of the check of where windows open (`audit_places.rs`).
    Places(audit_places::PlacesStep),
}

fn script() -> Vec<Step> {
    use Step::*;
    // BUBBLE_AUDIT_SCRIPT=reopen: a cart playing while the session is opened again,
    // with the wall caught as it loads.
    // BUBBLE_AUDIT_SCRIPT=fields: Cart Setup, clicking from Trim in straight to Trim
    // out (and on to Label) with typing in each; BUBBLE_AUDIT_CLICKS="x,y;x,y;x,y".
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("fields") {
        let pts: Vec<(f32, f32)> = std::env::var("BUBBLE_AUDIT_CLICKS")
            .unwrap_or_default()
            .split(';')
            .filter_map(|p| {
                let (x, y) = p.split_once(',')?;
                Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
            })
            .collect();
        let mut v = vec![Wait(2500), OpenSetup, Wait(1500), Shot("cart-setup")];
        let texts = ["5", "7", "x"];
        for (k, (x, y)) in pts.into_iter().enumerate() {
            v.extend([SetupClick(x, y), Wait(400), SetupType(texts[k % 3]), Wait(300)]);
            v.push(Shot(["cart-setup-trim", "cart-setup-sections", "cart-setup-playing"][k % 3]));
        }
        v.push(Wait(500));
        return v;
    }
    // BUBBLE_AUDIT_SCRIPT=places: where the windows open (`audit_places.rs`).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("places") {
        return audit_places::script();
    }
    // BUBBLE_AUDIT_SCRIPT=quickedit: quick edit on the third cart (green, looping, so a
    // chosen swatch and Loop on show), dark then light: quick-edit-dark.png and
    // quick-edit-light.png, whole-window shots with the panel open.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("quickedit") {
        return vec![
            Wait(2500),
            Appearance(2),
            QuickEditAt(2),
            Wait(1000),
            Shot("quick-edit-dark"),
            Appearance(1),
            Wait(600),
            Shot("quick-edit-light"),
            CloseQuickEdit,
            Wait(300),
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=settings: every Settings page dark (settings-<n>-<page>-dark.png),
    // then Audio and Controllers light, against the design pack.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("settings") {
        const PAGES: [&str; 7] =
            ["appearance", "playback", "audio", "controllers", "pages", "groups", "session"];
        let mut steps = vec![Wait(2500), Appearance(2)];
        for (i, page) in PAGES.iter().enumerate() {
            steps.extend([OpenSettingsAt(i as i32), Wait(1000)]);
            steps.push(Shot(Box::leak(format!("settings-{i}-{page}-dark").into_boxed_str())));
        }
        steps.extend([OpenSettingsAt(2), OpenOutput(0), Wait(600), Shot("settings-2b-audio-open-dark")]);
        steps.extend([
            SettingsAction("test-start", false),
            Wait(600),
            Shot("settings-2d-audio-testing-dark"),
            SettingsAction("test-mute", false),
            Wait(300),
            Shot("settings-2e-audio-muted-dark"),
            SettingsAction("test-stop", false),
        ]);
        // C is used by a tile, so B and C show as not set up; Add output sets up B.
        steps.extend([OpenSettingsAt(2), Wait(600), Shot("settings-2f-audio-not-set-up-dark")]);
        steps.extend([
            SettingsAction("add-output", false),
            OpenOutput(1),
            Wait(600),
            Shot("settings-2c-audio-added-dark"),
            SettingsAction("revert", false),
            OpenOutput(-1),
        ]);
        steps.extend([
            OpenSettingsAt(5),
            SettingsAction("add-group", true),
            SettingsAction("add-group", true),
            Wait(600),
            Shot("settings-5b-groups-two-dark"),
            SettingsAction("gmove-open", true),
            Wait(600),
            Shot("settings-5c-group-move-dark"),
            SettingsAction("gmove-cancel", true),
        ]);
        steps.extend([
            Advance(3, 30, 2),
            OpenSettingsAt(1),
            Wait(800),
            Shot("settings-1b-playback-step-dark"),
            CloseSettings,
            Wait(800),
            Shot("main-step-dark"),
            EditByMenu,
            Wait(600),
            Shot("main-step-edit-dark"),
            EditByMenu,
            Wait(600),
            Shot("main-step-back-dark"),
        ]);
        steps.extend([Appearance(1), OpenSettingsAt(2), Wait(800), Shot("settings-2-audio-light")]);
        steps.extend([OpenSettingsAt(3), Wait(600), Shot("settings-3-controllers-light")]);
        steps.extend([CloseSettings, Wait(300)]);
        return steps;
    }
    // BUBBLE_AUDIT_SCRIPT=theme: the Playout Log and Settings open over the main window
    // while the appearance is switched as Settings does it (not saved): dark, light, dark, then the
    // system's, 6 s each, for whole-screen captures of the native parts (title bars, the
    // menu bar) taken from outside (B-122). Each choice is written to the log.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("theme") {
        use bubble_core::prefs::Appearance as A;
        let mut steps = vec![Wait(4000), OpenLog, Wait(1000), OpenSettingsAt(0), Wait(5000)];
        for a in [A::Dark, A::Light, A::Dark, A::System] {
            steps.extend([Choose(a), Wait(6000)]);
        }
        steps.extend([CloseSettings, CloseLog, Wait(500)]);
        return steps;
    }
    // BUBBLE_AUDIT_SCRIPT=windows: one kind of window opened and closed again and again
    // (B-114: on the Go 3 no window could be made after about 1.5 h of the soak), to
    // count how many opens it takes. BUBBLE_AUDIT_WINDOW = setup (default), settings,
    // log or speed; BUBBLE_AUDIT_ROUNDS (default 150); BUBBLE_AUDIT_OPEN_MS, how long
    // each stays open (default 1500; longer lets a window's watchdog act, e.g. with
    // BUBBLE_TEST_FAIL_GL_AFTER).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("windows") {
        let rounds: usize = std::env::var("BUBBLE_AUDIT_ROUNDS")
            .ok()
            .and_then(|r| r.parse().ok())
            .unwrap_or(150);
        let (open, close) = match std::env::var("BUBBLE_AUDIT_WINDOW").as_deref() {
            Ok("settings") => (OpenSettings, CloseSettings),
            Ok("log") => (OpenLog, CloseLog),
            Ok("speed") => (OpenSpeedBar, CloseSpeedBar),
            _ => (OpenSetup, CloseSetup),
        };
        let open_ms: u64 = std::env::var("BUBBLE_AUDIT_OPEN_MS")
            .ok()
            .and_then(|r| r.parse().ok())
            .unwrap_or(1500);
        let mut steps = vec![Wait(3000)];
        for _ in 0..rounds {
            steps.extend([open.clone(), Wait(open_ms), close.clone(), Wait(500)]);
        }
        steps.push(Wait(2000));
        return steps;
    }
    // BUBBLE_AUDIT_SCRIPT=setupmem: Cart Setup opened and closed five times, with time
    // between, so a memory sampler outside can see whether each open gives back what it
    // took (B-030).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("setupmem") {
        let mut steps = vec![Wait(5000)];
        for _ in 0..5 {
            steps.extend([OpenSetup, Wait(4000), CloseSetup, Wait(5000)]);
        }
        steps.push(Wait(10000));
        return steps;
    }
    // BUBBLE_AUDIT_SCRIPT=cartsetup: Cart Setup round 5 against its boards: dark with the
    // settings shown and hidden, light shown (cart-setup-r5-*.png).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("cartsetup") {
        return vec![
            Wait(4000),
            Appearance(2),
            OpenSetup,
            Wait(2000),
            Shot("cart-setup-r5-dark-shown"),
            SetupSettings(false),
            Wait(1200),
            Shot("cart-setup-r5-dark-hidden"),
            // Bigger, still hidden: only the waveform grows (nothing hidden shows).
            SetupSize(1100.0, 800.0),
            Wait(1200),
            Shot("cart-setup-r5-dark-hidden-big"),
            SetupSize(860.0, 652.0),
            Wait(800),
            SetupSettings(true),
            Appearance(1),
            Wait(1200),
            Shot("cart-setup-r5-light-shown"),
            Appearance(2),
            SetupAction("sections"),
            Wait(1500),
            Shot("cart-setup-r5-dark-sections"),
            SetupAction("sections"),
            Wait(500),
            CloseSetup,
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=meter: Cart Setup's meter while the first cart plays (one bar
    // per channel of its output; BUBBLE_AUDIT_MONO=1 makes Output A mono,
    // BUBBLE_AUDIT_51=1 5.1 on a silent test device).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("meter") {
        return vec![
            Wait(4000),
            OpenSetup,
            Wait(1500),
            SetupPlay,
            Wait(1500),
            Shot("cart-setup-meter"),
            SetupPlay,
            Wait(300),
            CloseSetup,
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=speedbar: the first cart's Speed Bar stopped and playing (dark),
    // playing (light), then after x0 (halted): speedbar-*.png, against the board.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("speedbar") {
        return vec![
            Wait(4000),
            Appearance(2),
            OpenSpeedBar,
            Wait(1000),
            Shot("speedbar-dark-stopped"),
            PlayAt(0),
            Wait(1000),
            Shot("speedbar-dark-playing"),
            Appearance(1),
            Wait(700),
            Shot("speedbar-light-playing"),
            Appearance(2),
            SpeedAction("x0"),
            Wait(4000),
            Shot("speedbar-dark-halted"),
            StopAll,
            CloseSpeedBar,
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=smoke: every main window and action once, for a built exe's
    // smoke test (scripts/smoke-test.sh checks it finished and exited cleanly): play,
    // Cart Setup, quick edit, Playout Log, Settings, a Speed Bar, another page, stop,
    // reopen the session. One shot at the end.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("smoke") {
        return vec![
            Wait(4000),
            Play(3),
            Wait(800),
            OpenSetup,
            Wait(1500),
            SetupPlay,
            Wait(800),
            CloseSetup,
            Wait(500),
            EditMode(true),
            Wait(500),
            QuickEdit,
            Wait(800),
            CloseQuickEdit,
            Wait(300),
            EditMode(false),
            Wait(500),
            OpenLog,
            Wait(800),
            CloseLog,
            OpenSettings,
            Wait(1000),
            CloseSettings,
            OpenSpeedBar,
            Wait(800),
            CloseSpeedBar,
            Page(1),
            Wait(500),
            Page(0),
            StopAll,
            Wait(800),
            Reopen,
            Wait(2500),
            Shot("smoke-end"),
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=logscroll: the Playout Log open, carts started one at a time,
    // a shot of the log just after each start (log-01.png …) and once all are stopped:
    // whether the newest row is fully in view (B-045).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("logscroll") {
        const NAMES: [&str; 14] = [
            "log-01", "log-02", "log-03", "log-04", "log-05", "log-06", "log-07", "log-08",
            "log-09", "log-10", "log-11", "log-12", "log-13", "log-14",
        ];
        let mut steps = vec![Wait(5000), OpenLog, Wait(1500)];
        for (k, name) in NAMES.iter().enumerate() {
            steps.extend([PlayAt(k), Wait(400), Shot(name)]);
        }
        steps.extend([StopAll, Wait(1500), Shot("log-stopped")]);
        return steps;
    }
    // BUBBLE_AUDIT_SCRIPT=chips: page 1 with hotkey, MIDI, group, output and speed chips
    // on its tiles (B-113), dark then light: chips-dark.png, chips-light.png.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("chips") {
        return vec![
            Wait(4000),
            Appearance(2),
            EditMode(false),
            Wait(800),
            Shot("chips-dark"),
            Appearance(1),
            Wait(800),
            Shot("chips-light"),
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=pagebar: the main window with the page bar dark and light, Edit
    // off and on: pagebar-dark-off.png, pagebar-dark-edit.png, pagebar-light-edit.png,
    // pagebar-light-off.png (compare with the board "Page bar final").
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("pagebar") {
        return vec![
            Wait(5000),
            Appearance(2),
            EditMode(false),
            Wait(800),
            Shot("pagebar-dark-off"),
            EditMode(true),
            Wait(800),
            Shot("pagebar-dark-edit"),
            Appearance(1),
            Wait(800),
            Shot("pagebar-light-edit"),
            EditMode(false),
            Wait(800),
            Shot("pagebar-light-off"),
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=bars: the page bar in Edit mode (the dashed Add page square),
    // the Playout Log (after a few plays, so it has rows) and the first cart's Speed
    // Bar: bars-edit.png, bars-playout-log.png, bars-speed-bar.png.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("bars") {
        return vec![
            // Long enough for the session to finish opening on a slow PC (opening one
            // returns to Show mode), then Edit mode set outright rather than toggled.
            Wait(5000),
            EditMode(true),
            Wait(1500),
            Shot("bars-edit"),
            EditMode(false),
            Wait(300),
            Play(3),
            Wait(1500),
            StopAll,
            Wait(800),
            OpenLog,
            Wait(1000),
            Shot("bars-playout-log"),
            CloseLog,
            Wait(500),
            OpenSpeedBar,
            Wait(1000),
            Shot("bars-speed-bar"),
            CloseSpeedBar,
            Wait(300),
        ];
    }
    // BUBBLE_AUDIT_SCRIPT=progress: one cart, then six started (the short one ends at
    // once, so five play through), playing in each progress style
    // (bar, clock, countdown only), with frames, drawing time and processor use for
    // each (B-070: the countdown only should cost least).
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("progress") {
        let mut s = vec![Wait(1500), Phase("idle", 4000)];
        let phases = [
            (1, ["1 cart, bar", "1 cart, clock", "1 cart, countdown"]),
            (6, ["5 carts, bar", "5 carts, clock", "5 carts, countdown"]),
        ];
        for (n, names) in phases {
            s.extend([Play(n), Wait(800)]);
            for (p, name) in (0..).zip(names) {
                s.extend([Progress(p), Wait(1200), Phase(name, 8000)]);
            }
            s.extend([StopAll, Wait(1500)]);
        }
        s.push(Progress(0));
        return s;
    }
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("reopen") {
        return vec![
            Wait(2500),
            Play(1),
            Wait(800),
            Shot("reopen-a-playing"),
            Reopen,
            Wait(20),
            Shot("reopen-b-20ms"),
            Wait(150),
            Shot("reopen-c-170ms"),
            Wait(500),
            Shot("reopen-d-670ms"),
            Wait(1500),
            Shot("reopen-e-2170ms"),
            Wait(1500),
            Shot("reopen-f-3670ms"),
        ];
    }
    let mut s = vec![Wait(1500), Phase("idle", 3000), Shot("wall")];
    for p in [1, 2, 3, 0, 1, 0] {
        s.extend([Page(p), Wait(700)]);
    }
    // Edit on (with a screenshot: the add-page button), then off and on again: the
    // wall ends as it began.
    s.extend([Edit, Wait(600), Shot("wall-edit")]);
    for _ in 0..3 {
        s.extend([Edit, Wait(600)]);
    }
    s.extend([
        Play(6),
        Wait(800),
        Phase("playing 6", 5000),
        Shot("wall-playing"),
        Progress(1),
        Wait(500),
        Phase("playing 6, clock", 3000),
        Shot("wall-clock"),
        Progress(0),
        Play(22),
        Wait(800),
        Phase("playing all", 4000),
        StopAll,
        Wait(1500),
        OpenSetup,
        Wait(1500),
        Phase("cart setup open", 3000),
        Shot("cart-setup"),
        SetupPlay,
        Wait(800),
        Phase("cart setup playing", 4000),
        Shot("cart-setup-playing"),
        // Back to In while playing, as the owner does (the waveform must stay still).
        SetupAction("to-in"),
        Wait(1500),
        SetupAction("to-in"),
        Wait(1500),
        SetupAction("to-in"),
        Wait(1500),
        SetupAction("zoom-in"),
        SetupAction("zoom-in"),
        Wait(600),
        Shot("cart-setup-zoom2"),
        SetupAction("zoom-in"),
        SetupAction("zoom-in"),
        SetupAction("zoom-in"),
        Wait(600),
        Shot("cart-setup-zoom5"),
        SetupAction("zoom-fit"),
        SetupAction("stop"),
        Wait(500),
        CloseSetup,
        Wait(800),
        OpenSettings,
        Wait(1200),
        Shot("settings"),
        CloseSettings,
        Wait(800),
        OpenSession,
        Wait(1200),
        Shot("session-settings"),
        CloseSession,
        Wait(800),
        OpenLog,
        Wait(1000),
        Shot("playout-log"),
        CloseLog,
        Wait(800),
        QuickEdit,
        Wait(1000),
        Shot("quick-edit"),
        CloseQuickEdit,
        Wait(800),
        OpenSetupLead,
        Wait(1500),
        SetupAction("top-and-tail"),
        Wait(300),
        SetupAction("zoom-fit"),
        Wait(800),
        Shot("cart-setup-trim"),
        SetupAction("sections"),
        Wait(800),
        Shot("cart-setup-sections"),
        SetupAction("sections"),
        Wait(300),
        CloseSetup,
        Wait(800),
        Phase("idle again", 3000),
    ]);
    s
}

/// What is being measured, kept on the interface thread.
#[derive(Default)]
struct Audit {
    /// An action waiting for its first finished frame: (kind, when it was sent).
    pending: Option<(&'static str, Instant)>,
    /// Action to finished frame, in ms, by kind.
    latency: Vec<(&'static str, f64)>,
    /// Frames drawn in the phase being measured (ms each): the main window's, and
    /// other windows' (Cart Setup).
    frames: Option<Vec<f64>>,
    other_frames: Option<Vec<f64>>,
    phases: Vec<String>,
    shots: Vec<String>,
    notes: Vec<String>,
    /// The Mac's menu bar as first seen for the main window.
    menu_bar: Option<crate::window::NativeMenuBar>,
}

thread_local! {
    static AUDIT: RefCell<Option<Audit>> = const { RefCell::new(None) };
}

fn with_audit(f: impl FnOnce(&mut Audit)) {
    AUDIT.with(|a| {
        if let Some(a) = a.borrow_mut().as_mut() {
            f(a);
        }
    });
}

thread_local! {
    /// The main window, to tell its frames from other windows'.
    static MAIN: Cell<usize> = const { Cell::new(0) };
}

/// From the winit backend after each window is drawn (any renderer): frame timing, and
/// the end of an action waiting for the main window's next frame.
fn on_draw(window: &slint::Window, took: Duration) {
    if MAIN.get() != window as *const slint::Window as usize {
        with_audit(|a| {
            if let Some(f) = a.other_frames.as_mut() {
                f.push(took.as_secs_f64() * 1000.0);
            }
        });
        return;
    }
    with_audit(|a| {
        if let Some(frames) = a.frames.as_mut() {
            frames.push(took.as_secs_f64() * 1000.0);
        }
        if let Some((kind, t)) = a.pending.take() {
            a.latency.push((kind, t.elapsed().as_secs_f64() * 1000.0));
        }
    });
}

impl App {
    /// Starts the script, when an audit is running (called once start-up is over).
    pub(super) fn audit_start(&mut self) {
        if crate::audit::folder().is_none() {
            return;
        }
        // The overnight soak has its own loop (no timing hook, no screenshots).
        if crate::audit::soak() {
            super::soak::start(self);
            return;
        }
        AUDIT.with(|a| *a.borrow_mut() = Some(Audit::default()));
        if let Some(ui) = self.ui.upgrade() {
            MAIN.set(ui.window() as *const slint::Window as usize);
        }
        let _ = i_slint_backend_winit::DRAW_HOOK.set(on_draw);
        log_info("audit: started");
        run_step(self.me.clone(), Rc::new(script()), 0);
    }

    fn audit_action(&mut self, kind: &'static str) {
        with_audit(|a| {
            if let Some((k, _)) = a.pending.take() {
                a.notes.push(format!("{k}: no frame was drawn"));
            }
            a.pending = Some((kind, Instant::now()));
        });
    }
}

/// Runs step `i`, then schedules the next.
fn run_step(me: Weak<RefCell<App>>, steps: Rc<Vec<Step>>, i: usize) {
    let Some(app) = me.upgrade() else { return };
    let Some(step) = steps.get(i).cloned() else {
        finish(&app);
        return;
    };
    let mut wait = 50;
    match step {
        Step::Wait(ms) => wait = ms,
        Step::Phase(name, ms) => {
            let cpu = crate::audit::cpu_time();
            let ui_cpu = crate::audit::thread_cpu_time();
            let ticks = super::TICKS.load(Ordering::Relaxed);
            let start = Instant::now();
            with_audit(|a| {
                a.frames = Some(Vec::new());
                a.other_frames = Some(Vec::new());
            });
            let me = me.clone();
            let steps = steps.clone();
            slint::Timer::single_shot(Duration::from_millis(ms), move || {
                let secs = start.elapsed().as_secs_f64();
                let cpu = (crate::audit::cpu_time() - cpu).as_secs_f64();
                let ui_cpu = (crate::audit::thread_cpu_time() - ui_cpu).as_secs_f64();
                let ticks = super::TICKS.load(Ordering::Relaxed) - ticks;
                with_audit(|a| {
                    let other = a.other_frames.take().unwrap_or_default();
                    let other_avg = if other.is_empty() { 0.0 } else { other.iter().sum::<f64>() / other.len() as f64 };
                    let mut f = a.frames.take().unwrap_or_default();
                    f.sort_by(|x, y| x.total_cmp(y));
                    let n = f.len();
                    let avg = if n > 0 { f.iter().sum::<f64>() / n as f64 } else { 0.0 };
                    let pct = |q: f64| if n > 0 { f[((n - 1) as f64 * q) as usize] } else { 0.0 };
                    a.phases.push(format!(
                        "{{\"name\": {}, \"seconds\": {secs:.2}, \"frames\": {n}, \"fps\": {:.1}, \
                         \"draw_avg_ms\": {avg:.2}, \"draw_p95_ms\": {:.2}, \"draw_max_ms\": {:.2}, \
                         \"cpu_percent\": {:.1}, \"ui_cpu_percent\": {:.1}, \"other_cpu_percent\": {:.1}, \
                         \"other_window_fps\": {:.1}, \"other_window_draw_ms\": {:.2}, \
                         \"updates_per_s\": {:.1}}}",
                        json(name),
                        n as f64 / secs,
                        pct(0.95),
                        pct(1.0),
                        cpu / secs * 100.0,
                        ui_cpu / secs * 100.0,
                        (cpu - ui_cpu).max(0.0) / secs * 100.0,
                        other.len() as f64 / secs,
                        other_avg,
                        ticks as f64 / secs
                    ));
                });
                run_step(me, steps, i + 1);
            });
            return;
        }
        Step::Page(p) => act(&app, move |a, i| {
            a.audit_action("page");
            i.push(Intent::SetPage(p));
        }),
        Step::EditByMenu => act(&app, |a, _| {
            a.command(Cmd::ToggleEditMode, &mut Vec::new());
        }),
        Step::EditMode(on) => act(&app, move |a, _| {
            a.audit_action("edit");
            a.edit_mode = on;
        }),
        Step::Edit => act(&app, |a, _| {
            a.audit_action("edit");
            a.edit_mode = !a.edit_mode;
        }),
        Step::Play(n) => act(&app, move |a, i| {
            a.audit_action("play");
            i.extend(a.ids.iter().flatten().copied().take(n).map(Intent::Trigger));
            // As a tap in Edit mode does: the cart played is the one selected.
            if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("reopen") {
                a.selected = a.ids.iter().flatten().next().copied();
            }
        }),
        Step::PlayAt(n) => act(&app, move |a, i| {
            a.audit_action("play");
            i.extend(a.ids.iter().flatten().copied().nth(n).map(Intent::Trigger));
        }),
        Step::StopAll => act(&app, |_, i| i.push(Intent::StopAll(false))),
        Step::Progress(style) => act(&app, move |a, _| {
            a.audit_action("progress style");
            a.core.prefs.tile_progress = style;
        }),
        Step::Shot(name) => shot(&app, name),
        Step::OpenSetup => act(&app, |a, _| {
            if let Some(id) = a.ids.iter().flatten().next().copied() {
                a.open_setup(id);
            }
        }),
        Step::OpenSetupLead => act(&app, |a, _| {
            let snap = a.core.snapshot();
            let lead = snap
                .project
                .pages
                .iter()
                .flat_map(|p| p.cells.iter())
                .find(|c| c.cart.label == "Lead silence")
                .map(|c| c.cart.id);
            if let Some(id) = lead {
                a.open_setup(id);
            }
        }),
        Step::SetupAction(what) => act(&app, move |a, i| {
            let snap = a.core.snapshot();
            if let Some(mut s) = a.setup.take() {
                s.action(what, &snap, i);
                a.setup = Some(s);
            }
        }),
        Step::SetupPlay => act(&app, |a, i| {
            let snap = a.core.snapshot();
            if let Some(mut s) = a.setup.take() {
                s.key("play", false, &snap, i);
                a.setup = Some(s);
            }
        }),
        Step::QuickEdit => act(&app, |a, _| {
            let first = a.ids.iter().enumerate().find_map(|(i, id)| id.map(|id| (i as i32, id)));
            if let Some((idx, id)) = first {
                a.audit_action("quick edit");
                a.edit_mode = true;
                a.selected = Some(id);
                a.open_quick_edit(id, idx);
            }
        }),
        Step::QuickEditAt(n) => act(&app, move |a, _| {
            let cart = a.ids.iter().enumerate().filter_map(|(i, id)| id.map(|id| (i as i32, id))).nth(n);
            if let Some((idx, id)) = cart {
                a.audit_action("quick edit");
                a.edit_mode = true;
                a.selected = Some(id);
                a.open_quick_edit(id, idx);
            }
        }),
        Step::Appearance(n) => act(&app, move |a, _| {
            a.show_appearance(match n {
                1 => Appearance::Light,
                2 => Appearance::Dark,
                _ => Appearance::System,
            });
        }),
        Step::Choose(choice) => act(&app, move |a, _| {
            log_info(&format!("audit: appearance {choice:?} chosen"));
            a.show_appearance(choice);
        }),
        Step::CloseQuickEdit => act(&app, |a, _| {
            a.close_quick_edit();
            a.edit_mode = false;
        }),
        Step::CloseSetup => act(&app, |a, i| a.close_setup(false, i)),
        Step::OpenSettings => act(&app, |a, _| a.open_settings(None)),
        Step::OpenSettingsAt(i) => act(&app, move |a, _| a.open_settings(Some(i))),
        Step::Advance(from, to, moves) => act(&app, move |a, _| {
            let mut c = a.lock();
            c.edit_settings(|s| {
                let st = &mut s.step_to_next;
                st.enabled = true;
                if from > 0 {
                    st.scope = bubble_project::StepScope::Range;
                    st.from = from;
                    st.to = to;
                }
            });
            c.step_move(moves);
        }),
        Step::OpenOutput(i) => act(&app, move |a, _| {
            if let Some(s) = &a.settings {
                s.win.set_open_output(i);
            }
        }),
        Step::SettingsAction(what, session) => act(&app, move |a, _| {
            if let Some(s) = &a.settings {
                let w = s.win.clone_strong();
                if session {
                    w.invoke_s_action(what.into(), 0);
                } else {
                    w.invoke_action(what.into(), 0);
                }
            }
        }),
        Step::CloseSettings | Step::CloseSession => act(&app, |a, _| {
            if let Some(s) = &a.settings {
                let _ = s.win.hide();
            }
            a.close_tool(false);
        }),
        Step::OpenSession => act(&app, |a, _| a.open_settings(Some(1))),
        Step::OpenLog => act(&app, |a, _| a.open_playout_log()),
        Step::CloseLog => act(&app, |a, _| a.close_playout_log()),
        Step::OpenSpeedBar => act(&app, |a, _| {
            if let Some(id) = a.ids.iter().flatten().next().copied() {
                a.open_speed_bar(id);
            }
        }),
        Step::CloseSpeedBar => act(&app, |a, _| {
            for b in a.speed_bars.drain(..) {
                let _ = b.win.hide();
            }
        }),
        Step::SetupSize(w, h) => act(&app, move |a, _| {
            if let Some(s) = &a.setup {
                s.win.window().set_size(slint::LogicalSize::new(w, h));
            }
        }),
        Step::SetupSettings(shown) => act(&app, move |a, _| {
            if let Some(s) = &a.setup {
                s.win.set_settings_shown(shown);
            }
        }),
        Step::SpeedAction(what) => act(&app, move |a, i| {
            let snap = a.core.snapshot();
            if let Some(b) = a.speed_bars.first_mut() {
                b.action(what, &snap, i);
            }
        }),
        Step::SetupClick(x, y) => {
            // The window is taken out first: its callbacks borrow the app themselves.
            let win = app.try_borrow().ok().and_then(|a| a.setup.as_ref().map(|s| s.win.clone_strong()));
            if let Some(win) = win {
                use slint::platform::{PointerEventButton, WindowEvent};
                let w = win.window();
                let position = slint::LogicalPosition::new(x, y);
                w.dispatch_event(WindowEvent::PointerMoved { position });
                w.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
                w.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
            }
        }
        Step::SetupType(text) => {
            // The window is taken out first: its callbacks borrow the app themselves.
            let win = app.try_borrow().ok().and_then(|a| a.setup.as_ref().map(|s| s.win.clone_strong()));
            if let Some(win) = win {
                use slint::platform::WindowEvent;
                let w = win.window();
                for ch in text.chars() {
                    let t: slint::SharedString = ch.to_string().into();
                    w.dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
                    w.dispatch_event(WindowEvent::KeyReleased { text: t });
                }
            }
        }
        Step::Places(audit_places::PlacesStep::Ready(what)) => {
            // The same step again until the window is there and still.
            if !audit_places::ready(&app, what) {
                slint::Timer::single_shot(audit_places::LOOK_EVERY, move || run_step(me, steps, i));
                return;
            }
        }
        Step::Places(what) => act(&app, move |a, _| audit_places::run(a, what)),
        Step::Reopen => act(&app, |_, i| {
            if let Some(p) = std::env::var_os("BUBBLE_AUDIT_SESSION") {
                i.push(Intent::Open(p.into()));
            }
        }),
    }
    slint::Timer::single_shot(Duration::from_millis(wait), move || run_step(me, steps, i + 1));
}

/// A screenshot as `name.png`: of the window the name says, or the main window.
fn shot(app: &Rc<RefCell<App>>, name: &'static str) {
    let Some(dir) = crate::audit::folder() else { return };
    let path = dir.join(format!("{name}.png"));
    let Ok(a) = app.try_borrow() else { return };
    let save = |w: &slint::Window| crate::audit::save_png(w, &path);
    let saved = match name {
        n if n.starts_with("cart-setup-r5-") => a.setup.as_ref().is_some_and(|s| save(s.win.window())),
        "cart-setup" | "cart-setup-trim" | "cart-setup-sections" | "cart-setup-playing" | "cart-setup-zoom2"
        | "cart-setup-zoom5" | "cart-setup-meter" => a.setup.as_ref().is_some_and(|s| save(s.win.window())),
        n if n == "settings" || n.starts_with("settings-") => {
            a.settings.as_ref().is_some_and(|s| save(s.win.window()))
        }
        "session-settings" => a.session_settings.as_ref().is_some_and(|s| save(s.win.window())),
        n if n.starts_with("log-") => a.playout_log.as_ref().is_some_and(|l| save(l.win.window())),
        "playout-log" | "bars-playout-log" => a.playout_log.as_ref().is_some_and(|l| save(l.win.window())),
        n if n == "bars-speed-bar" || n.starts_with("speedbar-") => {
            a.speed_bars.first().is_some_and(|b| save(b.win.window()))
        }
        _ => a.ui.upgrade().is_some_and(|ui| save(ui.window())),
    };
    with_audit(|au| {
        if saved {
            au.shots.push(format!("{name}.png"));
        } else {
            au.notes.push(format!("{name}: no screenshot"));
        }
        look_at_menu_bar(au, name);
    });
}

/// Notes what is wrong with the Mac's menu bar now: it is outside Bubble's windows, so no
/// picture shows it.
fn look_at_menu_bar(au: &mut Audit, name: &str) {
    match crate::window::native_menu_bar() {
        Some(bar) => {
            for fault in menu_bar_faults(&bar, au.menu_bar.as_ref()) {
                au.notes.push(format!("{name}: menu bar: {fault}"));
            }
            if au.menu_bar.is_none() && bar.titles.len() > 2 {
                au.menu_bar = Some(bar);
            }
        }
        None if cfg!(target_os = "macos") => {
            au.notes.push(format!("{name}: no menu bar"));
        }
        None => {}
    }
}

/// What is wrong with the Mac's menu bar. `before` is the bar as first seen with all its
/// menus; every window keeps that one. Until then a bar with only the app menu and Window
/// is no fault here; `finish` notes it if no other ever came.
fn menu_bar_faults(
    bar: &crate::window::NativeMenuBar,
    before: Option<&crate::window::NativeMenuBar>,
) -> Vec<String> {
    let mut out = Vec::new();
    // macOS draws the first menu's name bold, whichever it is.
    if !bar.app_menu_first {
        out.push(format!("the app menu is not first: {:?}", bar.titles));
    }
    if bar.titles.last().is_none_or(|t| t != "Window") {
        out.push(format!("Window is not last: {:?}", bar.titles));
    }
    if !bar.empty.is_empty() {
        out.push(format!("empty menus: {:?}", bar.empty));
    }
    if let Some(b) = before {
        if bar.titles != b.titles {
            out.push(format!("menus changed from {:?} to {:?}", b.titles, bar.titles));
        }
        // Replaced, it is drawn again, in normal weight for a moment or for good (B-137).
        if bar.app_item != b.app_item {
            out.push("the app menu was replaced".into());
        }
    }
    out
}

/// Writes `results.json` and quits.
fn finish(app: &Rc<RefCell<App>>) {
    let Some(dir) = crate::audit::folder() else { return };
    let (scale, size) = app
        .try_borrow()
        .ok()
        .and_then(|a| a.ui.upgrade())
        .map(|ui| {
            let s = ui.window().size();
            (ui.window().scale_factor(), (s.width, s.height))
        })
        .unwrap_or((1.0, (0, 0)));
    let mut audit = AUDIT.with(|a| a.borrow_mut().take()).unwrap_or_default();
    // Some scripts take no pictures: looked at once here whatever ran.
    look_at_menu_bar(&mut audit, "end");
    if cfg!(target_os = "macos") && audit.menu_bar.is_none() {
        audit.notes.push("menu bar: never seen with Bubble's own menus".into());
    }
    let mut latency = String::new();
    for kind in ["page", "edit", "play", "progress style", "quick edit"] {
        let v: Vec<String> = audit
            .latency
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, ms)| format!("{ms:.1}"))
            .collect();
        let _ = write!(
            latency,
            "{}{}: [{}]",
            if latency.is_empty() { "" } else { ", " },
            json(kind),
            v.join(", ")
        );
    }
    let machine = crate::audit::machine_name();
    let renderer = std::env::var("BUBBLE_RENDERER").unwrap_or_else(|_| "femtovg".into());
    let list = |v: &[String]| v.iter().map(|s| json(s)).collect::<Vec<_>>().join(", ");
    let text = format!(
        "{{\n  \"bubble\": {},\n  \"renderer\": {},\n  \"machine\": {},\n  \"os\": {},\n  \
         \"arch\": {},\n  \"scale\": {scale},\n  \"window\": [{}, {}],\n  \
         \"latency_ms\": {{{latency}}},\n  \"phases\": [\n    {}\n  ],\n  \"shots\": [{}],\n  \
         \"notes\": [{}]\n}}\n",
        json(env!("CARGO_PKG_VERSION")),
        json(&renderer),
        json(&machine),
        json(std::env::consts::OS),
        json(std::env::consts::ARCH),
        size.0,
        size.1,
        audit.phases.join(",\n    "),
        list(&audit.shots),
        list(&[audit.notes, audit_places::missing()].concat()),
    );
    // The log of this run, beside the results.
    if let Some(log) = bubble_core::log::dir() {
        let _ = std::fs::copy(log.join("bubble.log"), dir.join("bubble.log"));
    }
    match std::fs::write(dir.join("results.json"), text) {
        Ok(()) => log_info("audit: finished"),
        Err(e) => log_info(&format!("audit: results not written: {e}")),
    }
    let _ = slint::quit_event_loop();
}

/// A JSON string.
fn json(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::menu_bar_faults;
    use crate::window::NativeMenuBar;

    fn bar(titles: &[&str]) -> NativeMenuBar {
        NativeMenuBar {
            titles: titles.iter().map(|t| t.to_string()).collect(),
            app_item: 1,
            app_menu_first: titles[0] == "BubbleWorks",
            empty: Vec::new(),
        }
    }

    #[test]
    fn menu_bar_faults_are_noticed() {
        let good = bar(&["BubbleWorks", "File", "Edit", "Window"]);
        let short = bar(&["BubbleWorks", "Window"]);
        assert!(menu_bar_faults(&good, None).is_empty());
        assert!(menu_bar_faults(&good, Some(&good)).is_empty());
        assert!(menu_bar_faults(&short, None).is_empty());
        assert_eq!(menu_bar_faults(&short, Some(&good)).len(), 1);
        let moved = bar(&["Window", "BubbleWorks", "File", "Edit"]);
        assert_eq!(menu_bar_faults(&moved, Some(&good)).len(), 3);
        let mut replaced = good.clone();
        replaced.app_item = 2;
        replaced.empty.push("Edit".into());
        assert_eq!(menu_bar_faults(&replaced, Some(&good)).len(), 2);
    }
}
