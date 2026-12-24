//! The overnight soak, a test aid (`BUBBLE_AUDIT=<folder> BUBBLE_AUDIT_SCRIPT=soak`, see
//! `crate::audit`): for hours, one random action every one to three seconds, covering
//! what a show does (triggers, stops, page changes, edits, undo, saving, Cart Setup,
//! quick edit, Speed Bars, the Playout Log, Settings, Edit mode, appearance, hot keys),
//! with a line of health figures in the log every five minutes (memory, handles,
//! graphics objects, threads, and counts of what was done and what went wrong), so a
//! leak or a slow decline shows in the morning. It ends with a final line and quits.
//!
//! It runs on Slint timers on the interface thread and never waits. Actions go the
//! ways the interface sends them (intents, the same calls the windows make), hot keys
//! through a thread of their own that locks the controller as the hot key thread does.
//! No screenshots (the PNG encode stalls the interface thread). An action that cannot
//! be done (no empty cell, nothing playing) is skipped without a word; an unexpected
//! failure is logged as `soak: …` and counted.
//!
//! Environment: `BUBBLE_SOAK_HOURS` (default 8), `BUBBLE_SOAK_SEED` (a number; the
//! random sequence, so a run can be repeated), `BUBBLE_SOAK_SESSION` (a `.bubble` file
//! to open instead of the generated session; it is saved into, so use a copy).

use super::*;
use std::rc::Weak;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::Sender;

use bubble_control::LogKind;
use bubble_core::app::HELD_LINE;
use bubble_project::{BindingSource, Curve};

/// Lines in the log that look like a failure, and "interface stalled" lines, counted as
/// they are written (see [`tap`]); the soak's own failures are added to the first.
static ERRORS: AtomicU64 = AtomicU64::new(0);
static STALLS: AtomicU64 = AtomicU64::new(0);
/// The problems kept for a quiet moment since the last look: counted as they were logged, and
/// not again when they come up (see [`problems`]).
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Times the main window stopped drawing while a tile played.
static STILL: AtomicU64 = AtomicU64::new(0);

/// How long the main window may draw nothing while a tile plays: its countdown changes at
/// least once a second.
const STILL_AFTER: Duration = Duration::from_secs(5);

/// How often the health line is written.
const HEALTH_EVERY: Duration = Duration::from_secs(300);
/// Failures written out in full; later ones are only counted.
const FAILS_LOGGED: u32 = 60;
/// More carts than this playing: everything is faded out (as an operator would).
const MOST_PLAYING: usize = 10;

const COLOURS: &[&str] = &[
    "#1F4E79", "#7A1F5C", "#2E7D32", "#C62828", "#F9A825", "#00838F", "#4E342E", "#FF7043",
];
const GAINS: &[f32] = &[-6.0, -3.0, 0.0, 0.0, 3.0];
const FADES_MS: &[Option<u32>] = &[None, Some(250), Some(500), Some(1000), Some(2000)];
const SPEEDS: &[f32] = &[0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
const SUFFIX: &str = " (soak)";

/// Every line the log is given (any thread, never logs itself, cheap): counts failures
/// and stalls. Installed only by the soak.
fn tap(msg: &str) {
    // Slow lock holds name the action (cart and page names, paths), which may contain
    // any word: counted by the health line's own figures, not as errors.
    if msg.starts_with("soak") || msg.starts_with("session lock held") {
        return;
    }
    // Whatever its words: several may be joined by the time they come up.
    if let Some(problem) = msg.strip_prefix(HELD_LINE) {
        ERRORS.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut held) = HELD.lock() {
            held.push(problem.into());
        }
        return;
    }
    let l = msg.to_ascii_lowercase();
    if l.contains("interface stalled") {
        STALLS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    const WORDS: &[&str] = &[
        "failed", "failure", "could not", "couldn't", "cannot", "can't", "unable", "refus", "rejected",
        "error", "panic", "not written", "not done", "not saved",
    ];
    if WORDS.iter().any(|w| l.contains(w)) {
        ERRORS.fetch_add(1, Ordering::Relaxed);
    }
}

/// A small repeatable random source (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// 0..n (0 when n is 0).
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() >> 11) as usize % n }
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    /// A duration from lo to hi seconds.
    fn secs(&mut self, lo: u64, hi: u64) -> Duration {
        Duration::from_millis(1000 * lo + self.below(((hi - lo) * 1000 + 1) as usize) as u64)
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> Option<&'a T> {
        v.get(self.below(v.len()))
    }
}

/// What has been done, as counted by the soak.
#[derive(Clone, Copy, Default)]
struct Counts {
    actions: u64,
    starts: u64,
    ends: u64,
    saves: u64,
    setups: u64,
    /// Undo and redo steps.
    undo: u64,
    keys: u64,
}

/// The windows the soak closes again after a while.
#[derive(Clone, Copy)]
enum Win {
    QuickEdit,
    SpeedBars,
    Log,
    Settings,
    Session,
}
const WINS: [Win; 5] = [Win::QuickEdit, Win::SpeedBars, Win::Log, Win::Settings, Win::Session];

struct Soak {
    picture: Picture,
    app: Weak<RefCell<App>>,
    rng: Rng,
    start: Instant,
    end: Instant,
    c: Counts,
    /// How much of the controller's log has been counted.
    log_seen: u64,
    next_save: Instant,
    next_setup: Instant,
    next_health: Instant,
    setup_close_at: Option<Instant>,
    /// The next Cart Setup closes with OK (kept); it alternates with Cancel.
    setup_ok: bool,
    /// When each of `WINS` is to close (None: not open).
    close_at: [Option<Instant>; 5],
    /// An edit to take back at once (a duplicate, a move), and undone steps to redo.
    undo_next: u32,
    redo_next: u32,
    dark: bool,
    keys: Option<Sender<InputEvent>>,
    fails_logged: u32,
    rejects_logged: u32,
}

type Shared = Rc<RefCell<Soak>>;

fn env_f64(name: &str) -> Option<f64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// An unexpected failure: counted, and logged (the first few).
fn fail(s: &mut Soak, what: &str) {
    ERRORS.fetch_add(1, Ordering::Relaxed);
    note(s, what);
}

/// Logs a failure (the first few) that is counted already.
fn note(s: &mut Soak, what: &str) {
    if s.fails_logged < FAILS_LOGGED {
        s.fails_logged += 1;
        log_info(&format!("soak: {what}"));
    }
}

// ---- health ----

/// What the system says about this process.
#[derive(Clone, Copy, Default)]
struct Os {
    working_set: u64,
    private: u64,
    handles: u32,
    gdi: u32,
    user: u32,
    threads: u32,
}

#[cfg(windows)]
fn os_figures() -> Os {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetCurrentProcessId, GetGuiResources,
        GetProcessHandleCount,
    };
    let mut os = Os::default();
    // SAFETY: the process's own pseudo-handle, and local structs of the sizes given.
    unsafe {
        let me = GetCurrentProcess();
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = K32GetProcessMemoryInfo(me, (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(), m.cb);
        if ok != 0 {
            os.working_set = m.WorkingSetSize as u64;
            os.private = m.PrivateUsage as u64;
        }
        let mut handles = 0u32;
        if GetProcessHandleCount(me, &mut handles) != 0 {
            os.handles = handles;
        }
        os.gdi = GetGuiResources(me, GR_GDIOBJECTS);
        os.user = GetGuiResources(me, GR_USEROBJECTS);
        let pid = GetCurrentProcessId();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
            let mut t: THREADENTRY32 = std::mem::zeroed();
            t.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut more = Thread32First(snap, &mut t) != 0;
            while more {
                if t.th32OwnerProcessID == pid {
                    os.threads += 1;
                }
                more = Thread32Next(snap, &mut t) != 0;
            }
            CloseHandle(snap);
        }
    }
    os
}

/// A Mac: resident memory as `ws` and the footprint Activity Monitor shows as `private`;
/// the other figures are Windows' own and read 0.
#[cfg(target_os = "macos")]
fn os_figures() -> Os {
    let mut os = Os::default();
    // SAFETY: a zeroed struct of the kind asked for, for this process.
    unsafe {
        let mut u: libc::rusage_info_v4 = std::mem::zeroed();
        if libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, (&raw mut u).cast()) == 0 {
            os.working_set = u.ri_resident_size;
            os.private = u.ri_phys_footprint;
        }
    }
    os
}

/// Not measured elsewhere; the figures read 0.
#[cfg(not(any(windows, target_os = "macos")))]
fn os_figures() -> Os {
    Os::default()
}

/// The dropouts counted this run (as the alerts say them), and by kind.
type Audio = (u64, bubble_core::app::dropouts::AudioHealth);

fn audio_of(a: &App) -> Audio {
    (a.core.dropouts, a.core.audio_health)
}

/// The health line: Windows' figures for this process, and the counts.
fn health_line(elapsed: Duration, c: Counts, audio: Audio) -> String {
    let (dropouts, h) = audio;
    let os = os_figures();
    // Windows and graphics contexts alive now: a closed window's not given back climbs.
    let live = i_slint_backend_winit::live::counts();
    let mb = |b: u64| (b + (1 << 19)) >> 20;
    format!(
        "soak health: {} elapsed, ws {} MB, private {} MB, handles {}, gdi {}, user {}, threads {}; \
         actions {}, starts {}, saves {}, setup opens {}, undo {}, errors {}, stalls {}, picture stopped {}, \
         dropouts {}, \
         device starved {}, device stalled {}, overloads {}, xruns {}, disk late {}, late callbacks {}, \
         slowest handover margin {}, ends {}, hotkeys {}; windows {}, gl surfaces {}, gl contexts made {}",
        hms(elapsed),
        mb(os.working_set),
        mb(os.private),
        os.handles,
        os.gdi,
        os.user,
        os.threads,
        c.actions,
        c.starts,
        c.saves,
        c.setups,
        c.undo,
        ERRORS.load(Ordering::Relaxed),
        STALLS.load(Ordering::Relaxed),
        if super::REPORTS_FRAMES.load(Ordering::Relaxed) {
            STILL.load(Ordering::Relaxed).to_string()
        } else {
            "not measured".into()
        },
        dropouts,
        h.device_starved,
        h.stalled,
        h.overloads,
        h.xruns,
        h.disk_late,
        h.late_callbacks,
        h.slowest_margin
            .map_or("none".to_string(), |m| format!("{} ms", m.as_millis())),
        c.ends,
        c.keys,
        live.0,
        live.1,
        live.2,
    )
}

// ---- start and the loop ----

/// Starts the soak (called once start-up is over).
pub(super) fn start(a: &mut App) {
    bubble_core::log::set_tap(tap);
    let hours = env_f64("BUBBLE_SOAK_HOURS").filter(|h| *h > 0.0).unwrap_or(8.0);
    let seed = std::env::var("BUBBLE_SOAK_SEED")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0x5EED_B0BB);
    let snap = a.core.snapshot();
    let carts: usize = snap.project.pages.iter().map(|p| p.cells.len()).sum();
    let key_bindings = snap
        .project
        .bindings
        .iter()
        .filter(|b| matches!(b.source, BindingSource::Key { .. }))
        .count();
    log_info(&format!(
        "soak: started: session \"{}\" ({}), {} pages, {} carts, {} audio files, {} key bindings; \
         {hours} h, seed {seed}, one action every 1-3 s, save about every 2 min, Cart Setup about \
         every 1-2 min, health every 5 min, renderer {}",
        snap.project.name,
        snap.path.as_ref().map_or("not saved".into(), |p| p.display().to_string()),
        snap.project.pages.len(),
        carts,
        snap.project.assets.len(),
        key_bindings,
        std::env::var("BUBBLE_RENDERER").unwrap_or_else(|_| "femtovg".into()),
    ));
    let now = Instant::now();
    let mut rng = Rng(if seed == 0 { 0x5EED_B0BB } else { seed });
    for _ in 0..4 {
        rng.next();
    }
    // The hot keys' own thread: it locks the controller and hands it the key, as the
    // keyboard hook's trigger thread does.
    let keys = {
        let (ctrl, repaint) = (a.core.ctrl.clone(), a.core.repaint.clone());
        let (tx, rx) = std::sync::mpsc::channel::<InputEvent>();
        std::thread::Builder::new()
            .name("soak-keys".into())
            .spawn(move || {
                for ev in rx {
                    let mut c = bubble_core::app::timed(&ctrl);
                    c.handle_input(&ev);
                    drop(c);
                    repaint();
                }
            })
            .ok()
            .map(|_| tx)
    };
    let log_seen = a.core.lock().log_total();
    let mut s = Soak {
        app: a.me.clone(),
        end: now + Duration::from_secs_f64(hours * 3600.0),
        start: now,
        c: Counts::default(),
        log_seen,
        next_save: now + rng.secs(100, 130),
        next_setup: now + rng.secs(40, 80),
        next_health: now + HEALTH_EVERY,
        setup_close_at: None,
        setup_ok: false,
        close_at: [None; 5],
        undo_next: 0,
        redo_next: 0,
        dark: false,
        keys,
        fails_logged: 0,
        rejects_logged: 0,
        rng,
        picture: Picture { frames: 0, since: now, told: false, clock: 0.0 },
    };
    log_info(&health_line(Duration::ZERO, s.c, audio_of(a)));
    if carts == 0 {
        fail(&mut s, "the session has no carts (is it open?); nothing to do");
        s.end = now;
    }
    schedule(Rc::new(RefCell::new(s)));
}

/// The next action in one to three seconds.
fn schedule(s: Shared) {
    let wait = s.borrow_mut().rng.secs(1, 3);
    slint::Timer::single_shot(wait, move || tick(s));
}

fn tick(s: Shared) {
    let Some(app) = s.borrow().app.upgrade() else { return };
    let now = Instant::now();
    if now >= s.borrow().end {
        finish(&app, &s);
        return;
    }
    if now >= s.borrow().next_health {
        s.borrow_mut().next_health = now + HEALTH_EVERY;
        // Windows' figures are gathered on a thread of their own (listing the system's
        // threads takes a moment); the counts are the ones as of now.
        let (elapsed, c) = {
            let s = s.borrow();
            (s.start.elapsed(), s.c)
        };
        let audio = app.try_borrow().map_or_else(|_| Audio::default(), |a| audio_of(&a));
        let _ = std::thread::Builder::new().name("soak-health".into()).spawn(move || {
            bubble_core::log::info(&health_line(elapsed, c, audio));
        });
    }
    let shared = s.clone();
    act(&app, move |a, i| {
        let mut s = shared.borrow_mut();
        step(a, i, &mut s);
    });
    schedule(s);
}

/// The main window's drawing, as last looked at.
struct Picture {
    frames: u64,
    /// When it last drew, or last had nothing moving to draw.
    since: Instant,
    told: bool,
    /// The moving tiles' times added up: unchanged, none of them moves.
    clock: f32,
}

/// A window whose picture has stopped while the show runs on: nothing else in the health
/// line shows it (a Mac soak ran for two hours with its tiles frozen and every count at 0).
fn watch_picture(s: &mut Soak, playing: usize, now: Instant) {
    if !super::REPORTS_FRAMES.load(Ordering::Relaxed) {
        return;
    }
    let frames = super::FRAMES.load(Ordering::Relaxed);
    let p = &mut s.picture;
    if frames != p.frames {
        if p.told {
            let secs = now.duration_since(p.since).as_secs();
            log_info(&format!("soak: the picture moves again after {secs} s"));
        }
        *p = Picture { frames, since: now, told: false, clock: p.clock };
    } else if p.told {
        // Still stopped: counted once.
    } else if playing == 0 {
        p.since = now;
    } else if now.duration_since(p.since) >= STILL_AFTER {
        p.told = true;
        STILL.fetch_add(1, Ordering::Relaxed);
        fail(s, &format!(
            "the picture has stopped: no frame for {} s with {playing} tile(s) playing",
            STILL_AFTER.as_secs()
        ));
    }
}

/// What to do now, once per tick.
fn step(a: &mut App, i: &mut Vec<Intent>, s: &mut Soak) {
    let now = Instant::now();
    scan_log(a, s);
    take_prompts(a, s);
    let snap = a.core.snapshot();
    let setup_open = a.setup.is_some();
    if !setup_open {
        s.setup_close_at = None;
    }
    let playing: Vec<Uuid> = snap
        .runtime
        .iter()
        .filter(|(_, r)| matches!(r.state, Cs::Playing | Cs::Stopping))
        .map(|(id, _)| *id)
        .collect();

    // Only the page shown has countdowns, and only a tile whose time moves changes there: not
    // one in its play delay, held, or nearly stopped.
    let (mut moving, mut clock) = (0, 0.0);
    if let Some(p) = snap.project.pages.get(snap.page) {
        for r in p.cells.iter().filter_map(|cell| snap.runtime.get(&cell.cart.id)) {
            if r.state == Cs::Playing && r.speed > 0.3 {
                moving += 1;
                clock += r.elapsed_s;
            }
        }
    }
    if std::mem::replace(&mut s.picture.clock, clock) == clock {
        moving = 0;
    }
    watch_picture(s, moving, now);

    // Things that follow on from the last action come first.
    if s.undo_next > 0 {
        s.undo_next -= 1;
        i.push(Intent::Undo);
        s.c.undo += 1;
        s.c.actions += 1;
        return;
    }
    if s.redo_next > 0 {
        i.extend((0..s.redo_next).map(|_| Intent::Redo));
        s.c.undo += u64::from(s.redo_next);
        s.redo_next = 0;
        s.c.actions += 1;
        return;
    }
    if playing.len() > MOST_PLAYING {
        i.push(Intent::StopAll(true));
        s.c.actions += 1;
        return;
    }
    // Windows opened earlier close when their time is up.
    for (k, w) in WINS.iter().enumerate() {
        if s.close_at[k].is_some_and(|t| now >= t) {
            s.close_at[k] = None;
            close_window(a, i, s, *w, &snap);
            s.c.actions += 1;
            return;
        }
    }
    // Cart Setup: its actions while it is open, then closed (OK and Cancel by turns).
    if setup_open {
        if s.setup_close_at.is_some_and(|t| now >= t) {
            let keep = s.setup_ok;
            s.setup_ok = !s.setup_ok;
            s.setup_close_at = None;
            a.close_setup(keep, i);
            // OK refused (a play delay that cannot be used): Cancel instead.
            if keep && a.setup.is_some() {
                a.close_setup(false, i);
            }
            s.next_setup = now + s.rng.secs(60, 120);
            s.c.actions += 1;
            return;
        }
        if s.rng.chance(70) && setup_action(a, i, s, &snap) {
            s.c.actions += 1;
            return;
        }
    } else if now >= s.next_setup {
        s.next_setup = now + s.rng.secs(60, 120);
        if open_setup(a, s, &snap) {
            s.c.actions += 1;
            return;
        }
    }
    // Save, as Ctrl+S does.
    if !setup_open && now >= s.next_save {
        s.next_save = now + s.rng.secs(100, 130);
        if snap.path.is_some() {
            a.core.save_or_save_as(&snap, i);
            s.c.actions += 1;
            return;
        }
    }
    // Otherwise something at random (a few tries: some cannot be done just now).
    let all = carts_of(&snap);
    for _ in 0..8 {
        let n = s.rng.below(WEIGHT_TOTAL);
        let mut acc = 0;
        let mut chosen = Act::Idle;
        for (act, w) in ACTS {
            acc += w;
            if n < acc {
                chosen = *act;
                break;
            }
        }
        if setup_open && chosen.needs_main_window() {
            continue;
        }
        match do_act(chosen, a, i, s, &snap, &all, &playing) {
            Some(true) => {
                s.c.actions += 1;
                return;
            }
            Some(false) => continue,
            // Idle: let it play.
            None => return,
        }
    }
}

// ---- counting ----

/// Counts what the controller's log gained since last time: starts, ends, saves and
/// refusals (which count as errors).
fn scan_log(a: &mut App, s: &mut Soak) {
    let mut reasons = Vec::new();
    let mut rejected = 0u64;
    {
        let c = a.core.lock();
        let total = c.log_total();
        let new = total.saturating_sub(s.log_seen) as usize;
        s.log_seen = total;
        let log = c.log();
        for e in log.iter().skip(log.len() - new.min(log.len())) {
            match &e.kind {
                LogKind::Started(_) => s.c.starts += 1,
                LogKind::Ended(_) => s.c.ends += 1,
                LogKind::Info(t) if t.starts_with("Saved ") => s.c.saves += 1,
                LogKind::Rejected(r) => {
                    rejected += 1;
                    reasons.push(format!("refused: {r} ({})", e.label));
                }
                _ => {}
            }
        }
    }
    ERRORS.fetch_add(rejected, Ordering::Relaxed);
    for r in reasons {
        if s.rejects_logged < 20 {
            s.rejects_logged += 1;
            log_info(&format!("soak: {r}"));
        }
    }
}

/// A problem the app would show as an alert is counted, if it is not yet, and cleared (an
/// alert would stand in the way for the rest of the night).
fn take_prompts(a: &mut App, s: &mut Soak) {
    for (counted, what) in problems(a) {
        if counted { note(s, &what) } else { fail(s, &what) }
    }
}

/// Takes the problems the app would show, each with whether [`tap`] has counted it. One kept
/// for a quiet moment comes up as an ordinary one if that moment came first.
fn problems(a: &mut App) -> Vec<(bool, String)> {
    let held = HELD.lock().map(|mut h| std::mem::take(&mut *h)).unwrap_or_default();
    // Counted if nothing is left without those noted. One held before the soak began to
    // listen (last time's crash report) was not.
    let counted = |said: &str| {
        let rest = held.iter().fold(said.to_string(), |rest, h| rest.replacen(h.as_str(), "", 1));
        rest.trim().is_empty()
    };
    let mut all = Vec::new();
    if let Some(e) = a.core.prompts.error.take() {
        all.push((counted(&e), format!("problem shown: {}", e.replace('\n', " / "))));
    }
    if let Some((short, full)) = a.core.prompts.held.take() {
        // A line for each of those held; the log has one for all of it.
        all.push((counted(&full), format!("problem held back: {}", short.replace('\n', " / "))));
    }
    all
}

// ---- the actions ----

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Idle,
    Trigger,
    Burst,
    HotKey,
    StopOne,
    StopPage,
    StopAll,
    StopAllNow,
    Page,
    Edit,
    Duplicate,
    Move,
    UndoRun,
    EditMode,
    QuickEdit,
    SpeedOpen,
    SpeedChange,
    LogOpen,
    SettingsOpen,
    SessionOpen,
    Appearance,
}

impl Act {
    /// What the main window does, which is out of reach while Cart Setup is open (hot
    /// keys, MIDI and the stop buttons' equivalents still work).
    fn needs_main_window(self) -> bool {
        !matches!(
            self,
            Act::Idle
                | Act::Trigger
                | Act::Burst
                | Act::HotKey
                | Act::StopOne
                | Act::StopPage
                | Act::StopAll
                | Act::StopAllNow
        )
    }
}

/// The mix: each action's share (out of `WEIGHT_TOTAL`).
const ACTS: &[(Act, usize)] = &[
    (Act::Trigger, 20),
    (Act::Burst, 6),
    (Act::HotKey, 8),
    (Act::StopOne, 5),
    (Act::StopPage, 3),
    (Act::StopAll, 3),
    (Act::StopAllNow, 2),
    (Act::Idle, 3),
    (Act::Page, 12),
    (Act::Edit, 12),
    (Act::Duplicate, 3),
    (Act::Move, 3),
    (Act::UndoRun, 3),
    (Act::EditMode, 2),
    (Act::QuickEdit, 3),
    (Act::SpeedOpen, 3),
    (Act::SpeedChange, 5),
    (Act::LogOpen, 2),
    (Act::SettingsOpen, 1),
    (Act::SessionOpen, 1),
    (Act::Appearance, 1),
];
const WEIGHT_TOTAL: usize = {
    let mut t = 0;
    let mut k = 0;
    while k < ACTS.len() {
        t += ACTS[k].1;
        k += 1;
    }
    t
};

/// A cart and where it is.
#[derive(Clone, Copy)]
struct CartAt {
    page: usize,
    row: u16,
    col: u16,
    id: Uuid,
    /// Plays audio or is a control button (something a trigger does).
    playable: bool,
    audio: bool,
    plain: bool,
}

fn carts_of(snap: &Snapshot) -> Vec<CartAt> {
    let mut v = Vec::new();
    for (p, page) in snap.project.pages.iter().enumerate() {
        for cell in &page.cells {
            let c = &cell.cart;
            v.push(CartAt {
                page: p,
                row: cell.row,
                col: cell.col,
                id: c.id,
                playable: c.asset.is_some() || c.control.is_some(),
                audio: c.asset.is_some() && c.control.is_none(),
                plain: c.control.is_none() && c.sections.is_none(),
            });
        }
    }
    v
}

/// A cart from `list`, on the page shown more often than not.
fn pick(rng: &mut Rng, snap: &Snapshot, list: &[CartAt], ok: impl Fn(&CartAt) -> bool) -> Option<CartAt> {
    let here: Vec<&CartAt> = list.iter().filter(|c| c.page == snap.page && ok(c)).collect();
    if !here.is_empty() && rng.chance(65) {
        return rng.pick(&here).map(|c| **c);
    }
    let any: Vec<&CartAt> = list.iter().filter(|c| ok(c)).collect();
    rng.pick(&any).map(|c| **c)
}

/// An empty cell on a random page.
fn empty_cell(rng: &mut Rng, snap: &Snapshot) -> Option<(usize, u16, u16)> {
    let mut free = Vec::new();
    for (p, page) in snap.project.pages.iter().enumerate() {
        for r in 0..page.rows {
            for c in 0..page.cols {
                if page.cell(r, c).is_none() {
                    free.push((p, r, c));
                }
            }
        }
    }
    rng.pick(&free).copied()
}

/// Does one action. `Some(true)`: done; `Some(false)`: could not be (skipped); `None`:
/// nothing to do on purpose.
fn do_act(
    act: Act,
    a: &mut App,
    i: &mut Vec<Intent>,
    s: &mut Soak,
    snap: &Snapshot,
    all: &[CartAt],
    playing: &[Uuid],
) -> Option<bool> {
    let pages = snap.project.pages.len();
    let done = match act {
        Act::Idle => return None,
        Act::Trigger => match pick(&mut s.rng, snap, all, |c| c.playable) {
            Some(c) => {
                i.push(Intent::Trigger(c.id));
                true
            }
            None => false,
        },
        Act::Burst => {
            let here: Vec<CartAt> = all.iter().filter(|c| c.page == snap.page && c.playable).copied().collect();
            let n = 2 + s.rng.below(3);
            let mut chosen: Vec<Uuid> = Vec::new();
            for _ in 0..n {
                if let Some(c) = s.rng.pick(&here)
                    && !chosen.contains(&c.id)
                {
                    chosen.push(c.id);
                }
            }
            i.extend(chosen.iter().map(|id| Intent::Trigger(*id)));
            !chosen.is_empty()
        }
        Act::HotKey => hot_key(a, i, s, snap),
        Act::StopOne => match s.rng.pick(playing) {
            // A stop with the cart's fade, as a click on a playing cart does.
            Some(id) => {
                a.core.lock().stop_cart(*id, true);
                true
            }
            None => false,
        },
        Act::StopPage => {
            let p = if s.rng.chance(60) { snap.page } else { s.rng.below(pages) };
            i.push(Intent::StopPage(p));
            pages > 0
        }
        Act::StopAll => {
            i.push(Intent::StopAll(true));
            true
        }
        Act::StopAllNow => {
            i.push(Intent::StopAll(false));
            true
        }
        Act::Page => {
            if pages < 2 {
                return Some(false);
            }
            let p = if s.rng.chance(50) {
                // Back and forth to a neighbour.
                if snap.page == 0 || (snap.page + 1 < pages && s.rng.chance(50)) {
                    snap.page + 1
                } else {
                    snap.page - 1
                }
            } else {
                s.rng.below(pages)
            };
            if p == snap.page {
                return Some(false);
            }
            // A click on another page ends quick edit, as a click outside it does.
            a.close_quick_edit();
            s.close_at[0] = None;
            i.push(Intent::SetPage(p));
            true
        }
        Act::Edit => match pick(&mut s.rng, snap, all, |_| true) {
            Some(at) => edit_cart(s, snap, at, i),
            None => false,
        },
        Act::Duplicate => {
            let (Some(from), Some((p, r, c))) =
                (pick(&mut s.rng, snap, all, |c| c.audio), empty_cell(&mut s.rng, snap))
            else {
                return Some(false);
            };
            let Some(clip) = a.core.lock().copy_cart(from.id) else {
                return Some(false);
            };
            i.push(Intent::Paste(p, r, c, clip));
            s.undo_next = 1;
            true
        }
        Act::Move => {
            let (Some(from), Some(to)) = (pick(&mut s.rng, snap, all, |_| true), empty_cell(&mut s.rng, snap)) else {
                return Some(false);
            };
            i.push(Intent::MoveCell((from.page, from.row, from.col), to));
            s.undo_next = 1;
            true
        }
        Act::UndoRun => {
            let n = a.core.lock().undo_len().min(1 + s.rng.below(3));
            if n == 0 {
                return Some(false);
            }
            i.extend((0..n).map(|_| Intent::Undo));
            s.c.undo += n as u64;
            s.redo_next = n as u32;
            true
        }
        Act::EditMode => {
            a.edit_mode = !a.edit_mode;
            true
        }
        Act::QuickEdit => {
            let cell: Vec<(i32, Uuid)> = a
                .ids
                .iter()
                .enumerate()
                .filter_map(|(k, id)| id.map(|id| (k as i32, id)))
                .collect();
            match s.rng.pick(&cell).copied() {
                Some((idx, id)) => {
                    a.edit_mode = true;
                    a.selected = Some(id);
                    a.open_quick_edit(id, idx);
                    s.close_at[0] = Some(Instant::now() + s.rng.secs(4, 12));
                    true
                }
                None => false,
            }
        }
        Act::SpeedOpen => {
            let at = if !playing.is_empty() && s.rng.chance(70) {
                s.rng.pick(playing).copied()
            } else {
                pick(&mut s.rng, snap, all, |c| c.audio).map(|c| c.id)
            };
            match at {
                Some(id) => {
                    a.open_speed_bar(id);
                    s.close_at[1] = Some(Instant::now() + s.rng.secs(8, 25));
                    true
                }
                None => false,
            }
        }
        Act::SpeedChange => {
            if a.speed_bars.is_empty() {
                return Some(false);
            }
            let k = s.rng.below(a.speed_bars.len());
            let what = s.rng.below(10);
            if what < 4 {
                let v = s.rng.pick(SPEEDS).copied().unwrap_or(1.0);
                a.speed_bars[k].speed(v, snap, i);
            } else {
                let name = ["x0", "x1", "reset"][(what - 4) / 2];
                a.speed_bars[k].action(name, snap, i);
            }
            true
        }
        Act::LogOpen => {
            a.open_playout_log();
            s.close_at[2] = Some(Instant::now() + s.rng.secs(5, 15));
            true
        }
        Act::SettingsOpen => {
            let section = s.rng.below(7) as i32;
            a.open_settings(Some(section));
            s.close_at[3] = Some(Instant::now() + s.rng.secs(5, 15));
            true
        }
        Act::SessionOpen => {
            a.open_settings(Some([1, 4, 5, 6][s.rng.below(4)]));
            s.close_at[4] = Some(Instant::now() + s.rng.secs(5, 15));
            true
        }
        Act::Appearance => {
            s.dark = !s.dark;
            if a.ui.upgrade().is_some() {
                a.show_appearance(if s.dark { Appearance::Dark } else { Appearance::Light });
                true
            } else {
                false
            }
        }
    };
    Some(done)
}

/// One change to a cart's settings (one undo step): colour, label, gain, loop or a fade.
/// Everything stays within small sets of values, so nothing grows.
fn edit_cart(s: &mut Soak, snap: &Snapshot, at: CartAt, i: &mut Vec<Intent>) -> bool {
    let Some(old) = snap.project.cart(at.id) else {
        return false;
    };
    let mut c = old.clone();
    let fade = |ms: Option<u32>| {
        ms.map(|ms| FadeSpec {
            ms,
            curve: Curve::default(),
            depth_db: -80.0,
        })
    };
    match s.rng.below(6) {
        0 => c.color = s.rng.pick(COLOURS).map(|x| x.to_string()),
        1 => {
            c.label = match c.label.strip_suffix(SUFFIX) {
                Some(base) => base.to_string(),
                None => format!("{}{SUFFIX}", c.label),
            }
        }
        2 if at.audio => c.gain_db = s.rng.pick(GAINS).copied().unwrap_or(0.0),
        3 if at.plain && at.audio => c.looping = !c.looping,
        4 if at.audio => c.fade_out = fade(s.rng.pick(FADES_MS).copied().flatten()),
        5 if at.audio => c.fade_in = fade(s.rng.pick(FADES_MS).copied().flatten()),
        _ => c.color = s.rng.pick(COLOURS).map(|x| x.to_string()),
    }
    if c == *old {
        return false;
    }
    i.push(Intent::ReplaceCart(Box::new(old.clone()), Box::new(c)));
    true
}

/// A bound key sent down the hot key path (75 %: the soak's own thread, which locks the
/// controller as the keyboard hook's does) or as an intent, and let go a moment later.
fn hot_key(a: &mut App, i: &mut Vec<Intent>, s: &mut Soak, snap: &Snapshot) -> bool {
    let keys: Vec<(String, Vec<String>)> = snap
        .project
        .bindings
        .iter()
        .filter_map(|b| match &b.source {
            BindingSource::Key { key, modifiers } => {
                let mut m = modifiers.clone();
                m.sort();
                Some((key.clone(), m))
            }
            _ => None,
        })
        .collect();
    let Some((code, modifiers)) = s.rng.pick(&keys).cloned() else {
        return false;
    };
    let key = |pressed| InputEvent::Key {
        code: code.clone(),
        modifiers: modifiers.clone(),
        pressed,
        repeat: false,
    };
    let tx = s.keys.clone().filter(|_| s.rng.chance(75));
    match &tx {
        Some(tx) => {
            let _ = tx.send(key(true));
        }
        None => i.push(Intent::Input(key(true))),
    }
    s.c.keys += 1;
    let (me, release, hold) = (a.me.clone(), key(false), Duration::from_millis(40 + s.rng.below(260) as u64));
    slint::Timer::single_shot(hold, move || match tx {
        Some(tx) => {
            let _ = tx.send(release);
        }
        None => {
            if let Some(app) = me.upgrade() {
                act(&app, move |_, i| i.push(Intent::Input(release)));
            }
        }
    });
    true
}

// ---- windows ----

/// Cart Setup for a random cart; false if none could open.
fn open_setup(a: &mut App, s: &mut Soak, snap: &Snapshot) -> bool {
    let all = carts_of(snap);
    let Some(at) = pick(&mut s.rng, snap, &all, |c| c.audio) else {
        return false;
    };
    a.open_setup(at.id);
    if a.setup.as_ref().is_some_and(|x| x.id == at.id) {
        s.c.setups += 1;
        s.setup_close_at = Some(Instant::now() + s.rng.secs(15, 45));
        true
    } else {
        fail(s, "Cart Setup did not open");
        false
    }
}

/// One of Cart Setup's buttons, a seek in the waveform or a zoom.
fn setup_action(a: &mut App, i: &mut Vec<Intent>, s: &mut Soak, snap: &Snapshot) -> bool {
    const BUTTONS: &[&str] = &[
        "play", "play", "play", "play", "to-in", "to-in", "p", "p", "zoom-in", "zoom-in", "zoom-in", "zoom-out",
        "zoom-out", "zoom-fit", "stop", "loop", "in-set", "out-set", "in-clear", "out-clear", "top-and-tail",
        "seek", "seek", "seek",
    ];
    let Some(mut st) = a.setup.take() else {
        return false;
    };
    match s.rng.pick(BUTTONS).copied().unwrap_or("play") {
        // A click in the waveform, below the flags: the cursor, and the playhead when
        // paused.
        "seek" => {
            let x = s.rng.unit() * st.win.get_wave_width();
            st.wave_down(x, 60.0, false, snap, i);
            st.wave_up(x, snap, i);
        }
        what => {
            st.action(what, snap, i);
        }
    }
    a.setup = Some(st);
    true
}

fn close_window(a: &mut App, i: &mut Vec<Intent>, s: &mut Soak, w: Win, snap: &Snapshot) {
    match w {
        Win::QuickEdit => {
            a.close_quick_edit();
            // As the audit does, Edit mode ends with it about half the time.
            if s.rng.chance(50) {
                a.edit_mode = false;
            }
        }
        Win::SpeedBars => {
            // Back to normal speed first, so no cart keeps a slow preset.
            for k in 0..a.speed_bars.len() {
                a.speed_bars[k].action("reset", snap, i);
            }
            for b in a.speed_bars.drain(..) {
                let _ = b.win.hide();
            }
        }
        Win::Log => {
            if let Some(l) = a.playout_log.take() {
                let _ = l.win.hide();
            }
        }
        Win::Settings => {
            if let Some(st) = &a.settings {
                let _ = st.win.hide();
            }
            // As its close button does: the preferences are saved.
            a.close_tool(false);
        }
        Win::Session => {
            if let Some(st) = &a.settings {
                let _ = st.win.hide();
            }
            a.close_tool(true);
        }
    }
}

// ---- the end ----

fn finish(app: &Rc<RefCell<App>>, s: &Shared) {
    // Everything closed and stopped, as a tidy end of the night.
    let audio = {
        let mut audio = Audio::default();
        let shared = s.clone();
        act(app, move |a, i| {
            let mut s = shared.borrow_mut();
            scan_log(a, &mut s);
            take_prompts(a, &mut s);
            if a.setup.is_some() {
                a.close_setup(false, i);
            }
            let snap = a.core.snapshot();
            for w in WINS {
                close_window(a, i, &mut s, w, &snap);
            }
            i.push(Intent::StopAll(false));
        });
        if let Ok(a) = app.try_borrow() {
            audio = audio_of(&a);
        }
        audio
    };
    let (elapsed, c) = {
        let s = s.borrow();
        (s.start.elapsed(), s.c)
    };
    let line = health_line(elapsed, c, audio);
    let done = format!("soak: finished after {} ({} actions)", hms(elapsed), c.actions);
    log_info(&line);
    log_info(&done);
    if let Some(dir) = crate::audit::folder() {
        bubble_core::log::flush();
        if let Some(log) = bubble_core::log::dir() {
            let _ = std::fs::copy(log.join("bubble.log"), dir.join("bubble.log"));
        }
        let _ = std::fs::write(dir.join("soak-final.txt"), format!("{line}\n{done}\n"));
    }
    let _ = slint::quit_event_loop();
}

#[test]
fn each_problem_counts_once_however_it_comes_up() {
    if !crate::own_process::is_here() {
        return;
    }
    let (mut a, _ui, _dir) = super::setup_tests::app();
    bubble_core::log::set_tap(tap);
    problems(&mut a);
    // What the soak counts for what `f` brings up.
    let counts = |a: &mut App, f: &dyn Fn(&mut App)| {
        let before = ERRORS.load(Ordering::Relaxed);
        f(a);
        let later = problems(a).iter().filter(|(counted, _)| !counted).count() as u64;
        assert!(a.core.prompts.error.is_none() && a.core.prompts.held.is_none());
        ERRORS.load(Ordering::Relaxed) - before + later
    };
    let one = |a: &mut App| a.core.hold_error("One", "One could not be copied".into());
    // Without any word that reads as a failure.
    let two = |a: &mut App| a.core.hold_error("Two", "Two is online-only".into());
    one(&mut a);
    two(&mut a);
    let said: Vec<String> = problems(&mut a).into_iter().map(|p| p.1).collect();
    assert_eq!(said, ["problem held back: One / Two"], "one line in the log");
    let asked = |a: &mut App| a.core.prompts.error = Some("Three could not be opened".into());
    assert_eq!(counts(&mut a, &one), 1);
    assert_eq!(counts(&mut a, &two), 1);
    assert_eq!(counts(&mut a, &|a| (one(a), two(a)).0), 2, "joined");
    // A quiet moment came before the soak looked.
    assert_eq!(counts(&mut a, &|a| (one(a), a.core.release_held()).0), 1, "come up");
    assert_eq!(counts(&mut a, &|a| (one(a), a.core.release_held(), two(a)).0), 2);
    // One held before the soak listened, by itself and with one held since.
    let early = |a: &mut App| {
        a.core.prompts.held = Some(("Quit".into(), "Quit unexpectedly".into()));
    };
    assert_eq!(counts(&mut a, &early), 1, "missed");
    assert_eq!(counts(&mut a, &|a| (early(a), a.core.release_held()).0), 1, "missed");
    assert_eq!(counts(&mut a, &|a| (early(a), one(a)).0), 2, "one missed");
    // One that was asked for, by itself and with one held.
    assert_eq!(counts(&mut a, &asked), 1);
    assert_eq!(counts(&mut a, &|a| (asked(a), two(a)).0), 2);
    let alike = |a: &mut App| a.core.prompts.error = Some("Two is online-only, and more".into());
    assert_eq!(counts(&mut a, &|a| (alike(a), two(a)).0), 2, "one missed");
}
