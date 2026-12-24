//! The main window's behaviour on top of [`Core`]: input from the window becomes
//! [`Intent`]s, and every change shows through [`App::tick`], which also does the
//! core's per-frame work (audio watch, opening, jobs, autosave).
//!
//! Nothing here blocks: a trigger is sent to the controller as soon as the press
//! arrives, file dialogs and long jobs run on helper threads (the core's), and the
//! interface only redraws what changed.

mod audit_run;
pub(crate) use audit_run::audit_places::SAVED as AUDIT_PLACE;
mod display;
mod soak;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bubble_control::{CartState as Cs, InputEvent, MouseButton};
use bubble_core::alerts::{Action, Open};
use bubble_core::app::cleanup::UnusedState;
use bubble_core::app::{AfterCreate, AfterSave, Core};
use bubble_core::dialogs::{AUDIO_EXTS, OPEN_EXTS, Purpose};
use bubble_core::menu::{Cmd, MenuState};
use bubble_core::prefs::Appearance;
use bubble_core::view::{first_empty_cell, free_cell_after, step_cell};
use bubble_core::{Intent, PageAt, PendingAction, Snapshot};
use bubble_project::{Cart, FadeSpec, StopScope};
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use uuid::Uuid;

use crate::alerts::{Alert, Alerts};
use crate::model::{self, Selection};
use crate::places::{self, Area};
use crate::window::{KeyGoes, MenuKey};
use crate::{
    AlertRow, BusyRow, LoadInfo, MainWindow, PageTab, PopupRow, TextCommand, Theme, Tile, TileLive, keys,
    menu, window,
};
use crate::{cartsetup, colour, hotkeys, savepanel, settings};
use crate::{playoutlog, speedbar};

/// How often the window refreshes while carts play (the clock and progress bars).
const PLAYING: Duration = Duration::from_millis(33);
/// While audio loads or a job runs.
const BUSY: Duration = Duration::from_millis(100);
/// While files are dragged over the window (the highlight follows the pointer).
const DRAGGING: Duration = Duration::from_millis(30);
/// Otherwise: autosave, cloud checks and the alerts keep going.
const IDLE: Duration = Duration::from_secs(1);
/// A session that loads quicker than this shows no dialog.
const LOAD_SHOWN_AFTER: Duration = Duration::from_millis(250);
/// A late update worth a line in the log.
const STALL_LOGGED: Duration = Duration::from_millis(250);

thread_local! {
    /// Runs a tick on the UI thread when another thread wakes the window.
    static WAKE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// What an entry in the popup menu does.
#[derive(Clone)]
enum Popup {
    Separator,
    Assign(PageAt, u16, u16),
    PasteCart(PageAt, u16, u16),
    Control(PageAt, u16, u16, bubble_project::Control, Option<Uuid>),
    Rename(PageAt),
    CopyPage(PageAt),
    PastePage(PageAt),
    ClearPage(PageAt),
    RemovePage(PageAt),
    /// A page's grid (rows, columns), checked when it is the current size.
    Grid(PageAt, u16, u16, bool),
    /// Session Settings ▸ Pages.
    PageSettings,
    /// A quick edit pop-up's choice.
    Choice(QePick),
}

/// What a choice in one of quick edit's lists sets. Not its place in the list: the session
/// may change while the list is open.
#[derive(Clone, Copy)]
enum QePick {
    Output(usize),
    FadeOut(Option<u32>),
    Group(Option<Uuid>),
}

thread_local! {
    /// When a context menu last closed (for the log of page moves).
    static MENU_CLOSED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// A context-menu entry: what it does, its text, and whether it is enabled.
type PopupItem = (Popup, String, bool);

/// The dialog on screen (one at a time, most urgent first).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dialog {
    Error,
    ConfirmClose,
    // Quitting with nothing to save: asked anyway, a show may be running.
    ConfirmQuit,
    Recover,
    ConfirmDiscard,
    ConfirmChange,
    ImportChoice,
    NewSession,
    Relink,
    DeletePage,
    /// Settings > Groups: delete a group that has tiles?
    DeleteGroup,
    /// Session Settings' Clean up…: move the unused audio files to the Recycle Bin?
    CleanUp,
    /// Clear Log… in the Playout Log.
    ClearLog,
    /// Windows: the new session's Audio files setting, asked after the Save dialog
    /// (the Mac asks it inside the Save panel).
    AudioFiles,
    /// No session to reopen (a first launch, or the last one is gone): New Session,
    /// Open or Quit. It comes back until there is a session.
    Start,
    /// Cart Setup's close button with edits not kept: Keep, Discard or Cancel.
    SetupClose,
    /// About Bubble: version and credits; OK or Acknowledgements.
    About,
    /// Output devices below full system volume, or muted: Set to Full, Leave It, or
    /// Don't Check.
    VolumeLow,
}

pub struct App {
    core: Core,
    ui: slint::Weak<MainWindow>,
    edit_mode: bool,
    selected: Option<Uuid>,
    /// Keyboard cursor on an empty cell (arrow keys); a cart cell uses `selected`.
    cursor_empty: Option<(usize, u16, u16)>,
    /// The cart pressed with the mouse (released on pointer up).
    pressed: Option<Uuid>,
    /// The carts in the current page's cells, as shown.
    ids: Vec<Option<Uuid>>,
    page_shown: usize,
    tiles: Rc<VecModel<Tile>>,
    lives: Rc<VecModel<TileLive>>,
    pages: Rc<VecModel<PageTab>>,
    alert_rows: Rc<VecModel<AlertRow>>,
    busy: Rc<VecModel<BusyRow>>,
    menu_sig: u64,
    /// The menus' items and titles as shown (see [`bubble_core::menu::Menu::layout`]), and
    /// the look again once an open menu that held up a change has closed.
    menu_layout: u64,
    menu_wait: slint::Timer,
    menu_cmds: Vec<Cmd>,
    /// The keys of its items on a Mac, but for the editing ones.
    menu_keys: Vec<MenuKey>,
    /// What the menus were last shown for.
    menus_for: MenusFor,
    shortcuts: menu::Shortcuts,
    popup: Vec<Popup>,
    /// Quick edit: the cart, its settings as last shown, and the snapshot's last.
    quick_edit: Option<Uuid>,
    qe_cart: Option<Cart>,
    qe_seen: Option<Cart>,
    qe_soft: bool,
    qe_gen: i32,
    /// What quick edit shows that is not the cart's own, so it is followed by itself.
    qe_around: model::QeAround,
    /// The page whose name is being typed, and the place of its tab as that began.
    renaming: Option<(usize, PageAt)>,
    dialog: Option<Dialog>,
    /// The native alert on screen, and which prompt it asks.
    alerts: Alerts,
    alert_for: Option<Dialog>,
    /// The system colour picker, for quick edit's or Cart Setup's other colour.
    picker: colour::Picker,
    picker_setup: bool,
    /// The quick edit it was opened from.
    picker_cart: Option<Uuid>,
    /// Cart Setup is being opened from quick edit: quick edit closes on its first frame.
    close_qe_after_setup: bool,
    /// Counts Cart Setup windows opened, so a watchdog gives up only its own.
    setup_seq: u64,
    /// As `setup_seq`, for Settings' watchdog.
    settings_seq: u64,
    /// The Cart Setup window, and its close button asking about unkept edits.
    setup: Option<cartsetup::Setup>,
    setup_close_ask: bool,
    /// After Cart Setup closes, the main window ignores presses until then: Windows turns
    /// a tap into a mouse click as the finger lifts, which would land on what was under OK.
    setup_guard: Option<Instant>,
    /// What the keyboard is wanted for, for the hot key thread (see `hotkeys`).
    key_gate: Arc<hotkeys::KeyGate>,
    /// The Settings (this computer) and Session Settings windows, while open.
    settings: Option<settings::Settings>,
    session_settings: Option<settings::SessionSettings>,
    /// Open Speed Bars, oldest first (at most `speedbar::MAX_OPEN`).
    speed_bars: Vec<speedbar::SpeedBar>,
    playout_log: Option<playoutlog::PlayoutLog>,
    /// Where the Playout Log was and how big, when it was last closed: it opens there
    /// again while Bubble runs (not kept after quitting).
    /// Its size in dp, so it comes back the same on a screen of another scale.
    log_place: Option<window::Kept>,
    /// Its column widths as last set (Cart, Started, Duration, Source, Result), kept
    /// the same way.
    log_columns: Option<[f32; 5]>,
    /// Clear Log… asked: the alert asks first.
    clear_log: bool,
    /// This app, for windows opened later to call back into.
    me: std::rc::Weak<RefCell<App>>,
    /// The system Save panel for a new session: open, its answer, and the Audio files
    /// question still to ask (Windows).
    save_open: bool,
    /// Shows it. The tests put something in its place: they show nothing.
    save_panel: fn(savepanel::Request, &slint::Window, savepanel::Done),
    save_tx: std::sync::mpsc::Sender<Option<savepanel::Choice>>,
    save_rx: std::sync::mpsc::Receiver<Option<savepanel::Choice>>,
    ask_audio: bool,
    confirm_close: bool,
    confirm_quit: bool,
    /// Closing was asked for while a job ran (a conversion, a copy): the window stays
    /// until it is done and applied, then closing is asked again (with its save
    /// question), so the job's work is neither lost nor done twice.
    quit_after_job: bool,
    /// About Bubble is up.
    about: bool,
    /// Windows' shutdown is held back until the question about unsaved work is answered.
    shutdown_held: bool,
    allow_close: bool,
    relink: bool,
    /// The Start box ("Start with a session") was answered: it stays away until what
    /// was chosen has finished (a session opened) or come to nothing (a panel
    /// cancelled). `start_idle` is when everything finished; 1 s later it may come back.
    start_answered: bool,
    start_idle: Option<Instant>,
    /// Delete Page… asked for this page; the dialog confirms.
    delete_page: Option<PageAt>,
    /// Settings' group waiting for the user's yes (its id: never a row number, since
    /// rows can move while the question is up). Deleting an output asks nothing: it
    /// waits for Apply or Revert like any other edit there (owner, 2026-12-19).
    delete_group: Option<Uuid>,
    /// When Settings last asked for the audio devices.
    devices_looked: Instant,
    /// Clean up… asked to move these unused audio files; the dialog confirms.
    clean_up: Option<Vec<(std::path::PathBuf, u64)>>,
    place: bubble_core::view::PlaceTracker,
    mods: ModifiersState,
    /// A bound key reached a window instead of the hot key hook while it should have
    /// been taken (logged once a run: a clue that the hook is missing keys).
    hook_miss_logged: bool,
    /// A bound key refused in a tool window because keys could not trigger then (logged
    /// once a run: a clue that the gate stayed shut).
    gate_shut_logged: bool,
    /// Bound keys the main window refused this run, logged with the reason (at most
    /// `REFUSALS_LOGGED`): a hot key that does nothing then says why.
    refusals_logged: u32,
    /// Files dragged over the window, and files dropped (handled together).
    drag_hover: bool,
    /// Files dragged over a page tab: which one, and since when (it comes to the front
    /// after a moment, so they can be dropped on its carts).
    drag_tab: Option<(usize, Instant)>,
    drops: Vec<PathBuf>,
    last_title: String,
    exited: bool,
    first_tick: bool,
    /// The core has started (audio, MIDI, the session): see `App::begin`.
    started: bool,
    /// When it started, and whether start-up is over (the session and its audio are
    /// ready, or five seconds have passed): until then the wall shows a progress ring.
    started_at: Option<Instant>,
    startup_over: bool,
    /// The system accent colour shown, and when it was last read (it is followed).
    accent: Option<[[u8; 3]; 3]>,
    accent_read: Option<Instant>,
    /// The next refresh, chosen after each tick (input ticks too, so a cart that just
    /// started gets the playing rate at once, not after the idle interval).
    interval: Duration,
    /// How finely the tiles' progress is drawn (see `show`), for working out when a
    /// bar or dial next moves.
    progress_steps: u32,
    last_tick: Instant,
    /// Until then, a stall is expected and not logged (a Cart Setup window being made).
    stall_expected_until: Option<Instant>,
    /// When the session now loading began to.
    load_since: Option<Instant>,
    /// Session ▸ Reload All Audio is under way: the loading dialog shows its progress
    /// (as when a session opens), with the most files seen pending.
    reloading: Option<(usize, Instant)>,
    timer: std::rc::Weak<slint::Timer>,
    /// The last input: the engine reports a cart as playing a moment after the press,
    /// so the window refreshes at the playing rate for a while after any input.
    last_input: Instant,
    /// When another thread last woke the window (see `WAKE`).
    last_wake: Instant,
    /// The last update saw a cart playing.
    was_playing: bool,
    /// A refresh is due once the input waiting now is taken in (see `act_soon`).
    refresh_due: bool,
    /// When something last played. Play Next starts the next cart as the last one
    /// ends, and the engine reports it playing a moment later: in between nothing
    /// plays, so the playing rate is kept a little longer, or that tile would wait
    /// for the idle refresh.
    last_playing: Instant,
}

impl std::ops::Deref for App {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl std::ops::DerefMut for App {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

/// A problem message as an alert's bold headline and the detail under it: its first
/// line, or what comes before the first ": " when it is all one line.
fn headline(msg: &str) -> (String, String) {
    let msg = msg.trim();
    if let Some((head, rest)) = msg.split_once('\n') {
        return (head.trim().to_string(), rest.trim().to_string());
    }
    match msg.split_once(": ") {
        Some((head, rest)) if head.len() <= 80 => (format!("{head}."), rest.to_string()),
        _ => (msg.to_string(), String::new()),
    }
}

/// How many tiles are playing or fading out.
fn playing_count(snap: &Snapshot) -> usize {
    snap.runtime
        .values()
        .filter(|r| matches!(r.state, Cs::Playing | Cs::Stopping))
        .count()
}

/// What a question that ends the session or Bubble says about the tiles playing.
fn will_stop(playing: usize) -> String {
    match playing {
        0 => String::new(),
        1 => "1 tile is playing and will stop.".into(),
        n => format!("{n} tiles are playing and will stop."),
    }
}

/// Those of `parts` that say something, one after the other.
fn sentences(parts: &[String]) -> String {
    let said: Vec<&str> = parts.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
    said.join(" ")
}

/// A label in this platform's style: Title Case on a Mac, sentence case on Windows.
fn name(mac: &str, other: &str) -> String {
    if cfg!(target_os = "macos") {
        mac
    } else {
        other
    }
    .to_string()
}

/// Opens the window and runs until it closes.
pub fn run(renderer: &str, ui_font: &str) -> Result<(), slint::PlatformError> {
    let t = Instant::now();
    let ui = MainWindow::new()?;
    log_info(&format!(
        "start-up: window made in {:.2} s",
        t.elapsed().as_secs_f32()
    ));
    // The app delegate exists now and the app has not finished launching: in time for
    // a file macOS hands over at launch.
    window::install_app_hooks();
    ui.set_window_icon(window::icon());
    // `BUBBLE_LOOK=windows` draws the Windows look on a Mac (a test aid, for snapshots).
    let mac_look =
        cfg!(target_os = "macos") && std::env::var("BUBBLE_LOOK").as_deref() != Ok("windows");
    ui.global::<Theme>().set_mac(mac_look);
    ui.global::<Theme>().set_ui_font(ui_font.into());
    ui.global::<Theme>().set_mono_font(crate::fonts::mono().into());

    // Other threads (jobs, dialogs, device scans, MIDI) wake the window this way.
    let pending = Arc::new(AtomicBool::new(false));
    let repaint: Arc<dyn Fn() + Send + Sync> = {
        let pending = pending.clone();
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = slint::invoke_from_event_loop(|| {
                    WAKE.with(|w| {
                        if let Some(f) = w.borrow().as_ref() {
                            f();
                        }
                    })
                });
            }
        })
    };
    let mut core = Core::new(repaint);
    // First run on a touch screen: the Medium page bar, sized for fingers.
    if core.prefs.window.is_none() && core.prefs.bar_size == 0 && window::has_touch_screen() {
        core.prefs.bar_size = 1;
    }
    window::restore_place(&ui, core.prefs.window);
    ui.global::<Theme>()
        .set_appearance(appearance_index(core.prefs.appearance));
    ui.set_bar_height(bar_height(core.prefs.bar_size));
    ui.set_bar_size(core.prefs.bar_size.min(2) as i32);
    ui.set_bar_top(core.prefs.bar_top);

    let app = Rc::new(RefCell::new(App::new(core, &ui)));
    app.borrow_mut().me = Rc::downgrade(&app);
    log_info(&format!("window ready ({renderer})"));
    REPORTS_FRAMES.store(matches!(renderer, "femtovg" | "femtovg-wgpu"), Ordering::Relaxed);
    let _ = i_slint_backend_winit::LOG_HOOK.set(log_info);
    let _ = i_slint_backend_winit::femtovg_draw_profile::LOG_HOOK.set(log_info);
    display::install(&app, &ui);

    let timer = Rc::new(slint::Timer::default());
    app.borrow_mut().timer = Rc::downgrade(&timer);
    {
        let a = app.clone();
        let tick = move || {
            pending.store(false, Ordering::Release);
            with(&a, |app| app.tick());
        };
        let tick: Rc<dyn Fn()> = Rc::new(tick);
        let t2 = tick.clone();
        let a2 = app.clone();
        WAKE.with(|w| {
            *w.borrow_mut() = Some(Box::new(move || {
                // Woken by another thread (a hot key, MIDI, an engine event, a job).
                with(&a2, |app| app.last_wake = Instant::now());
                t2()
            }))
        });
        timer.start(slint::TimerMode::Repeated, IDLE, move || tick());
    }
    wire(&ui, &app);
    hook_window_events(&ui, &app);
    {
        // Bubble ▸ Settings… (macOS). The menu's action runs inside AppKit's menu
        // handling: open the window just after.
        let a = Rc::downgrade(&app);
        window::on_settings(move || {
            let a = a.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = a.upgrade() {
                    act(&app, |a, i| a.menu_command(Cmd::Settings, i));
                }
            });
        });
        let a = Rc::downgrade(&app);
        window::on_quit(move || {
            let a = a.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = a.upgrade() {
                    act(&app, |a, i| a.menu_command(Cmd::Quit, i));
                }
            });
        });
        #[cfg(target_os = "macos")]
        {
            let a = Rc::downgrade(&app);
            window::on_menu_key(move |key| {
                let Some(app) = a.upgrade() else { return KeyGoes::On };
                let goes = app.try_borrow().map_or(KeyGoes::On, |a| a.menu_key_goes(key));
                if goes == KeyGoes::Taken {
                    // Outside macOS' own handling of the key, as above.
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        act(&app, move |a, i| a.take_key(key, i));
                    });
                }
                goes
            });
        }
        let a = Rc::downgrade(&app);
        window::on_about(move || {
            let a = a.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = a.upgrade() {
                    act(&app, |a, i| a.menu_command(Cmd::About, i));
                }
            });
        });
    }

    ui.show()?;
    // Test aid: how long the event loop takes to answer another thread.
    if std::env::var_os("BUBBLE_PROBE").is_some() {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(100));
                let sent = Instant::now();
                let _ = slint::invoke_from_event_loop(move || {
                    let d = sent.elapsed();
                    if d > Duration::from_millis(150) {
                        log_info(&format!("probe: answered after {} ms", d.as_millis()));
                    }
                });
            }
        });
    }
    // Test aid: the interface thread stops for 3 s every 8 s (hot keys must not care).
    if std::env::var_os("BUBBLE_PROBE_FREEZE").is_some() {
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, Duration::from_secs(8), || {
            log_info("probe: interface frozen for 3 s");
            std::thread::sleep(Duration::from_secs(3));
            log_info("probe: interface free");
        });
        std::mem::forget(t);
    }
    // The first tick runs at once (the window's place).
    WAKE.with(|w| {
        if let Some(f) = w.borrow().as_ref() {
            f();
        }
    });
    // Audio, MIDI, recovery and the session to open start once the window has drawn
    // its first frame ("Starting…" in the busy popover meanwhile): opening devices
    // can take seconds, and the window should not wait for it.
    {
        let a = app.clone();
        let begin: Rc<dyn Fn()> = Rc::new(move || {
            let a = a.clone();
            slint::Timer::single_shot(Duration::from_millis(1), move || {
                with(&a, |app| app.begin());
            });
        });
        let once = Rc::new(Cell::new(false));
        let b = begin.clone();
        let o = once.clone();
        let trail = Trail::new(&ui);
        let notified = ui.window().set_rendering_notifier(move |state, _| {
            match state {
                slint::RenderingState::BeforeRendering => {
                    crate::stall::drawing(true);
                    page_change_frame_starts();
                }
                slint::RenderingState::AfterRendering => {
                    crate::stall::drawing(false);
                    page_change_drawn();
                    frame_drawn();
                    trail.frame();
                    if !o.replace(true) {
                        b();
                    }
                }
                _ => {}
            }
        });
        // A renderer may accept the notifier and never call it (Skia on Direct3D or Metal):
        // don't wait for it for long. Only the first of these starts anything.
        let wait = if notified.is_err() { 150 } else { 500 };
        let a = app.clone();
        slint::Timer::single_shot(Duration::from_millis(wait), move || {
            with(&a, |app| app.begin());
        });
    }
    let result = slint::run_event_loop();
    if let Ok(mut a) = app.try_borrow_mut() {
        a.on_exit();
    }
    // The shared OpenGL context goes with the last window, not at process teardown.
    i_slint_backend_winit::let_go_of_kept_graphics();
    WAKE.with(|w| *w.borrow_mut() = None);
    result
}

trait RestartWith {
    fn restart_with(&self, d: Duration);
}

impl RestartWith for slint::Timer {
    fn restart_with(&self, d: Duration) {
        if self.interval() != d {
            self.set_interval(d);
        }
    }
}

/// Turns the main window back on when dropped, unless disarmed: a tool window that
/// fails to open must never leave it disabled.
struct EnableOnDrop {
    ui: slint::Weak<MainWindow>,
    armed: bool,
}

impl Drop for EnableOnDrop {
    fn drop(&mut self) {
        if self.armed
            && let Some(ui) = self.ui.upgrade()
        {
            window::set_enabled(ui.window(), true);
        }
    }
}

/// Updates run so far (the graphics audit counts them: each is a wake-up).
pub(crate) static TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the renderer reports frames (the software one and Skia may not).
static REPORTS_FRAMES: AtomicBool = AtomicBool::new(true);

/// Main-window frames drawn so far.
static FRAMES: AtomicU64 = AtomicU64::new(0);

/// How long after the last frame of a burst the trailing frame is drawn.
const TRAIL_AFTER: Duration = Duration::from_millis(150);

thread_local! {
    /// When the loading dialog went away: the first frame after it is logged.
    static LOAD_GONE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The loading dialog has gone: the next frame is logged (B-106).
fn watch_load_gone() {
    LOAD_GONE.with(|g| g.set(Some(Instant::now())));
}

/// Once a window stops drawing, it is drawn once more. On the Surfaces (Intel OpenGL)
/// the last frame drawn sometimes did not reach the screen until something else was
/// drawn: the loading dialog stayed part-way through its count although its frame
/// without it was drawn 10 ms after loading ended (B-106), a theme change showed only
/// when made again, and after sleep parts of the window stayed undrawn. A trailing
/// frame sends the same picture again behind it. One extra frame after each change,
/// nothing while nothing changes. One per window (`Trail::frame` from its rendering
/// notifier, or `Trail::attach` for a window with none of its own).
pub(crate) struct Trail {
    /// The last frame drawn other than a trailing one.
    last: Cell<Option<Instant>>,
    /// A trailing frame is waiting.
    waiting: Cell<bool>,
    /// When the trailing frame was asked for: only a frame drawn soon after is it (one
    /// asked for while minimised is never drawn, and must not swallow a later frame).
    trailing: Cell<Option<Instant>>,
    redraw: Box<dyn Fn()>,
}

impl Trail {
    pub(crate) fn new<C: ComponentHandle + 'static>(win: &C) -> Rc<Trail> {
        let w = win.as_weak();
        Rc::new(Trail {
            last: Cell::new(None),
            waiting: Cell::new(false),
            trailing: Cell::new(None),
            redraw: Box::new(move || {
                if let Some(win) = w.upgrade() {
                    win.window().request_redraw();
                }
            }),
        })
    }

    /// For a window with no rendering notifier of its own.
    pub(crate) fn attach<C: ComponentHandle + 'static>(win: &C) {
        let t = Trail::new(win);
        let _ = win.window().set_rendering_notifier(move |state, _| {
            if matches!(state, slint::RenderingState::AfterRendering) {
                t.frame();
            }
        });
    }

    /// A frame was drawn (AfterRendering).
    pub(crate) fn frame(self: &Rc<Self>) {
        if self.trailing.take().is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
            // The graphics audit shows they happen (not the soak: one after every action).
            if crate::audit::folder().is_some() && !crate::audit::soak() {
                log_info("trailing frame drawn");
            }
            return;
        }
        self.last.set(Some(Instant::now()));
        if self.waiting.replace(true) {
            return;
        }
        Self::wait(Rc::downgrade(self), TRAIL_AFTER);
    }

    fn wait(me: std::rc::Weak<Self>, d: Duration) {
        slint::Timer::single_shot(d, move || {
            let Some(t) = me.upgrade() else { return };
            let since = t.last.get().map_or(TRAIL_AFTER, |l| l.elapsed());
            if since < TRAIL_AFTER {
                // Still drawing: wait for it to stop.
                Self::wait(me, TRAIL_AFTER - since);
                return;
            }
            t.waiting.set(false);
            t.trailing.set(Some(Instant::now()));
            (t.redraw)();
        });
    }
}

/// A main-window frame is drawn: the first after the loading dialog went is logged.
fn frame_drawn() {
    FRAMES.fetch_add(1, Ordering::Relaxed);
    if let Some(t) = LOAD_GONE.with(|g| g.take()) {
        log_info(&format!(
            "loading dialog gone: next frame drawn after {} ms",
            t.elapsed().as_millis()
        ));
    }
}

fn log_info(s: &str) {
    bubble_core::log::info(s);
}

fn appearance_index(a: Appearance) -> i32 {
    match a {
        Appearance::System => 0,
        Appearance::Light => 1,
        Appearance::Dark => 2,
    }
}

/// Saves a window as a 32-bit BMP (no image library needed).
fn save_bmp(w: &slint::Window, path: &std::ffi::OsStr) {
    match w.take_snapshot() {
        Ok(buf) => {
            let (wd, h) = (buf.width(), buf.height());
            let size = 54 + wd * h * 4;
            let mut bmp = Vec::with_capacity(size as usize);
            bmp.extend(b"BM");
            bmp.extend(size.to_le_bytes());
            bmp.extend(0u32.to_le_bytes());
            bmp.extend(54u32.to_le_bytes());
            bmp.extend(40u32.to_le_bytes());
            bmp.extend((wd as i32).to_le_bytes());
            bmp.extend((-(h as i32)).to_le_bytes());
            bmp.extend(1u16.to_le_bytes());
            bmp.extend(32u16.to_le_bytes());
            bmp.extend([0u8; 24]);
            for p in buf.as_slice() {
                bmp.extend([p.b, p.g, p.r, p.a]);
            }
            match std::fs::write(path, bmp) {
                Ok(()) => log_info(&format!("snapshot saved ({wd} x {h})")),
                Err(e) => log_info(&format!("snapshot not saved: {e}")),
            }
        }
        Err(e) => log_info(&format!("snapshot failed: {e}")),
    }
}

/// The page bar's tab height for a size (0 small, 1 medium, 2 large), from the table in
/// docs/pagebar-spec.md; the bar is 12 px taller (6 px each side).
fn tab_height(size: u8) -> f32 {
    match size {
        0 => 44.0,
        1 => 56.0,
        _ => 68.0,
    }
}

fn bar_height(size: u8) -> f32 {
    tab_height(size) + 12.0
}

/// Runs `f` with the app, then applies what it asked for and refreshes. If the app
/// is busy (a callback from inside a callback), `f` runs right after instead.
fn with<R: 'static>(app: &Rc<RefCell<App>>, f: impl FnOnce(&mut App) -> R + 'static) -> Option<R> {
    match app.try_borrow_mut() {
        Ok(mut a) => {
            let _phase = crate::stall::enter(crate::stall::Phase::Work);
            Some(f(&mut a))
        }
        Err(_) => {
            let a = app.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                let _ = with(&a, f);
            });
            None
        }
    }
}

/// Input: act, then show the result at once.
fn act(app: &Rc<RefCell<App>>, f: impl FnOnce(&mut App, &mut Vec<Intent>) + 'static) {
    with(app, move |a| {
        a.last_input = Instant::now();
        let mut intents = Vec::new();
        f(a, &mut intents);
        a.apply_intents(intents);
        a.tick();
    });
}

/// Input that comes in bursts (a finger dragging on a touch screen sends many moves a
/// frame): act at once, so nothing is lost or out of order, but refresh once after
/// the waiting input is taken in. A refresh per move redrew Cart Setup's waveform
/// image each time and fell far behind the finger on a large window.
fn act_soon(app: &Rc<RefCell<App>>, f: impl FnOnce(&mut App, &mut Vec<Intent>) + 'static) {
    let me = Rc::downgrade(app);
    with(app, move |a| {
        a.last_input = Instant::now();
        let mut intents = Vec::new();
        f(a, &mut intents);
        a.apply_intents(intents);
        if !a.refresh_due {
            a.refresh_due = true;
            // Timers run after the window events waiting now.
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = me.upgrade() {
                    with(&app, |a| {
                        a.refresh_due = false;
                        a.tick();
                    });
                }
            });
        }
    });
}

macro_rules! on {
    ($ui:expr, $app:expr, $method:ident, |$a:ident, $i:ident $(, $arg:ident)*| $body:block) => {{
        let app = $app.clone();
        $ui.$method(move |$($arg),*| {
            act(&app, move |$a, $i| $body);
        });
    }};
}

/// Cart Setup's callbacks act on its `Setup` (taken out of the app while they run).
///
/// `on_setup!(keep_typing, ...)` is for the two callbacks that must not first end a
/// half-typed In or Out time (see below), `on_setup!(soon, ...)` for input that comes
/// in bursts (see `act_soon`); every other callback uses the plain form.
macro_rules! on_setup {
    (keep_typing, $win:expr, $me:expr, $method:ident, |$s:ident, $a:ident, $snap:ident, $i:ident $(, $arg:ident)*| $body:block) => {
        on_setup!(@run false, act, $win, $me, $method, |$s, $a, $snap, $i $(, $arg)*| $body)
    };
    (soon, $win:expr, $me:expr, $method:ident, |$s:ident, $a:ident, $snap:ident, $i:ident $(, $arg:ident)*| $body:block) => {
        on_setup!(@run true, act_soon, $win, $me, $method, |$s, $a, $snap, $i $(, $arg)*| $body)
    };
    ($win:expr, $me:expr, $method:ident, |$s:ident, $a:ident, $snap:ident, $i:ident $(, $arg:ident)*| $body:block) => {
        on_setup!(@run true, act, $win, $me, $method, |$s, $a, $snap, $i $(, $arg)*| $body)
    };
    (@run $end:expr, $act:ident, $win:expr, $me:expr, $method:ident, |$s:ident, $a:ident, $snap:ident, $i:ident $(, $arg:ident)*| $body:block) => {{
        let me = $me.clone();
        $win.$method(move |$($arg),*| {
            if let Some(app) = me.upgrade() {
                $act(&app, move |$a, $i| {
                    let $snap = $a.core.snapshot();
                    if let Some(taken) = $a.setup.take() {
                        #[allow(unused_mut)]
                        let mut $s = taken;
                        // A time half typed into In or Out is set before anything else
                        // the user does. Not when the window changed size: the touch
                        // keyboard coming up resizes it, and ending the typing then
                        // took the field's focus and the keyboard went away. Nor for a
                        // time being set itself: going from In straight to Out, Out
                        // already has the focus when In's time arrives, and ending
                        // "the typing" then ended Out's and took its focus.
                        let typing = if $end {
                            $s.win.invoke_end_typing()
                        } else {
                            slint::SharedString::new()
                        };
                        if let Some((which, text)) = typing.split_once('|') {
                            $s.trim_typed(which, text, &$snap, $i);
                        }
                        $body
                        if $a.setup.is_none() {
                            $a.setup = Some($s);
                        }
                    }
                });
            }
        });
    }};
}

fn wire_setup(win: &crate::CartSetupWindow, me: &std::rc::Weak<RefCell<App>>) {
    for keep in [true, false] {
        let me = me.clone();
        let f = move || {
            if let Some(app) = me.upgrade() {
                act(&app, move |a, i| a.close_setup(keep, i));
            }
        };
        if keep {
            win.on_ok(f);
        } else {
            win.on_cancel(f);
        }
    }
    // Straight to the window, at once: heard on the press, before the field takes the
    // keyboard, so the touch keyboard comes up with its number layout.
    let weak = win.as_weak();
    win.on_numeric_keys(move |on| {
        if let Some(w) = weak.upgrade() {
            crate::window::numeric_keys(w.window(), on);
        }
    });
    on_setup!(win, me, on_gain_changed, |s, a, snap, i, v| {
        s.gain(v, &snap, i);
    });
    on_setup!(win, me, on_pan_changed, |s, a, snap, i, v| {
        s.pan(v, &snap, i);
    });
    on_setup!(win, me, on_speed_changed, |s, a, snap, i, v| {
        s.speed(v, &snap, i);
    });
    on_setup!(win, me, on_reset, |s, a, snap, i, what| {
        s.reset(what.as_str(), &snap, i);
    });
    on_setup!(win, me, on_toggle, |s, a, snap, i, what| {
        s.toggle(what.as_str(), &snap, i);
    });
    on_setup!(win, me, on_label_edited, |s, a, _snap, _i, t| {
        s.draft.label = model::unpiped(&t);
    });
    on_setup!(win, me, on_notes_edited, |s, a, _snap, _i, t| {
        s.draft.notes = t.to_string();
    });
    on_setup!(win, me, on_delay_edited, |s, a, _snap, _i, t| {
        // Checked as it is typed: a reason shows beside the field at once, and OK
        // waits until it is put right (nothing is quietly changed).
        match cartsetup::parse_delay(&t) {
            Ok(ms) => {
                s.draft.play_delay_ms = ms;
                s.delay_error = None;
            }
            Err(why) => s.delay_error = Some(why),
        }
        s.win.set_delay_error(s.delay_error.unwrap_or("").into());
    });
    on_setup!(win, me, on_colour, |s, a, _snap, _i, idx| {
        if let Some(c) = model::SETUP_SWATCHES.get(idx as usize).copied() {
            s.set_colour(Some(c));
        }
    });
    on_setup!(win, me, on_pick_colour, |s, a, _snap, _i| {
        let [r, g, b] = s.current_rgb();
        a.picker_setup = true;
        a.picker.open((r, g, b), s.win.window());
    });
    on_setup!(win, me, on_choice_menu, |s, a, snap, _i, field, x, y| {
        let rows = s.choices(field.as_str(), &a.core, &snap);
        s.win.set_popup_rows(ModelRc::new(VecModel::from(rows)));
        s.win.set_popup_x(x);
        s.win.set_popup_y(y);
        let w = s.win.as_weak();
        window::on_main(move || {
            if let Some(win) = w.upgrade() {
                window::run_menu(x, y, || win.invoke_open_popup());
            }
        });
    });
    on_setup!(win, me, on_popup_chosen, |s, a, snap, i, id| {
        s.chosen(id, &snap, i);
    });
    on_setup!(win, me, on_nudge, |s, a, snap, i, which, d| {
        s.nudge(which.as_str(), d as f64, &snap, i);
    });
    on_setup!(keep_typing, win, me, on_trim_typed, |s, a, snap, i, which, text| {
        s.trim_typed(which.as_str(), text.as_str(), &snap, i);
    });
    on_setup!(win, me, on_action, |s, a, snap, i, what| {
        if !s.action(what.as_str(), &snap, i) {
            let id = s.id;
            match what.as_str() {
                "learn" => {
                    if snap.learning.is_some_and(|l| l.cart == id) {
                        i.push(Intent::CancelLearn);
                    } else {
                        i.push(Intent::LearnDefault(id));
                    }
                }
                "clear-key" => i.push(Intent::ClearBindings(id, Some(true))),
                "clear-midi" => i.push(Intent::ClearBindings(id, Some(false))),
                "learn-outro" => {
                    if snap.learning.is_some_and(|l| l.cart == id) {
                        i.push(Intent::CancelLearn);
                    } else {
                        i.push(Intent::LearnOutro(id));
                    }
                }
                "clear-outro" => i.push(Intent::ClearOutroTrigger(id)),
                "replace" => {
                    if let Some((page, row, col)) = snap.project.cart_position(id) {
                        a.core.ask_for_files(page, row, col, false);
                    }
                }
                "locate" => {
                    if let Some(asset) = s.draft.asset {
                        a.core.files.request(Purpose::Relink(asset));
                    }
                }
                _ => {}
            }
        }
    });
    // Ctrl+. / ⌘. is Cancel (or cancels Learn). Escape is not: it is an ordinary hot key.
    let me4 = me.clone();
    win.on_key(move |name, shift| {
        let Some(app) = me4.upgrade() else { return };
        act(&app, move |a, i| {
            let snap = a.core.snapshot();
            if name.as_str() == "cancel" {
                if snap.learning.is_some() {
                    i.push(Intent::CancelLearn);
                } else {
                    a.close_setup(false, i);
                }
            } else if name.as_str() == "return" {
                a.close_setup(true, i);
            } else if name.as_str() == "close" {
                a.close_setup_asking(i);
            } else if let Some(s) = &mut a.setup {
                s.key(name.as_str(), shift, &snap, i);
            }
        });
    });
    on_setup!(win, me, on_wave_down, |s, a, snap, i, x, y, touch| {
        s.wave_down(x, y, touch, &snap, i);
    });
    on_setup!(soon, win, me, on_wave_move, |s, a, snap, i, x, _y| {
        s.wave_move(x, &snap, i);
    });
    on_setup!(win, me, on_wave_up, |s, a, snap, i, x, _y| {
        s.wave_up(x, &snap, i);
    });
    on_setup!(win, me, on_wave_double, |s, a, snap, i, x| {
        s.wave_double(x, &snap, i);
    });
    on_setup!(
        win,
        me,
        on_wave_scroll,
        |s, a, _snap, _i, dx, dy, zoom, shift| {
            s.wave_scroll(dx, dy, zoom, shift);
        }
    );
    on_setup!(keep_typing, win, me, on_wave_resized, |s, a, _snap, _i| {});

    // The close button: edits not kept are asked about (OK and Cancel never ask).
    let me2 = me.clone();
    win.window().on_close_requested(move || {
        let Some(app) = me2.upgrade() else {
            return slint::CloseRequestResponse::HideWindow;
        };
        let Ok(mut a) = app.try_borrow_mut() else {
            return slint::CloseRequestResponse::KeepWindowShown;
        };
        if a.setup_edited() {
            a.setup_close_ask = true;
            a.tick();
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            let mut intents = Vec::new();
            a.close_setup(false, &mut intents);
            a.apply_intents(intents);
            a.tick();
            slint::CloseRequestResponse::HideWindow
        }
    });

    // Pinch: a trackpad (macOS) and two fingers on a touch screen. While Learn
    // waits, keys go to the controller as they do from the main window.
    let me3 = me.clone();
    let pinch_refresh = Rc::new(Cell::new(false));
    win.window().on_winit_window_event(move |_w, ev| {
        let Some(app) = me3.upgrade() else {
            return EventResult::Propagate;
        };
        if let WindowEvent::Resized(_) = ev {
            window::note_fill("Cart Setup", _w);
        }
        republish_typing(ev, &me3);
        match ev {
            WindowEvent::ModifiersChanged(m) => {
                let m = m.state();
                with(&app, move |a| a.mods = m);
                EventResult::Propagate
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let learning = with(&app, |a| a.lock().learning().is_some()).unwrap_or(false);
                if !learning {
                    // Hot keys still fire behind Cart Setup, but for the keys it uses
                    // itself and what is typed in its fields.
                    if let PhysicalKey::Code(code) = event.physical_key {
                        let (pressed, repeat) =
                            (event.state == ElementState::Pressed, event.repeat);
                        act(&app, move |a, i| a.setup_hotkey(code, pressed, repeat, i));
                    }
                    return EventResult::Propagate;
                }
                if let PhysicalKey::Code(code) = event.physical_key {
                    let (pressed, repeat) = (event.state == ElementState::Pressed, event.repeat);
                    act(&app, move |a, i| a.key(code, pressed, repeat, i));
                }
                EventResult::PreventDefault
            }
            WindowEvent::PinchGesture { delta, .. } => {
                let d = *delta;
                act(&app, move |a, _| {
                    if let Some(s) = &mut a.setup {
                        s.pinch(d);
                    }
                });
                EventResult::PreventDefault
            }
            WindowEvent::Touch(t) => {
                use slint::winit_030::winit::event::TouchPhase;
                let down = matches!(t.phase, TouchPhase::Started | TouchPhase::Moved);
                let (id, x, y) = (t.id, t.location.x, t.location.y);
                let pinching = with(&app, move |a| {
                    let p = a.setup.as_mut().is_some_and(|s| s.touch(id, x, y, down));
                    // A pinch over the held playhead lets it go (sent at once).
                    if let Some(q) = a.setup.as_mut().map(|s| s.take_queued()).filter(|q| !q.is_empty()) {
                        a.apply_intents(q);
                    }
                    p
                })
                .unwrap_or(false);
                if pinching {
                    // Two fingers send many moves a frame. A refresh for each one redrew
                    // the waveform image each time, and on a large window that fell a
                    // second or more behind the fingers. One refresh once the waiting
                    // moves are taken in (the timer runs after them).
                    if !pinch_refresh.replace(true) {
                        let (me, pending) = (me3.clone(), pinch_refresh.clone());
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            pending.set(false);
                            if let Some(app) = me.upgrade() {
                                act(&app, |_, _| {});
                            }
                        });
                    }
                    EventResult::PreventDefault
                } else {
                    EventResult::Propagate
                }
            }
            _ => EventResult::Propagate,
        }
    });
}

/// The text command an Edit menu command becomes while a field has the keyboard ("" =
/// a cart command, which does nothing then).
fn edit_text(cmd: &Cmd) -> Option<&'static str> {
    match cmd {
        Cmd::Cut => Some("cut"),
        Cmd::Copy => Some("copy"),
        Cmd::Paste => Some("paste"),
        Cmd::Undo => Some("undo"),
        Cmd::Redo => Some("redo"),
        Cmd::PasteAttributes(_) | Cmd::DuplicateCart | Cmd::ClearCart => Some(""),
        _ => None,
    }
}

/// What the menu bar is for. A Mac has one for all its windows, where Windows turns the main
/// window off, menus and all, under Tile setup, Settings, a question or a file dialog: the
/// Mac's menus then do no more than that, the stops included (B-143).
///
/// macOS keeps a shortcut from the window even while its item is off. So the editing items
/// are on while a field is typed in, and the other shortcuts are looked at before the menu bar
/// has them (`App::menu_key_goes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenusFor {
    /// The main window: every item as it is.
    Main,
    /// Tile setup or Settings is open. `typing`: a field in it has the keyboard.
    Tool { typing: bool },
    /// A question or a message.
    Question,
    /// A file panel, with fields of its own.
    Panel,
    /// The main window, with a window of the system's in front that is not over it: the
    /// Playout Log's Export, Colours from quick edit, or any other.
    Beside,
}

impl MenusFor {
    /// Whether an item is on, `enabled` for the main window.
    fn item(self, cmd: &Cmd, enabled: bool) -> bool {
        let edits = edit_text(cmd).is_some_and(|t| !t.is_empty());
        match self {
            MenusFor::Main => enabled,
            MenusFor::Tool { typing } => edits && typing,
            MenusFor::Question => false,
            MenusFor::Panel => edits,
            MenusFor::Beside => enabled || edits,
        }
    }
}

/// A tool window's callbacks act on its state (`settings`, `session_settings`), taken
/// out of the app while they run.
macro_rules! on_tool {
    ($win:expr, $me:expr, $field:ident, $method:ident, |$s:ident, $a:ident, $i:ident $(, $arg:ident)*| $body:block) => {{
        let me = $me.clone();
        $win.$method(move |$($arg),*| {
            if let Some(app) = me.upgrade() {
                act(&app, move |$a, $i| {
                    if let Some(taken) = $a.$field.take() {
                        #[allow(unused_mut)]
                        let mut $s = taken;
                        $body
                        if $a.$field.is_none() {
                            $a.$field = Some($s);
                        }
                    }
                });
            }
        });
    }};
}

/// What both settings windows do the same way: Ctrl+W or the close button closes them,
/// and the main menu bar stays (a Mac has one; Slint would swap in an empty one).
fn wire_tool_window(w: &slint::Window, me: &std::rc::Weak<RefCell<App>>, session: bool) {
    let (window, typing): (&'static str, fn(&App) -> bool) = if session {
        ("Session Settings", |a| {
            a.session_settings
                .as_ref()
                .is_some_and(|s| s.win.global::<TextCommand>().get_typing())
        })
    } else {
        ("Settings", |a| {
            a.settings
                .as_ref()
                .is_some_and(|s| s.win.global::<TextCommand>().get_typing())
        })
    };
    let me2 = me.clone();
    w.on_close_requested(move || {
        if let Some(app) = me2.upgrade() {
            act(&app, move |a, _| a.close_tool(session));
        }
        slint::CloseRequestResponse::HideWindow
    });
    let me3 = me.clone();
    w.on_winit_window_event(move |_w, ev| {
        if let WindowEvent::Resized(_) = ev {
            window::note_fill(window, _w);
        }
        republish_typing(ev, &me3);
        tool_keys(ev, &me3, window, typing, MenuKeys::None);
        EventResult::Propagate
    });
}

/// Keys and modifiers in the Playout Log, a Speed Bar, Settings or Session Settings,
/// for the hot keys (see `App::tool_key_event`). `typing` says whether a field in the
/// window has the keyboard. Learn is not served here, as before: it waits for a key in
/// the main window or Cart Setup.
fn tool_keys(
    ev: &WindowEvent,
    me: &std::rc::Weak<RefCell<App>>,
    window: &'static str,
    typing: fn(&App) -> bool,
    menu: MenuKeys,
) {
    let Some(app) = me.upgrade() else { return };
    match ev {
        WindowEvent::ModifiersChanged(m) => {
            let m = m.state();
            with(&app, move |a| a.mods = m);
        }
        WindowEvent::KeyboardInput { event, .. } => {
            if let PhysicalKey::Code(code) = event.physical_key {
                let (pressed, repeat) = (event.state == ElementState::Pressed, event.repeat);
                // The menu's shortcuts (Ctrl+S, Ctrl+L …), as in the main window: Bubble
                // runs them itself on Windows, and only the main window used to, so a
                // Speed Bar in front passed none on. Never while typing, nor a key the
                // window keeps for itself (the Playout Log's Ctrl+C).
                // The hot keys below never take a menu shortcut, so both can be asked.
                if pressed
                    && !repeat
                    && !cfg!(target_os = "macos")
                    && let MenuKeys::Run(keeps) = menu
                {
                    with(&app, move |a| {
                        if !typing(a) && !keeps(code, a.mods) {
                            a.tool_shortcut(code);
                        }
                    });
                }
                // A full update only when a key goes on (not for every letter typed).
                with(&app, move |a| {
                    let typing = typing(a);
                    if let Some(ev) = a.tool_key_event(window, code, pressed, repeat, typing) {
                        a.last_input = Instant::now();
                        a.apply_intents(vec![Intent::Input(ev)]);
                        a.tick();
                    }
                });
            }
        }
        WindowEvent::Focused(false) => {
            // As for the main window: a release cannot be seen once Bubble is in the
            // background, so a hold-to-play cart started from here would never stop.
            act(&app, |a, i| {
                i.push(Intent::ReleaseHolds);
                a.mods = ModifiersState::empty();
            });
        }
        _ => {}
    }
}

/// Whether a tool window runs the menu's shortcuts (see `tool_keys`), and the keys it
/// keeps for itself.
#[derive(Clone, Copy)]
enum MenuKeys {
    /// Settings windows: they have their own (Ctrl+W closes them).
    None,
    Run(fn(KeyCode, ModifiersState) -> bool),
}

/// After a click, touch or key in a tool window, tells the hot key thread again whether
/// it is typing: a field may just have taken or lost the keyboard, and the next update
/// may be a second away (letters typed into a field must not play carts, and a hot key
/// after leaving one must not be kept from them). Asked a moment later, once Slint has
/// moved the focus and the fields have said so.
fn republish_typing(ev: &WindowEvent, me: &std::rc::Weak<RefCell<App>>) {
    if !matches!(
        ev,
        WindowEvent::MouseInput { .. } | WindowEvent::Touch(_) | WindowEvent::KeyboardInput { .. }
    ) && !(cfg!(target_os = "macos") && matches!(ev, WindowEvent::Focused(_)))
    {
        return;
    }
    let me = me.clone();
    slint::Timer::single_shot(Duration::from_millis(30), move || {
        if let Some(app) = me.upgrade() {
            with(&app, |a| {
                a.publish_tools();
                // The Mac's Edit menu follows the field.
                if a.menus_for() != a.menus_for {
                    a.tick();
                }
            });
        }
    });
}

/// The Playout Log's callbacks.
fn wire_playout_log(win: &crate::PlayoutLogWindow, me: &std::rc::Weak<RefCell<App>>) {
    let close = {
        let me = me.clone();
        move || {
            if let Some(app) = me.upgrade() {
                act(&app, |a, _| a.close_playout_log());
            }
        }
    };
    let close2 = close.clone();
    win.window().on_close_requested(move || {
        close2();
        slint::CloseRequestResponse::HideWindow
    });
    let me_keys = me.clone();
    win.window().on_winit_window_event(move |_w, ev| {
        if let WindowEvent::Resized(_) = ev {
            window::note_fill("Playout Log", _w);
        }
        // Ctrl+C copies the chosen rows (the window's own).
        tool_keys(
            ev,
            &me_keys,
            "Playout Log",
            |_| false,
            MenuKeys::Run(|k, m| k == KeyCode::KeyC && keys::command(m)),
        );
        EventResult::Propagate
    });
    let me2 = me.clone();
    win.on_row_pressed(move |i, shift, toggle| {
        if let Some(app) = me2.upgrade() {
            act(&app, move |a, _| {
                let snap = a.core.snapshot();
                if let Some(l) = &mut a.playout_log {
                    l.row_pressed(i.max(0) as usize, shift, toggle, &a.core, &snap);
                }
            });
        }
    });
    let me2 = me.clone();
    win.on_action(move |what| {
        let Some(app) = me2.upgrade() else { return };
        act(&app, move |a, _| {
            let snap = a.core.snapshot();
            let Some(l) = &mut a.playout_log else { return };
            match what.as_str() {
                "all" | "problems" => l.set_filter(what.as_str() == "problems", &a.core, &snap),
                "copy" => l.copy(),
                "clear" => a.clear_log = true,
                "export" => {
                    let csv = l.csv();
                    let name = format!(
                        "Playout Log {}.csv",
                        jiff::Zoned::now().strftime("%Y-%m-%d %H-%M")
                    );
                    // Beside new sessions (Settings ▸ General ▸ Default save location).
                    let location = a.core.session_root();
                    savepanel::show(
                        savepanel::Request {
                            title: if cfg!(target_os = "macos") {
                                "Export Playout Log".into()
                            } else {
                                "Export playout log".into()
                            },
                            button: "Export".into(),
                            name,
                            location,
                            ask_audio: false,
                        },
                        l.win.window(),
                        Box::new(move |c| {
                            if let Some(c) = c
                                && let Err(e) = std::fs::write(&c.path, csv)
                            {
                                bubble_core::log::info(&format!(
                                    "could not export the playout log: {e}"
                                ));
                            }
                        }),
                    );
                }
                _ => {}
            }
        });
    });
}

/// A Speed Bar's callbacks act on its `SpeedBar` (found by its cart).
fn wire_speed_bar(win: &crate::SpeedBarWindow, me: &std::rc::Weak<RefCell<App>>, id: Uuid) {
    fn with(
        me: &std::rc::Weak<RefCell<App>>,
        id: Uuid,
        f: impl FnOnce(&mut speedbar::SpeedBar, &Snapshot, &mut Vec<Intent>) + 'static,
    ) {
        if let Some(app) = me.upgrade() {
            act(&app, move |a, i| {
                let snap = a.core.snapshot();
                if let Some(b) = a.speed_bars.iter_mut().find(|b| b.id == id) {
                    f(b, &snap, i);
                }
            });
        }
    }
    let close = {
        let me = me.clone();
        move || {
            if let Some(app) = me.upgrade() {
                act(&app, move |a, _| {
                    if let Some(i) = a.speed_bars.iter().position(|b| b.id == id) {
                        let b = a.speed_bars.remove(i);
                        let _ = b.win.hide();
                    }
                });
            }
        }
    };
    let close2 = close.clone();
    win.window().on_close_requested(move || {
        close2();
        slint::CloseRequestResponse::HideWindow
    });
    let me_keys = me.clone();
    win.window().on_winit_window_event(move |_w, ev| {
        if let WindowEvent::Resized(_) = ev {
            window::note_fill("Speed Bar", _w);
        }
        tool_keys(ev, &me_keys, "Speed Bar", |_| false, MenuKeys::Run(|_, _| false));
        EventResult::Propagate
    });
    let me2 = me.clone();
    win.on_speed_changed(move |v| with(&me2, id, move |b, snap, i| b.speed(v, snap, i)));
    let me2 = me.clone();
    win.on_action(move |what| {
        with(&me2, id, move |b, snap, i| b.action(what.as_str(), snap, i));
    });
    let me2 = me.clone();
    win.on_time_chosen(move |t| with(&me2, id, move |b, _, i| b.time_chosen(t, i)));
}

fn wire_settings(win: &crate::SettingsWindow, me: &std::rc::Weak<RefCell<App>>) {
    wire_tool_window(win.window(), me, false);
    // Ctrl+W / ⌘W closes it (Escape does not).
    let me2 = me.clone();
    win.on_key(move |_| {
        if let Some(app) = me2.upgrade() {
            act(&app, |a, _| {
                if let Some(s) = &a.settings {
                    let _ = s.win.hide();
                }
                a.close_tool(false);
            });
        }
    });
    on_tool!(
        win,
        me,
        settings,
        on_choice_menu,
        |s, a, _i, field, row, x, y| {
            s.choices(field.as_str(), row.max(0) as usize, &a.core);
            s.win.set_popup_x(x);
            s.win.set_popup_y(y);
            settings::open_menu(&s.win, x, y, |w| w.invoke_open_popup());
        }
    );
    on_tool!(win, me, settings, on_popup_chosen, |s, a, i, id| {
        if let Some(cmd) = s.chosen(id, &a.core) {
            a.command(cmd, i);
        }
    });
    on_tool!(win, me, settings, on_level_changed, |s, a, _i, v| {
        s.level(v, &mut a.core);
    });
    on_tool!(win, me, settings, on_level_reset, |s, a, _i| {
        s.level(bubble_project::DEFAULT_MASTER_GAIN_DB, &mut a.core);
        s.win.set_level(bubble_project::DEFAULT_MASTER_GAIN_DB);
    });
    on_tool!(win, me, settings, on_toggle, |s, a, i, what, row| {
        if let Some(cmd) = s.toggle(what.as_str(), row.max(0) as usize, &a.core) {
            a.command(cmd, i);
        }
    });
    on_tool!(win, me, settings, on_alias_edited, |s, a, _i, row, t| {
        s.alias(row.max(0) as usize, t.as_str(), &mut a.core);
    });
    on_tool!(win, me, settings, on_action, |s, a, i, what, row| {
        if what.as_str() == "choose-folder" {
            a.core.files.request(Purpose::ChooseFolder);
        } else if let Some(cmd) = s.action(what.as_str(), row.max(0) as usize, &mut a.core) {
            a.command(cmd, i);
        }
    });
}

/// The session's part of Settings: its own callbacks on the same window (`s-…`).
fn wire_session_settings(win: &crate::SettingsWindow, me: &std::rc::Weak<RefCell<App>>) {
    on_tool!(
        win,
        me,
        session_settings,
        on_s_choice_menu,
        |s, a, _i, field, row, x, y| {
            let snap = a.core.snapshot();
            s.choices(field.as_str(), row.max(0) as usize, &snap);
            s.win.set_popup_x(x);
            s.win.set_popup_y(y);
            settings::open_menu(&s.win, x, y, |w| w.invoke_open_popup());
        }
    );
    on_tool!(win, me, session_settings, on_s_popup_chosen, |s, a, i, id| {
        let snap = a.core.snapshot();
        s.chosen(id, &snap, i);
    });
    on_tool!(
        win,
        me,
        session_settings,
        on_edited,
        |s, a, i, field, row, text| {
            let snap = a.core.snapshot();
            s.edited(field.as_str(), row.max(0) as usize, text.as_str(), &snap, i);
        }
    );
    on_tool!(win, me, session_settings, on_slider, |s, _a, i, field, v| {
        s.slider(field.as_str(), v, i);
    });
    on_tool!(win, me, session_settings, on_reset, |s, _a, i, field| {
        s.reset(field.as_str(), i);
    });
    on_tool!(win, me, session_settings, on_chose, |s, _a, i, field, v| {
        s.chose(field.as_str(), v, i);
    });
    on_tool!(
        win,
        me,
        session_settings,
        on_s_action,
        |s, a, i, what, row| {
            let snap = a.core.snapshot();
            if what.as_str() == "remove-group" {
                // Asks first when the group has tiles (D-78).
                let has = snap.project.groups.get(row.max(0) as usize).filter(|g| {
                    snap.project.carts().any(|(_, c)| c.cart.group == Some(g.id))
                });
                if let Some(g) = has {
                    a.delete_group = Some(g.id);
                } else {
                    s.action(what.as_str(), row.max(0) as usize, &snap, i);
                }
            } else if what.as_str() == "delete-page" {
                // Asks first, as the tab's Delete Page… does.
                if snap.project.pages.len() > 1 {
                    a.delete_page = a.page_at(row.max(0) as usize);
                }
            } else if what.as_str() == "clean-up" {
                // Asks first, listing the files as counted.
                if let Some(UnusedState::Counted(u)) = &a.core.cleanup.state
                    && !u.files.is_empty()
                {
                    a.clean_up = Some(u.files.clone());
                }
            } else {
                s.action(what.as_str(), row.max(0) as usize, &snap, i);
            }
        }
    );
}

fn wire(ui: &MainWindow, app: &Rc<RefCell<App>>) {
    #[cfg(any(windows, test))]
    {
        let app = Rc::downgrade(app);
        crate::awake::on_back(move |why| {
            if let Some(app) = app.upgrade() {
                with(&app, move |a| a.draw_after_screen_off(why));
            }
        });
    }
    on!(ui, app, on_menu_activated, |a, i, id| {
        if let Some(cmd) = usize::try_from(id)
            .ok()
            .and_then(|id| a.menu_cmds.get(id).cloned())
        {
            a.menu_command(cmd, i);
        }
        // A checkable item flips its own mark; rebuild so the marks follow the state.
        a.menu_sig = 0;
    });
    on!(
        ui,
        app,
        on_cell_down,
        |a, i, idx, right, touch, shift, alt, ctrl| {
            a.cell_down(idx, right, touch, shift, alt, ctrl, i);
        }
    );
    on!(ui, app, on_cell_up, |a, i, _idx, _touch| {
        if let Some(c) = a.pressed.take() {
            i.push(Intent::PointerUp(c));
        }
    });
    on!(ui, app, on_cell_tap, |a, i, idx| {
        a.cell_tap(idx, i);
    });
    on!(ui, app, on_cell_hold, |a, _i, idx| {
        a.cell_secondary(idx);
    });
    on!(ui, app, on_cell_double, |a, _i, idx| {
        if a.edit_mode
            && let Some((p, r, c)) = a.cell_pos(idx)
            && a.cart_at(idx).is_none()
        {
            a.ask_for_files(p, r, c, true);
        }
    });
    on!(ui, app, on_cell_drop, |a, i, from, to, copy| {
        a.cell_drop(from, to, copy, i);
    });
    on!(ui, app, on_cancel_job, |a, _i| {
        if a.core.session_loading() {
            a.core.cancel_load();
        } else {
            a.core.cancel_job();
        }
    });
    on!(ui, app, on_toggle_mode, |a, _i| {
        a.toggle_edit_mode();
        // EDIT seemed slower to a mouse than to a finger on the Surface: measure it.
        if let Some((at, by)) = LAST_PRESS.get() {
            log_info(&format!(
                "EDIT {} by {by}, {} ms after the press",
                if a.edit_mode { "on" } else { "off" },
                at.elapsed().as_millis()
            ));
        }
    });
    on!(ui, app, on_select_page, |a, i, p| {
        i.push(Intent::SetPage(p as usize));
        // The second click of a double-click (rename) selects the same page again.
        if a.renaming.is_some_and(|(r, _)| r != p as usize) {
            a.renaming = None;
            a.not_typing();
        }
    });
    on!(ui, app, on_start_rename, |a, _i, p| {
        // Show mode locks the page names and order too.
        if a.edit_mode {
            a.start_rename(p as usize);
        }
    });
    on!(ui, app, on_renamed, |a, i, p, text| {
        if let Some((_, at)) = a.renaming.filter(|(r, _)| *r == p as usize) {
            let name = text.trim().to_string();
            // The page it was begun on, if it is still there.
            if !name.is_empty()
                && a.page_now(at).is_some()
            {
                i.push(Intent::RenamePage(at.id, name));
            }
            a.renaming = None;
            a.not_typing();
        }
    });
    on!(ui, app, on_page_menu, |a, _i, p, x, y| {
        a.page_menu(p as usize, x, y);
    });
    on!(ui, app, on_move_page, |a, i, from, to| {
        // For the report of a tab moving by itself after its menu.
        let since = MENU_CLOSED
            .get()
            .map_or("no menu yet".to_string(), |t| format!("{} ms after a menu closed", t.elapsed().as_millis()));
        log_info(&format!("page moved by dragging: {from} to {to}, {since}"));
        if from != to && a.edit_mode {
            i.push(Intent::MovePage(from as usize, to as usize));
        }
    });
    on!(ui, app, on_add_page, |_a, i| {
        i.push(Intent::AddPage);
    });
    on!(ui, app, on_stop_page, |a, i| {
        let p = a.page_shown;
        i.push(Intent::StopPage(p));
    });
    on!(ui, app, on_stop_all, |_a, i| {
        i.push(Intent::StopAll(false));
    });
    on!(ui, app, on_alerts_clicked, |a, _i| {
        if let Some(ui) = a.ui.upgrade() {
            ui.set_alerts_open(!ui.get_alerts_open());
        }
    });
    on!(ui, app, on_alert_dismissed, |a, _i, id| {
        a.core.dismiss_alert(id as u64);
    });
    on!(ui, app, on_alert_action, |a, _i, id| {
        a.alert_action(id as u64);
    });
    on!(ui, app, on_popup_chosen, |a, i, idx| {
        a.popup_chosen(idx as usize, i);
    });
    // Quick edit.
    on!(ui, app, on_qe_close, |a, _i| {
        a.close_quick_edit();
    });
    on!(ui, app, on_qe_label, |a, i, text| {
        a.qe_edit(i, move |c| c.label = text.to_string());
    });
    on!(ui, app, on_qe_colour, |a, i, idx| {
        if let Some(sw) = model::SWATCHES.get(idx as usize).copied() {
            a.qe_edit(i, move |c| {
                c.color = (sw != model::DEFAULT_CART_COLOR).then(|| model::hex(sw))
            });
            a.qe_refresh();
        }
    });
    on!(ui, app, on_qe_gain, |a, i, v| {
        // 0 dB is easy to hit.
        let db = if v.abs() < 0.25 {
            0.0
        } else {
            (v * 10.0).round() / 10.0
        };
        a.qe_edit(i, move |c| c.gain_db = db);
    });
    on!(ui, app, on_qe_choice_menu, |a, _i, field, x, y| {
        a.choice_menu(field.as_str(), x, y);
    });
    on!(ui, app, on_qe_flag, |a, i, field, on| {
        let field = field.to_string();
        a.qe_edit(i, move |c| match field.as_str() {
            "loop" => c.looping = on,
            "next" => c.play_next = on.then(|| "next_cell".to_string()),
            "stop-all" => c.on_play.stop = if on { StopScope::All } else { StopScope::None },
            _ => {}
        });
        a.qe_refresh();
    });
    on!(ui, app, on_qe_action, |a, i, action| {
        a.qe_action(action.as_str(), i);
    });
    on!(ui, app, on_blocked_click, |a, _i| {
        if let Some(s) = &a.setup {
            window::focus(s.win.window());
        }
    });
    // Closing with unsaved changes asks first.
    let a = app.clone();
    ui.window().on_close_requested(move || {
        let keep = with(&a, App::close_requested);
        if keep.unwrap_or(true) {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
}

/// "1.2 of 3.4 GB" or "3 of 12 files".
fn progress_text(c: &bubble_core::app::JobControl) -> Option<String> {
    let (done, total) = c.progress();
    if total == 0 {
        return None;
    }
    Some(if c.in_bytes {
        const GB: f64 = 1e9;
        const MB: f64 = 1e6;
        // A package is gone through twice (checked, then copied out), so the count runs to
        // twice its size: shown as the package's own size.
        let (done, total) = (done as f64 / 2.0, total as f64 / 2.0);
        if total < GB {
            format!("{:.0} of {:.0} MB", done / MB, total / MB)
        } else {
            format!("{:.1} of {:.1} GB", done / GB, total / GB)
        }
    } else {
        format!("{done} of {total} files")
    })
}

/// Where the time goes when the page changes, for the log (backlog B-018).
struct PageTiming {
    /// The input that asked for the page (or, with none just before, the start of show).
    input: Instant,
    /// `App::show` began, and its work on the cart wall's model: building the tiles for
    /// the page, then handing them to the window.
    began: Instant,
    build: Duration,
    sync: Duration,
    /// `App::show` ended: everything Bubble's own code does is over.
    rust_done: Instant,
    /// The renderer started the next frame of the main window.
    before: Option<Instant>,
    tiles: usize,
    labelled: usize,
    long: usize,
}

thread_local! {
    static PAGE_TIMING: RefCell<Option<PageTiming>> = const { RefCell::new(None) };
}

/// A page change has been handed to the window; its next frame is timed.
fn page_change_shown(t: PageTiming) {
    PAGE_TIMING.with(|p| *p.borrow_mut() = Some(t));
}

/// The main window's next frame starts: Slint has had its turn on the properties, and
/// drawing (lazy property and text layout work included) follows.
fn page_change_frame_starts() {
    PAGE_TIMING.with(|p| {
        if let Some(t) = p.borrow_mut().as_mut()
            && t.before.is_none()
        {
            t.before = Some(Instant::now());
        }
    });
}

/// The main window's frame is drawn (commands issued; the buffer swap, which may wait
/// for the screen, is not in it). Logged when a page change took over two frames, or
/// always during the graphics audit.
fn page_change_drawn() {
    let Some(t) = PAGE_TIMING.with(|p| p.borrow_mut().take()) else {
        return;
    };
    let now = Instant::now();
    let total = now - t.input;
    // No frame followed (nothing on screen changed): a later frame is not this change's.
    let Some(before) = t.before else { return };
    if total > Duration::from_secs(1) {
        return;
    }
    // (Not during the soak, which changes pages all night.)
    if total > Duration::from_millis(33) || (crate::audit::folder().is_some() && !crate::audit::soak()) {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        log_info(&format!(
            "page change: rust {:.1} ms (core {:.1}, tiles built {:.1}, handed over {:.1}, \
             rest {:.1}), until frame {:.1} ms, drawing {:.1} ms, until drawn {:.1} ms \
             [{} tiles, {} labelled, {} long labels]",
            ms(t.rust_done - t.input),
            ms(t.began - t.input),
            ms(t.build),
            ms(t.sync),
            ms((t.rust_done - t.began).saturating_sub(t.build + t.sync)),
            ms(before - t.rust_done),
            ms(now - before),
            ms(total),
            t.tiles,
            t.labelled,
            t.long,
        ));
    }
}

thread_local! {
    /// When the main window last saw a press, and from what (for the EDIT timing log).
    static LAST_PRESS: Cell<Option<(Instant, &'static str)>> = const { Cell::new(None) };
}

/// The cell that takes files dropped at a point in the window (-1: none).
fn drop_cell(ui: &MainWindow, (x, y): (f32, f32)) -> i32 {
    if ui.invoke_on_alert_list(x, y) { -1 } else { ui.invoke_cell_at(x, y) }
}

/// A press at a point in the main window, before it does what it does there.
fn pressed_at(ui: &MainWindow, x: f32, y: f32) {
    end_rename_outside(ui, x, y);
    // The list of alerts is in nobody's way: a press outside closes it, and plays the tile,
    // changes the page or stops all the same.
    if ui.get_alerts_open() && !ui.invoke_on_alerts(x, y) {
        ui.set_alerts_open(false);
    }
}

/// A press anywhere but the page name being typed ends the rename, keeping the name.
fn end_rename_outside(ui: &MainWindow, x: f32, y: f32) {
    if ui.get_renaming() < 0 {
        return;
    }
    let (rx, ry) = (ui.get_rename_x(), ui.get_rename_y());
    let inside = x >= rx && x < rx + ui.get_rename_w() && y >= ry && y < ry + ui.get_rename_h();
    if !inside {
        ui.set_end_rename(ui.get_end_rename().wrapping_add(1));
    }
}

/// Window events Slint does not report: physical keys (hot keys), modifiers, focus,
/// the window's place, OS file drops, theme and scale changes.
fn hook_window_events(ui: &MainWindow, app: &Rc<RefCell<App>>) {
    let app = app.clone();
    // One full repaint after a minimise/restore (see `App::full_redraw`).
    let restored = Rc::new(Cell::new(false));
    let ui_for_press = ui.as_weak();
    ui.window().on_winit_window_event(move |_w, ev| {
        match ev {
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => {
                LAST_PRESS.set(Some((Instant::now(), "mouse")));
                if let Some(ui) = ui_for_press.upgrade() {
                    window::sync_pointer(&ui);
                    if let Some((x, y)) = window::pointer_in_window(&ui) {
                        pressed_at(&ui, x, y);
                    }
                }
            }
            WindowEvent::Touch(t)
                if t.phase == slint::winit_030::winit::event::TouchPhase::Started =>
            {
                LAST_PRESS.set(Some((Instant::now(), "touch")));
                if let Some(ui) = ui_for_press.upgrade() {
                    let s = ui.window().scale_factor() as f64;
                    pressed_at(&ui, (t.location.x / s) as f32, (t.location.y / s) as f32);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // While Learn waits, the key is the trigger: it must not also type into
                // the field that has the keyboard (quick edit's Label).
                let learning = app
                    .try_borrow()
                    .is_ok_and(|a| a.lock().learning().is_some());
                if let PhysicalKey::Code(code) = event.physical_key {
                    let (pressed, repeat) = (event.state == ElementState::Pressed, event.repeat);
                    act(&app, move |a, i| a.key(code, pressed, repeat, i));
                }
                if learning {
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                let m = m.state();
                with(&app, move |a| a.mods = m);
            }
            WindowEvent::Focused(false) => {
                // Key releases cannot be seen while Bubble is in the background, so a
                // held hold-to-play cart would never stop: release them now.
                act(&app, |a, i| {
                    i.push(Intent::ReleaseHolds);
                    a.mods = ModifiersState::empty();
                });
            }
            WindowEvent::Focused(true) | WindowEvent::Occluded(false) => {
                with(&app, |a| a.full_redraw());
                if cfg!(target_os = "macos") && matches!(ev, WindowEvent::Focused(true)) {
                    // Once macOS is done with this window.
                    let app = Rc::downgrade(&app);
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(app) = app.upgrade() {
                            with(&app, |a| a.keep_tool_in_front());
                        }
                    });
                }
            }
            WindowEvent::Moved(_) => {
                with(&app, |a| a.track_place());
            }
            WindowEvent::Resized(size) => {
                // Minimised windows report a zero size on Windows.
                if size.width == 0 || size.height == 0 {
                    restored.set(true);
                } else if restored.replace(false) {
                    with(&app, |a| a.full_redraw());
                }
                with(&app, |a| a.track_place());
            }
            WindowEvent::HoveredFile(_) => {
                act(&app, |a, _| a.drag_hover = true);
            }
            WindowEvent::HoveredFileCancelled => {
                act(&app, |a, _| {
                    a.drag_hover = false;
                    a.drag_tab = None;
                });
            }
            WindowEvent::DroppedFile(p) => {
                // One event per file; take them all together once they have arrived.
                let p = p.clone();
                // Dropped: no longer hovering, so a hold over a tab can't switch the page
                // in the moment before the drop is taken.
                with(&app, move |a| {
                    a.drops.push(p);
                    a.drag_hover = false;
                    a.drag_tab = None;
                });
                let a2 = app.clone();
                slint::Timer::single_shot(Duration::from_millis(10), move || {
                    act(&a2, |a, i| a.finish_drop(i));
                });
            }
            WindowEvent::ThemeChanged(t) => {
                let dark = *t == slint::winit_030::winit::window::Theme::Dark;
                with(&app, move |a| {
                    if let Some(ui) = a.ui.upgrade() {
                        ui.global::<Theme>().set_system_dark(dark);
                        // Menus following the system pick up its new mode (judged by what
                        // is shown, which the audit or the soak may set apart from the
                        // preferences).
                        #[cfg(windows)]
                        if window::follows_system() {
                            window::set_menu_theme(bubble_core::prefs::Appearance::System);
                        }
                    }
                });
            }
            WindowEvent::Destroyed => {
                // The system is quitting Bubble (e.g. ⌘Q from the app menu): keep
                // unsaved work for recovery.
                with(&app, |a| a.on_exit());
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

impl App {
    fn new(core: Core, ui: &MainWindow) -> Self {
        let tiles = Rc::new(VecModel::default());
        let pages = Rc::new(VecModel::default());
        let busy = Rc::new(VecModel::default());
        ui.set_busy(ModelRc::from(busy.clone()));
        ui.set_tiles(ModelRc::from(tiles.clone()));
        let lives = Rc::new(VecModel::default());
        ui.set_lives(ModelRc::from(lives.clone()));
        ui.set_pages(ModelRc::from(pages.clone()));
        let alert_rows = Rc::new(VecModel::default());
        ui.set_alert_rows(ModelRc::from(alert_rows.clone()));
        let (save_tx, save_rx) = std::sync::mpsc::channel();
        App {
            core,
            ui: ui.as_weak(),
            edit_mode: true,
            selected: None,
            cursor_empty: None,
            pressed: None,
            ids: Vec::new(),
            page_shown: 0,
            tiles,
            lives,
            pages,
            alert_rows,
            busy,
            menu_sig: 0,
            menu_layout: 0,
            menu_wait: slint::Timer::default(),
            menu_cmds: Vec::new(),
            menu_keys: Vec::new(),
            menus_for: MenusFor::Main,
            shortcuts: menu::Shortcuts::new(&Default::default()),
            popup: Vec::new(),
            quick_edit: None,
            qe_cart: None,
            qe_seen: None,
            qe_soft: false,
            qe_gen: 0,
            qe_around: Default::default(),
            renaming: None,
            dialog: None,
            alerts: Alerts::new(),
            alert_for: None,
            picker: colour::Picker::new(),
            picker_setup: false,
            picker_cart: None,
            close_qe_after_setup: false,
            setup_seq: 0,
            settings_seq: 0,
            setup: None,
            setup_close_ask: false,
            setup_guard: None,
            key_gate: Arc::default(),
            settings: None,
            session_settings: None,
            speed_bars: Vec::new(),
            playout_log: None,
            log_place: None,
            log_columns: None,
            clear_log: false,
            me: std::rc::Weak::new(),
            save_open: false,
            save_panel: savepanel::show,
            save_tx,
            save_rx,
            ask_audio: false,
            confirm_close: false,
            confirm_quit: false,
            quit_after_job: false,
            about: false,
            shutdown_held: false,
            allow_close: false,
            relink: false,
            start_answered: false,
            start_idle: None,
            delete_page: None,
            delete_group: None,
            devices_looked: Instant::now(),
            clean_up: None,
            place: Default::default(),
            mods: ModifiersState::empty(),
            hook_miss_logged: false,
            gate_shut_logged: false,
            refusals_logged: 0,
            drag_hover: false,
            drag_tab: None,
            drops: Vec::new(),
            last_title: String::new(),
            exited: false,
            first_tick: true,
            started: false,
            started_at: None,
            startup_over: false,
            accent: None,
            accent_read: None,
            interval: IDLE,
            progress_steps: 0,
            last_tick: Instant::now(),
            stall_expected_until: None,
            load_since: None,
            reloading: None,
            timer: std::rc::Weak::new(),
            last_input: Instant::now(),
            last_wake: Instant::now(),
            was_playing: false,
            refresh_due: false,
            last_playing: Instant::now(),
        }
    }

    fn apply_intents(&mut self, intents: Vec<Intent>) {
        if !intents.is_empty() {
            self.core.apply(intents);
            self.take_selection();
        }
    }

    /// Applies a selection the core asked for (a cart just created, pasted or
    /// assigned; none after opening a session).
    fn take_selection(&mut self) {
        if let Some(s) = self.core.select.take() {
            self.selected = s;
            self.cursor_empty = None;
        }
    }

    /// The system accent colour, read every two seconds and passed to the windows.
    fn follow_accent(&mut self, ui: &MainWindow) {
        if self
            .accent_read
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        self.accent_read = Some(Instant::now());
        let a = window::system_accent();
        if a == self.accent {
            return;
        }
        self.accent = a;
        if let Some([base, light, deep]) = a {
            let c = |v: [u8; 3]| slint::Color::from_rgb_u8(v[0], v[1], v[2]);
            let t = ui.global::<Theme>();
            t.set_accent_base(c(base));
            t.set_accent_light(c(light));
            t.set_accent_deep(c(deep));
        }
    }

    /// Starts audio, MIDI, recovery and the session, once (after the first frame).
    fn begin(&mut self) {
        if self.started {
            return;
        }
        let t = Instant::now();
        if let Some(ui) = self.ui.upgrade() {
            window::finish_restore(&ui);
            window::link_session_files(!self.core.prefs.no_file_link);
            window::on_session_end(
                &ui,
                self.core.saver_for_session_end(),
                self.core.holder_for_session_end(),
            );
            window::keep_menus_out_of_the_way(&ui);
            window::keep_updating_while_moved(ui.window(), false);
            crate::stall::start();
            self.key_gate.window.store(
                window::hwnd(ui.window()),
                std::sync::atomic::Ordering::Relaxed,
            );
            hotkeys::start(
                self.key_gate.clone(),
                self.core.ctrl.clone(),
                self.core.repaint.clone(),
            );
            window::round_corners(ui.window());
            window::set_icon(ui.window());
        }
        log_info("first frame drawn; starting audio, MIDI and the session");
        self.core.start();
        self.started = true;
        self.started_at = Some(Instant::now());
        log_info(&format!(
            "start-up: core started in {:.2} s",
            t.elapsed().as_secs_f32()
        ));
        self.tick();
    }

    /// One refresh: the core's per-frame work, then everything shown.
    fn tick(&mut self) {
        let _phase = crate::stall::enter(crate::stall::Phase::Update);
        let Some(ui) = self.ui.upgrade() else { return };
        TICKS.fetch_add(1, Ordering::Relaxed);
        if self.exited {
            return;
        }
        self.core.crash_test();
        let edited = self.setup_edited();
        self.core.tile_setup_edited(edited);
        // A session coming in replaces the carts these were showing.
        if self.quick_edit.is_some() && self.core.session_loading() {
            self.close_quick_edit();
        }
        // Windows wants to shut down with unsaved work: it has been held back, so ask.
        // A job still running is waited for first, as when closing (it stays held).
        if self.core.session_end_held() {
            window::bring_to_front(&ui);
            if let Some(label) = self.core.waited_job() {
                log_info(&format!(
                    "Windows is shutting down while \"{}\" runs: asking once it is done",
                    label
                ));
                self.quit_after_job = true;
                self.core.closing_after_job = Some(label);
            } else {
                self.ask_to_quit();
            }
            self.shutdown_held = true;
        }
        // Windows keeps showing why it waits until the answer is carried out: a save, and
        // for an untitled session its panel, still has to end.
        if self.shutdown_held
            && !self.confirm_close
            && !self.confirm_quit
            && !self.quit_asks_setup()
            && !self.quit_after_job
            && !self.core.saving_first()
            && !self.allow_close
        {
            self.shutdown_held = false;
            window::release_shutdown(&ui);
        }
        // A trigger from the keyboard or the screen waits for the same thread.
        let gap = self.last_tick.elapsed();
        // Expected stalls are still logged, but tagged, so a real stall in those windows
        // is not hidden: a session coming in (the loading dialog is up and nothing can
        // be pressed), or Cart Setup being made (its opening is logged with its own
        // times). An untagged line is a press that would have waited.
        let why = if crate::stall::pc_paused_within(gap + Duration::from_secs(1)) {
            " (the PC was paused)"
        } else if self.core.session_loading() {
            " (session loading)"
        } else if self.stall_expected_until.is_some_and(|t| Instant::now() < t) {
            " (Cart Setup opening)"
        } else {
            ""
        };
        if self.started && gap > self.interval + STALL_LOGGED {
            log_info(&format!(
                "interface stalled{why}: {} ms since the last update, {} ms expected",
                gap.as_millis(),
                self.interval.as_millis()
            ));
        }
        self.last_tick = Instant::now();
        if self.first_tick {
            self.first_tick = false;
            log_info("first frame shown");
            window::keep_on_screen(&ui);
            if let Some(dark) = window::system_dark(&ui) {
                ui.global::<Theme>().set_system_dark(dark);
            }
            window::set_title_bar_theme(&ui, self.prefs.appearance);
        }
        self.follow_accent(&ui);
        if cfg!(target_os = "macos")
            && let Some(dark) = window::system_dark(&ui)
            && ui.global::<Theme>().get_system_dark() != dark
        {
            ui.global::<Theme>().set_system_dark(dark);
        }
        let audio_wake = self.core.watch_audio();
        self.core.poll_midi();
        self.core.poll_devices();
        // Neither WASAPI nor CoreAudio tells cpal when a device comes or goes, so
        // Settings' Audio page looks again every few seconds (on a helper thread).
        if self.settings.as_ref().is_some_and(|s| s.win.get_section() == 2)
            && self.devices_looked.elapsed() > Duration::from_secs(3)
        {
            self.devices_looked = Instant::now();
            self.core.scan_devices();
        }
        self.core.poll_open();
        // Files looked at on a helper thread (a slow folder): applied when back.
        self.core.poll_prepared();
        // Its session has been replaced (not merely asked for: that can fail), and what
        // it changed there was taken back.
        if self.setup.is_some() && self.core.tile_setup.is_none() {
            let mut none = Vec::new();
            self.close_setup(false, &mut none);
            self.core.apply(none);
        }
        self.take_selection();
        self.core.check_cloud();
        let mut snap = self.core.snapshot();
        self.core.note_loaded(&snap);

        let mut intents = Vec::new();
        self.core.raise_later(self.quiet(&snap), &snap, &mut intents);
        if std::mem::take(&mut self.core.quit_again) {
            log_info("edited while saving before quitting: asking again");
            self.ask_to_quit();
        }
        if let Some(p) = self.core.open_at_start.take() {
            self.core.open_any(p, &snap, &mut intents);
        }
        // Later launches hand over here: come to the front, and open their file.
        let requests: Vec<_> = self.core.requests.try_iter().collect();
        for r in requests {
            window::bring_to_front(&ui);
            log_info(&format!("another launch asked to show Bubble ({r:?})"));
            if let Some(p) = r {
                self.core.open_any(p, &snap, &mut intents);
            }
        }
        // Before poll_job, so audio a finished job adds is in the project by now.
        // Copying audio in and converting it change the session: not on the way out, or it
        // would close with a change nobody was told of. They go on after Cancel.
        if !self.on_the_way_out() {
            self.core.wav_check_when_idle();
            self.core.poll_outside();
        }
        self.core.poll_job(&mut intents);
        // Session Settings' unused audio files: counted on a helper thread while open.
        self.core.poll_unused(self.session_settings.is_some());
        self.core.collect_when_idle();
        self.core.file_results(&snap, &mut intents);
        if let Some(i) = self.alerts.poll()
            && let Some(d) = self.alert_for.take()
        {
            self.alert_answer(d, i, &mut intents);
        }
        // The system colour picker: the quick edit cart, or Cart Setup's draft, follows it.
        let picked = self.picker.poll();
        // The colour dialog took the mouse while it was open, and the press that opened
        // it was never let go in the window: Slint kept the swatch holding the mouse, so
        // every later click anywhere went to the swatch and opened the dialog again
        // (Cart Setup could not be left). The pointer leaving cancels that press.
        if picked.is_some_and(|p| p.closed) {
            if let Some(s) = &self.setup {
                s.win
                    .window()
                    .dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
            if let Some(ui) = self.ui.upgrade() {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
        }
        if let Some(p) = picked
            && let Some((r, g, b)) = p.rgb
        {
            let rgb = [r, g, b];
            if self.picker_setup {
                if let Some(s) = &mut self.setup {
                    s.set_colour(Some(rgb));
                }
            } else if self.quick_edit.is_some() {
                self.qe_edit(&mut intents, |c| {
                    c.color = (rgb != model::DEFAULT_CART_COLOR).then(|| model::hex(rgb))
                });
                self.qe_refresh();
            }
        }
        // A handle dragged into Cart Setup's edge scrolls the waveform.
        if let Some(s) = &mut self.setup {
            s.auto_scroll(&snap, &mut intents);
        }
        if let Ok(choice) = self.save_rx.try_recv() {
            self.save_open = false;
            self.save_chosen(choice, &mut intents);
        }
        self.drag_over_tabs(&ui, &snap, &mut intents);
        if !intents.is_empty() {
            self.apply_intents(intents);
            snap = self.core.snapshot();
        }
        if let Some(s) = &mut self.settings {
            s.poll_save(&mut self.core);
        }
        // File panels hang on Cart Setup while it is open (it stays in front), or on
        // Settings when it asked (Choose… for the new-session folder).
        let parent = if let Some(s) = &self.setup {
            s.win.window().window_handle()
        } else if let Some(s) = self
            .settings
            .as_ref()
            .filter(|s| window::is_key(s.win.window()))
        {
            s.win.window().window_handle()
        } else {
            ui.window().window_handle()
        };
        self.core.files.launch(&parent);
        self.core.autosave();
        if std::mem::take(&mut self.core.quit_after_save) {
            self.quit_after_apply();
        }
        // The job that held up closing is done and applied: ask to close again, once
        // nothing has played for a couple of seconds (not a question mid-show).
        if self.quit_after_job
            && self.core.waited_job().is_none()
            && !self.core.has_unapplied_work()
            && self.last_playing.elapsed() >= Duration::from_secs(2)
        {
            self.quit_after_job = false;
            self.core.closing_after_job = None;
            if self.shutdown_held {
                // Windows is waiting: its question straight away, shutdown still held.
                self.ask_to_quit();
            } else {
                let w = self.ui.clone();
                slint::Timer::single_shot(Duration::from_millis(1), move || {
                    if let Some(ui) = w.upgrade() {
                        ui.window()
                            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
                    }
                });
            }
        }
        if self.place.due() {
            self.core.save_prefs();
        }

        self.show(&ui, &snap);
        self.publish_key_gate(&ui, &snap);

        let playing = snap
            .runtime
            .values()
            .any(|r| matches!(r.state, Cs::Playing | Cs::Stopping));
        // While playing, and once more as the last cart stops: the 2 s tail below
        // counts from the stop, however long the updates before it were apart.
        if playing || self.was_playing {
            self.last_playing = Instant::now();
        }
        self.was_playing = playing;
        self.interval = if self.drag_hover || self.setup.as_ref().is_some_and(|s| s.is_dragging()) {
            DRAGGING
        } else if self.last_input.elapsed() < Duration::from_millis(600)
            // A hot key, MIDI or engine event: the audio thread applies a trigger a
            // moment after it is sent, so the steady rate for a moment catches what it
            // changed (a cart starting, a fade beginning, an Outro queued).
            || self.last_wake.elapsed() < Duration::from_millis(250)
            // Cart Setup's meter falls, and its view follows scrolling, for a while after.
            || (self.setup.is_some() && self.last_input.elapsed() < Duration::from_secs(2))
            // Just stopped: the tiles settle back.
            || (!playing && self.last_playing.elapsed() < Duration::from_secs(2))
        {
            PLAYING
        } else if playing {
            // Only when something shown next changes (a countdown's next second, a bar's
            // next pixel), not 30 times a second; anything sooner still wakes it.
            self.playing_wake(&snap).min(self.other_wake(&snap))
        } else {
            self.other_wake(&snap)
        };
        if let Some(d) = audio_wake {
            self.interval = self.interval.min(d);
        }
        if let Some(t) = self.timer.upgrade() {
            t.restart_with(self.interval);
        }
        crate::stall::ticked(self.interval);
    }

    /// Tells the hot key thread what the keyboard is wanted for now.
    fn publish_key_gate(&self, ui: &MainWindow, snap: &Snapshot) {
        let g = &self.key_gate;
        let typing = ui.global::<TextCommand>().get_typing();
        let learning = {
            let mut c = self.lock();
            // Step to next's keys play in Show mode only; kept in step here for every
            // way Edit mode changes (the toggle sets it at once too).
            c.set_show_mode(!self.edit_mode);
            c.learning().is_some() || c.step_learning().is_some()
        };
        let live = self.started
            && !self.core.session_loading()
            && !typing
            && !learning
            && self.quick_edit.is_none()
            && self.renaming.is_none()
            && self.no_dialog_up()
            && self.setup.is_none();
        g.live.store(live, Ordering::Relaxed);
        // The other windows: as above, but typing is asked of each window itself, and
        // quick edit (the main window's) does not count; see `KeyGate::tools_live`.
        g.tools_live.store(self.tools_live(learning), Ordering::Relaxed);
        self.publish_tools();
        g.edit_mode.store(self.edit_mode, Ordering::Relaxed);
        // Step to next's Play and Reset keys are taken by the hook too, so they never
        // wait for this thread (D-77).
        let st = &snap.project.settings.step_to_next;
        let step = st.enabled.then(|| st.play.iter().chain(&st.reset)).into_iter().flatten();
        g.set_bound(
            snap.project
                .bindings
                .iter()
                .map(|b| &b.source)
                .chain(step)
                .filter_map(|s| match s {
                    bubble_project::BindingSource::Key { key, .. } => Some(key.clone()),
                    _ => None,
                })
                .collect(),
        );
        let plain = self.shortcuts.plain();
        if let Ok(mut s) = g.shortcuts.lock()
            && *s != plain
        {
            *s = plain;
        }
    }

    /// Keys may trigger with a tool window in front: see `KeyGate::tools_live`.
    fn tools_live(&self, learning: bool) -> bool {
        self.started
            && !self.core.session_loading()
            && !learning
            && self.renaming.is_none()
            && self.no_dialog_up()
    }

    /// Logs a bound key the main window kept from the hot keys, and why (see
    /// `refusals_logged`).
    fn note_refused(&mut self, code: KeyCode, repeat: bool, why: &str) {
        const REFUSALS_LOGGED: u32 = 20;
        if repeat || self.refusals_logged >= REFUSALS_LOGGED {
            return;
        }
        if let Some(name) = keys::code_name(code)
            && self.key_bound(&name)
        {
            self.refusals_logged += 1;
            log_info(&format!("hot keys: {name} refused in the main window: {why}"));
        }
    }

    /// Edit mode on or off (the EDIT button, the menu, the shortcut). Step to next's
    /// mark and Edit mode's selection follow each other (D-77): into Edit mode the
    /// marked tile is selected when it is on the page shown; back to Show mode the
    /// selected tile is the next to play, when Step to next can play it.
    fn toggle_edit_mode(&mut self) {
        if self.edit_mode {
            if let Some(id) = self.selected {
                self.lock().step_set(id);
            }
        } else {
            let mark = {
                let c = self.lock();
                c.step_mark().filter(|id| {
                    c.project().cart_position(*id).is_some_and(|(p, _, _)| p == c.current_page())
                })
            };
            if let Some(id) = mark {
                self.selected = Some(id);
                self.cursor_empty = None;
            }
        }
        self.edit_mode = !self.edit_mode;
        self.lock().set_show_mode(!self.edit_mode);
    }

    /// Whether `name` is bound to a key trigger in the session (the hook's own list).
    fn key_bound(&self, name: &str) -> bool {
        self.key_gate.bound.load().is_some_and(|b| b.iter().any(|k| k == name))
    }

    /// A key that reached the Playout Log, a Speed Bar, Settings or Session Settings,
    /// for the hot keys, as Cart Setup's `setup_hotkey` does: the event to send on, if
    /// any. On Windows the hook takes a bound key first and the window never sees it
    /// (press, repeats or release), so nothing plays twice; this is for macOS, and for a
    /// key the hook left to the window. Without it such a key did nothing at all in these
    /// windows. Typing in a field and shortcuts with Ctrl/⌘, Alt or the Windows key stay
    /// with the window; releases always go on, so a hold-to-play cart never sticks.
    fn tool_key_event(
        &mut self,
        window: &str,
        code: KeyCode,
        pressed: bool,
        repeat: bool,
        typing: bool,
    ) -> Option<InputEvent> {
        let name = keys::code_name(code)?;
        if pressed {
            let learning = self.lock().learning().is_some();
            let shift = self.mods.shift_key();
            if typing
                || keys::command(self.mods)
                || self.mods.alt_key()
                || self.mods.super_key()
                || self.shortcuts.plain().contains(&(shift, code))
            {
                return None;
            }
            if !self.tools_live(learning) {
                if cfg!(windows) && !repeat && !self.gate_shut_logged && self.key_bound(&name) {
                    self.gate_shut_logged = true;
                    log_info(&format!(
                        "hot keys: {name} refused in the {window} window: keys cannot \
                         trigger now (started {}, loading {}, learning {learning}, \
                         renaming {}, dialog {}, closing Cart Setup {}, closing {}, \
                         quitting {})",
                        self.started,
                        self.core.session_loading(),
                        self.renaming.is_some(),
                        self.dialog.is_some(),
                        self.setup_asked(),
                        self.confirm_close,
                        self.confirm_quit
                    ));
                }
                return None;
            }
            // With the hook alive, a bound key rarely gets here on Windows: only when the
            // window's typing state reached the hook a moment late.
            if cfg!(windows) && !repeat && self.key_bound(&name) {
                hotkeys::WINDOW_PRESSES.fetch_add(1, Ordering::Relaxed);
            }
            if cfg!(windows) && !repeat && !self.hook_miss_logged && self.key_bound(&name) {
                self.hook_miss_logged = true;
                log_info(&format!(
                    "hot keys: {name} reached the {window} window instead of the keyboard \
                     hook (played from the window; the hook may be missing keys, or the \
                     window had just stopped typing)"
                ));
            }
        }
        Some(InputEvent::Key {
            code: name,
            modifiers: keys::modifier_names(self.mods),
            pressed,
            repeat,
        })
    }

    /// Tells the hot key thread which tool windows are open and which are typing.
    /// Kept in a fixed order, so a slot changes only when a window opens or closes.
    fn publish_tools(&self) {
        let flag = |typing: bool| if typing { hotkeys::TYPING } else { 0 };
        let mut list = Vec::new();
        if let Some(s) = &self.setup {
            let typing = s.win.invoke_typing();
            list.push((window::hwnd(s.win.window()), hotkeys::CART_SETUP | flag(typing)));
        }
        if let Some(s) = &self.settings {
            let typing = s.win.global::<TextCommand>().get_typing();
            list.push((window::hwnd(s.win.window()), flag(typing)));
        }
        if let Some(l) = &self.playout_log {
            list.push((window::hwnd(l.win.window()), 0));
        }
        for b in &self.speed_bars {
            list.push((window::hwnd(b.win.window()), 0));
        }
        self.key_gate.set_tools(&list);
    }

    /// Everything the window shows, from a snapshot. Models are only touched where
    /// something changed, so Slint redraws only that.
    fn show(&mut self, ui: &MainWindow, snap: &Snapshot) {
        let began = Instant::now();
        let mut page_changed = false;
        // A selection that no longer exists (cart cleared, session changed) goes.
        if self
            .selected
            .is_some_and(|id| snap.project.cart(id).is_none())
        {
            self.selected = None;
        }
        if self.page_shown != snap.page {
            page_changed = true;
            self.page_shown = snap.page;
            self.cursor_empty = None;
            if self.renaming.take().is_some() {
                self.not_typing();
            }
        }
        // The page being named has gone or moved: the field, which is in its old place, goes.
        if self.renaming.is_some_and(|(tab, at)| self.page_now(at) != Some(tab)) {
            self.renaming = None;
            self.not_typing();
        }
        let title = self.core.window_title(snap);
        if title != self.last_title {
            ui.set_window_title(title.as_str().into());
            self.last_title = title;
        }

        // One busy popover for everything Bubble is doing (opening, copying,
        // importing, converting, loading audio); the tiles only get quiet cues.
        let rows = self.busy_rows(snap);
        let copying = self.core.job.as_ref().and_then(|j| j.cell);

        // Cart wall.
        let built = Instant::now();
        // How finely a playing cart's progress is passed on: only as finely as it is
        // drawn, so a tile is redrawn only when its bar or dial visibly moves; with the
        // countdown only, just when its time changes, once a second (B-070).
        let steps = match self.core.prefs.tile_progress {
            // The bar: one step per device pixel of its width.
            0 => (ui.invoke_cell_w() * ui.window().scale_factor()).round().max(1.0) as u32,
            // The dial: 3° at a time. It is the figures' height across, so its edge is
            // some 60 device pixels round: still under a pixel a step.
            1 => 120,
            _ => 0,
        };
        self.progress_steps = steps;
        let view = model::page_view(
            &self.core,
            snap,
            &Selection {
                cart: self.selected,
                empty: self.cursor_empty,
                copying,
            },
            steps,
        );
        let built_done = Instant::now();
        // For the page change timing: how many labels the new page has, and how many
        // are long (those may be measured at several sizes by tile.slint).
        let label_counts = page_changed.then(|| {
            let labelled = view.tiles.iter().filter(|t| !t.label.is_empty()).count();
            let long = view
                .tiles
                .iter()
                .filter(|t| t.label.chars().count() >= 20 || t.label.contains('\n'))
                .count();
            (view.tiles.len(), labelled, long)
        });
        ui.set_rows(view.rows as i32);
        ui.set_cols(view.cols as i32);
        self.ids = view.ids;
        sync(&self.tiles, view.tiles);
        sync(&self.lives, view.lives);
        let synced = Instant::now();
        let style = model::label_style(&snap.project.settings.display);
        if ui.get_label_style() != style {
            ui.set_label_style(style);
        }
        ui.set_edit_mode(self.edit_mode);
        // No session yet (a first launch): the mark with New Session and Open.
        let drop = if self.drag_hover && self.takes_drops() {
            window::pointer_in_window(ui).map_or(-1, |at| drop_cell(ui, at))
        } else {
            -1
        };
        ui.set_drop_index(drop);

        // Bottom bar.
        sync(&self.pages, model::page_tabs(snap));
        ui.set_can_add_page(snap.project.pages.len() < bubble_project::validate::MAX_PAGES);
        ui.set_current_page(snap.page as i32);
        ui.set_renaming(self.renaming.map_or(-1, |(tab, _)| tab as i32));
        ui.set_bar_height(bar_height(self.prefs.bar_size));
        if ui.get_bar_size() != self.prefs.bar_size.min(2) as i32 {
            ui.set_bar_size(self.prefs.bar_size.min(2) as i32);
        }
        ui.set_bar_top(self.prefs.bar_top);
        ui.set_tile_progress(i32::from(self.prefs.tile_progress.min(2)));
        let scale = ui.window().scale_factor();
        if ui.get_scale() != scale {
            ui.set_scale(scale);
        }
        sync(&self.busy, rows);

        self.show_quick_edit(ui, snap);
        self.show_dialog(ui, snap);
        // After the questions: a problem held for a quiet moment may have come up just now.
        self.show_alerts(ui, snap);
        self.show_setup(ui, snap);
        // After the questions and Tile setup: a Mac's menus go off with what has just opened.
        self.show_menus(ui, snap);
        // Cart Setup needs OK or Cancel before anything else in the main window. Again
        // each time: a closed message box turns its owner back on.
        self.setup_guard = self.setup_guard.filter(|t| Instant::now() < *t);
        // Settings likewise (D-74): it cannot go behind the main window.
        let blocked = self.setup.is_some() || self.setup_guard.is_some() || self.settings.is_some();
        if ui.get_blocked() != blocked {
            ui.set_blocked(blocked);
            // Never left with the main window off once Settings is gone, however it went.
            if self.settings.is_none() && self.setup.is_none() {
                window::set_enabled(ui.window(), true);
            }
        }
        if (self.setup.is_some() || self.settings.is_some()) && !self.alerts.is_open() {
            window::set_enabled(ui.window(), false);
        }
        let edited = self.setup.as_ref().map(|s| s.id).or(self.quick_edit);
        let ring = edited
            .and_then(|id| self.ids.iter().position(|c| *c == Some(id)))
            .map_or(-1, |i| i as i32);
        if ui.get_ring_cell() != ring {
            ui.set_ring_cell(ring);
        }
        if let Some(s) = &mut self.settings {
            settings::share_theme!(ui, s.win);
            s.show(&self.core, snap);
        }
        // Step to next as the controller has it: usable, Learn waiting, Learn refused.
        let step = self.session_settings.is_some().then(|| {
            let mut c = self.lock();
            (c.step_valid(), c.step_learning(), c.take_step_refused())
        });
        if let Some(s) = &mut self.session_settings {
            settings::share_theme!(ui, s.win);
            if let Some((valid, learning, refused)) = step {
                s.show_step(&snap.project.settings.step_to_next, valid, learning, refused);
            }
            // Move tiles never offers a letter not set up, in use or in Settings' draft.
            let mut outputs = self.core.prefs.effective_outputs();
            if let Some(st) = &self.settings {
                st.mark_unset(&mut outputs);
            }
            s.set_outputs(outputs);
            s.set_converting(
                self.core
                    .job
                    .as_ref()
                    .filter(|j| j.label.starts_with("Converting"))
                    .map(|j| match progress_text(&j.control) {
                        Some(p) => format!("{} ({p})", j.label.trim_end_matches('…')),
                        None => j.label.clone(),
                    })
                    .unwrap_or_default(),
            );
            let (text, can) = unused_text(self.core.cleanup.state.as_ref());
            s.set_unused(&text, can);
            s.show(snap);
        }
        if let Some(l) = &mut self.playout_log {
            settings::share_theme!(ui, l.win);
            l.show(&self.core, snap);
        }
        // A Speed Bar whose cart has gone closes.
        self.speed_bars.retain_mut(|b| {
            settings::share_theme!(ui, b.win);
            let keep = b.show(snap);
            if !keep {
                let _ = b.win.hide();
            }
            keep
        });
        if let Some((tiles, labelled, long)) = label_counts {
            page_change_shown(PageTiming {
                input: if self.last_input <= began && began - self.last_input < Duration::from_millis(250) {
                    self.last_input
                } else {
                    began
                },
                began,
                build: built_done - built,
                sync: synced - built_done,
                rust_done: Instant::now(),
                before: None,
                tiles,
                labelled,
                long,
            });
        }
    }

    /// What the busy popover lists: the running job or the session being opened, then
    /// audio still loading (with a count).
    /// A test aid: with `BUBBLE_SNAPSHOT=file.bmp`, once start-up is over a window is
    /// saved as a picture there and Bubble quits (a check of the layout without a
    /// screen). `BUBBLE_SNAPSHOT_SCENE=quickedit` or `cartsetup` first opens that for
    /// the first cart on the page (`quickedit-last`: for the last); `settings:N` or `session:N` opens Settings
    /// at page N.
    fn snapshot_and_quit(&mut self) {
        let Some(path) = std::env::var_os("BUBBLE_SNAPSHOT") else {
            return;
        };
        let scene = std::env::var("BUBBLE_SNAPSHOT_SCENE").unwrap_or_default();
        let me = self.me.clone();
        // Once the session's carts are shown: open the scene, then give it a moment.
        let wait = std::env::var("BUBBLE_SNAPSHOT_WAIT")
            .ok()
            .and_then(|w| w.parse().ok())
            .unwrap_or(500);
        slint::Timer::single_shot(Duration::from_millis(wait), move || {
            let Some(app) = me.upgrade() else { return };
            if let Ok(mut a) = app.try_borrow_mut() {
                let mut carts = a
                    .ids
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| id.map(|id| (i as i32, id)));
                let first = if scene == "quickedit-last" {
                    carts.next_back()
                } else {
                    carts.next()
                };
                if let Some((idx, id)) = first {
                    match scene.as_str() {
                        "quickedit" | "quickedit-last" => {
                            a.edit_mode = true;
                            a.selected = Some(id);
                            a.open_quick_edit(id, idx);
                        }
                        "cartsetup" => a.open_setup(id),
                        // Closed and opened again: the kept window, used twice.
                        "cartsetup-again" => {
                            a.open_setup(id);
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(300), move || {
                                let Some(app) = me.upgrade() else { return };
                                act(&app, |a, i| a.close_setup(false, i));
                                slint::Timer::single_shot(Duration::from_millis(500), move || {
                                    act(&app, move |a, _| a.open_setup(id));
                                });
                            });
                        }
                        // `speedbar`, `speedbar:play` or `speedbar:pick-x1`: the first
                        // cart's Speed Bar (playing, or with a time chooser open).
                        _ if scene.starts_with("speedbar") => {
                            a.open_speed_bar(id);
                            let step = scene.split(':').nth(1).unwrap_or("").to_string();
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(10), move || {
                                if let Some(app) = me.upgrade() {
                                    act(&app, move |a, i| match step.as_str() {
                                        "play" => i.push(Intent::Trigger(id)),
                                        "" => {}
                                        other => {
                                            let snap = a.core.snapshot();
                                            if let Some(b) = a.speed_bars.first_mut() {
                                                b.action(other, &snap, i);
                                            }
                                        }
                                    });
                                }
                            });
                        }
                        // The Playout Log after the first cart has played, stopped and
                        // played again.
                        "log" => {
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(10), move || {
                                if let Some(app) = me.upgrade() {
                                    act(&app, move |_, i| {
                                        i.push(Intent::Trigger(id));
                                        i.push(Intent::KillCart(id));
                                        i.push(Intent::Trigger(id));
                                    });
                                    act(&app, |a, _| a.open_playout_log());
                                }
                            });
                        }
                        // Every cart playing (`play-all`), or the first N (`play-all:N`), the
                        // first selected in Edit mode.
                        _ if scene.starts_with("play-all") => {
                            a.edit_mode = true;
                            a.selected = Some(id);
                            let n = scene
                                .split(':')
                                .nth(1)
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(usize::MAX);
                            let all: Vec<Uuid> = a.ids.iter().flatten().copied().take(n).collect();
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(10), move || {
                                if let Some(app) = me.upgrade() {
                                    act(&app, move |_, i| {
                                        i.extend(all.into_iter().map(Intent::Trigger))
                                    });
                                }
                            });
                        }
                        // The first cart playing.
                        "play" => {
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(10), move || {
                                if let Some(app) = me.upgrade() {
                                    act(&app, move |_, i| i.push(Intent::Trigger(id)));
                                }
                            });
                        }
                        // `cartsetup:a,b`: Cart Setup, then its buttons a and b
                        // ("menu" opens Main's options).
                        _ if scene.starts_with("cartsetup:") => {
                            a.open_setup(id);
                            let steps: Vec<String> =
                                scene[10..].split(',').map(str::to_string).collect();
                            let me = me.clone();
                            slint::Timer::single_shot(Duration::from_millis(300), move || {
                                let Some(app) = me.upgrade() else { return };
                                let Some(win) =
                                    app.borrow().setup.as_ref().map(|s| s.win.clone_strong())
                                else {
                                    return;
                                };
                                for step in steps {
                                    if step == "menu" {
                                        // Under Main's chip, as near as the layout allows.
                                        let w = win
                                            .window()
                                            .size()
                                            .to_logical(win.window().scale_factor());
                                        let y = 16.0
                                            + 32.0
                                            + 12.0
                                            + 24.0
                                            + win.get_wave_height()
                                            + 12.0
                                            + 32.0;
                                        win.invoke_open_main_menu(w.width / 2.0 - 25.0, y);
                                    } else {
                                        win.invoke_action(step.into());
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                }
                // `session:N` or `session:N:action:row` (a button in that section).
                let section = |p: &str| {
                    scene
                        .strip_prefix(p)
                        .and_then(|n| n.split(':').next())
                        .and_then(|n| n.parse().ok())
                };
                if let Some(n) = section("settings:") {
                    a.open_settings(Some(n));
                } else if let Some(n) = section("session:") {
                    a.open_settings(Some(n));
                    let parts: Vec<&str> = scene.split(':').collect();
                    if let [_, _, what, row] = parts[..]
                        && let Some(s) = &a.session_settings
                    {
                        s.win.invoke_s_action(what.into(), row.parse().unwrap_or(0));
                    }
                }
                a.tick();
            }
            let me = me.clone();
            // `BUBBLE_SNAPSHOT_SETTLE` (ms) holds the scene longer, e.g. for screenshots.
            let settle = std::env::var("BUBBLE_SNAPSHOT_SETTLE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(if scene == "cartsetup-again" {
                    1800
                } else {
                    900
                });
            slint::Timer::single_shot(Duration::from_millis(settle), move || {
                let Some(app) = me.upgrade() else { return };
                if let Ok(a) = app.try_borrow() {
                    match (&a.setup, a.ui.upgrade()) {
                        (Some(s), _) if scene.starts_with("cartsetup") => {
                            save_bmp(s.win.window(), &path)
                        }
                        _ if scene == "log" && a.playout_log.is_some() => {
                            save_bmp(a.playout_log.as_ref().unwrap().win.window(), &path)
                        }
                        _ if scene.starts_with("speedbar") && !a.speed_bars.is_empty() => {
                            save_bmp(a.speed_bars[0].win.window(), &path)
                        }
                        _ if scene.starts_with("settings:") && a.settings.is_some() => {
                            save_bmp(a.settings.as_ref().unwrap().win.window(), &path)
                        }
                        _ if scene.starts_with("session:") && a.session_settings.is_some() => {
                            save_bmp(a.session_settings.as_ref().unwrap().win.window(), &path)
                        }
                        (_, Some(ui)) => save_bmp(ui.window(), &path),
                        _ => {}
                    }
                }
                let _ = slint::quit_event_loop();
            });
        });
    }

    /// Notes when start-up is over.
    fn startup(&mut self, snap: &Snapshot) {
        if self.startup_over {
            return;
        }
        let loading = snap.pending > 0
            && self
                .started_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        if self.started
            && !self.core.audio_opening()
            && self.core.opening.is_none()
            && self.core.open_at_start.is_none()
            && !loading
        {
            self.startup_over = true;
            log_info("start-up over: the session is shown");
            self.snapshot_and_quit();
            self.audit_start();
        }
    }

    /// The loading dialog's contents.
    fn load_info(&mut self, snap: &Snapshot) -> LoadInfo {
        // The test aid's picture of it.
        if std::env::var("BUBBLE_SNAPSHOT_SCENE").is_ok_and(|s| s == "loading") {
            return LoadInfo {
                modal: true,
                shown: true,
                title: "Loading audio…".into(),
                detail: "35 of 136 files".into(),
                file: "Rizzle Kicks - Always Late - RizzleKicksVEVO.wav".into(),
                progress: 35.0 / 136.0,
                done: 35,
                total: 136,
                can_cancel: true,
                ..Default::default()
            };
        }
        // Reload All Audio: the same dialog until every file is back.
        if let Some((most, since)) = self.reloading {
            // Done, or nothing ever pending (all loaded before this saw it).
            if snap.pending == 0 && (most > 0 || since.elapsed() > Duration::from_secs(2)) {
                self.reloading = None;
            } else {
                self.reloading = Some((most.max(snap.pending), since));
            }
        }
        let reloading = self
            .reloading
            .map(|(most, _)| most)
            .filter(|_| snap.pending > 0);
        let modal = !self.started || self.core.session_loading() || reloading.is_some();
        if !modal {
            self.load_since = None;
            return LoadInfo::default();
        }
        let since = *self.load_since.get_or_insert_with(Instant::now);
        let file_name = |p: &std::path::Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        };
        let mut info = LoadInfo {
            modal: true,
            shown: since.elapsed() >= LOAD_SHOWN_AFTER,
            progress: -1.0,
            touch: LAST_PRESS.get().is_some_and(|(_, by)| by == "touch"),
            cancelling: self.core.reverting,
            can_cancel: self.started,
            ..Default::default()
        };
        if let Some(j) = self.core.job.as_ref().filter(|j| j.control.in_bytes) {
            info.title = "Importing…".into();
            info.detail = progress_text(&j.control).unwrap_or_default().into();
            let (done, total) = j.control.progress();
            if total > 0 {
                info.progress = done as f32 / total as f32;
            }
            info.file = j
                .control
                .import
                .current
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .into();
            if j.control.cancelled() {
                info.cancelling = true;
            }
        } else if let Some((p, _, _)) = &self.core.opening {
            info.title = "Opening session…".into();
            info.file = file_name(p).into();
        } else if !self.started {
            info.title = "Starting BubbleWorks…".into();
        } else if let Some(most) = reloading {
            let total = most.max(snap.pending).max(1);
            let done = total - snap.pending.min(total);
            info.title = "Reloading audio…".into();
            info.detail = format!("{done} of {total} files").into();
            info.progress = done as f32 / total as f32;
            info.done = done as i32;
            info.total = total as i32;
            // Nothing to go back to: the files simply load again.
            info.can_cancel = false;
            info.file = self
                .lock()
                .last_loaded_file()
                .map(|p| file_name(&p))
                .unwrap_or_default()
                .into();
        } else {
            let total = self.core.loading_total.max(snap.pending).max(1);
            let done = total - snap.pending.min(total);
            info.title = "Loading audio…".into();
            info.detail = format!("{done} of {total} files").into();
            info.progress = done as f32 / total as f32;
            info.done = done as i32;
            info.total = total as i32;
            info.file = self
                .lock()
                .last_loaded_file()
                .map(|p| file_name(&p))
                .unwrap_or_default()
                .into();
        }
        info
    }

    fn busy_rows(&mut self, snap: &Snapshot) -> Vec<BusyRow> {
        // Keeps the core's "n of total" count going.
        let _ = self.core.busy(snap);
        let mut rows = Vec::new();
        // Until a session is there to show, the wall stays blank under the dialog.
        self.startup(snap);
        let blank =
            !self.started || self.core.opening.is_some() || self.core.open_at_start.is_some();
        let load = self.load_info(snap);
        if let Some(ui) = self.ui.upgrade() {
            if ui.get_starting() != blank {
                ui.set_starting(blank);
            }
            if ui.get_load() != load {
                if ui.get_load().modal && !load.modal {
                    watch_load_gone();
                }
                ui.set_load(load.clone());
            }
        }
        if let Some(j) = self.core.job.as_ref().filter(|j| !j.control.in_bytes) {
            let detail = j
                .cell
                .map(|(p, r, c)| format!("to cell {}", snap.project.cell_number(p, r, c)));
            rows.push(BusyRow {
                text: if j.control.cancelled() {
                    "Cancelling…".to_string()
                } else {
                    j.label.trim_end_matches('…').to_string()
                }
                .into(),
                detail: progress_text(&j.control)
                    .or(detail)
                    .unwrap_or_default()
                    .into(),
                progress: match j.control.progress() {
                    (_, 0) => -1.0,
                    (done, total) => done as f32 / total as f32,
                },
                can_cancel: !j.control.cancelled(),
            });
        }
        // A slow or network folder being looked at: said, so the wait is not a freeze.
        if let Some(label) = self.core.preparing_label() {
            rows.push(BusyRow {
                text: label.into(),
                detail: Default::default(),
                progress: -1.0,
                can_cancel: false,
            });
        }
        if snap.pending > 0 && !load.modal {
            let total = self.core.loading_total.max(snap.pending).max(1);
            let done = total - snap.pending.min(total);
            rows.push(BusyRow {
                text: "Loading audio…".into(),
                detail: format!("{done} of {total} files").into(),
                progress: done as f32 / total as f32,
                can_cancel: false,
            });
        }
        rows
    }

    fn selection(&self, snap: &Snapshot) -> Option<Uuid> {
        self.selected.filter(|id| snap.project.cart(*id).is_some())
    }

    fn show_menus(&mut self, ui: &MainWindow, snap: &Snapshot) {
        let mut model = bubble_core::menu::build(
            &self.core,
            snap,
            &MenuState {
                edit_mode: self.edit_mode,
                selected: self.selection(snap),
                paste_target: self.paste_target(snap),
            },
        );
        // The loading dialog blocks the menu bar too: it cannot cover it, being the system's.
        let off = !self.started || self.core.session_loading();
        self.menus_for = self.menus_for();
        let menus = self.menus_for;
        window::patch_app_menu(!off && menus == MenusFor::Main, !off && menus.item(&Cmd::Quit, true));
        if off || menus != MenusFor::Main {
            fn dim(items: &mut [bubble_core::menu::Item], on: &impl Fn(&Cmd, bool) -> bool) {
                for it in items {
                    match it {
                        bubble_core::menu::Item::Action { cmd, enabled, .. } => {
                            *enabled = on(cmd, *enabled);
                        }
                        bubble_core::menu::Item::Sub { items, .. } => dim(items, on),
                        _ => {}
                    }
                }
            }
            for top in &mut model.tops {
                dim(&mut top.items, &|cmd, enabled| !off && menus.item(cmd, enabled));
            }
        }
        let sig = model.signature();
        if sig == self.menu_sig {
            return;
        }
        // Items do not move or change their titles under the pointer in an open menu: a
        // click would go to what is in that row by then (a new backup moves them all).
        let layout = model.layout();
        if layout != self.menu_layout && window::menu_in_use() {
            let wake = self.core.repaint.clone();
            self.menu_wait.start(
                slint::TimerMode::SingleShot,
                window::MENU_SETTLES + Duration::from_millis(10),
                move || wake(),
            );
            return;
        }
        self.menu_layout = layout;
        self.menu_sig = sig;
        let built = menu::build(&model);
        self.menu_cmds = built.cmds;
        self.menu_keys = menu::mac_keys(&model, |cmd| edit_text(cmd).is_none_or(str::is_empty));
        self.shortcuts = menu::Shortcuts::new(&model);
        // A new model rebuilds the menus, so check marks start from the state again.
        ui.set_menus(ModelRc::new(VecModel::from(built.tops)));
    }

    // ---- the cart wall ----

    fn cell_pos(&self, idx: i32) -> Option<(usize, u16, u16)> {
        let ui = self.ui.upgrade()?;
        let cols = ui.get_cols().max(1);
        (idx >= 0 && (idx as usize) < self.ids.len())
            .then(|| (self.page_shown, (idx / cols) as u16, (idx % cols) as u16))
    }

    fn cart_at(&self, idx: i32) -> Option<Uuid> {
        usize::try_from(idx)
            .ok()
            .and_then(|i| self.ids.get(i).copied().flatten())
    }

    #[allow(clippy::too_many_arguments)]
    fn cell_down(
        &mut self,
        idx: i32,
        right: bool,
        touch: bool,
        shift: bool,
        alt: bool,
        ctrl: bool,
        intents: &mut Vec<Intent>,
    ) {
        // macOS: Control-click is a right-click.
        let right = right || (cfg!(target_os = "macos") && ctrl && !touch);
        match self.cart_at(idx) {
            Some(cart) if right => {
                if self.edit_mode {
                    self.selected = Some(cart);
                    self.cursor_empty = None;
                    self.open_quick_edit(cart, idx);
                } else {
                    intents.push(Intent::PointerDown(cart, MouseButton::Secondary));
                }
            }
            // Shift-drag moves and Option-drag copies (handled on release).
            Some(_) if shift || alt => {}
            Some(cart) => {
                // Trigger on press, not on release. In Edit mode a click always
                // plays and stops: the right button opens quick edit there.
                intents.push(if self.edit_mode {
                    Intent::EditPress(cart)
                } else {
                    Intent::PointerDown(cart, MouseButton::Primary)
                });
                self.pressed = Some(cart);
                self.selected = Some(cart);
                self.cursor_empty = None;
            }
            None if right => self.cell_secondary(idx),
            None => {
                if let Some(pos) = self.cell_pos(idx)
                    && self.edit_mode
                {
                    self.selected = None;
                    self.cursor_empty = Some(pos);
                }
            }
        }
    }

    /// Touch in Edit mode: a tap selects and plays on release.
    fn cell_tap(&mut self, idx: i32, intents: &mut Vec<Intent>) {
        match self.cart_at(idx) {
            Some(cart) => {
                intents.push(Intent::EditPress(cart));
                intents.push(Intent::PointerUp(cart));
                self.selected = Some(cart);
                self.cursor_empty = None;
            }
            None => {
                self.selected = None;
                self.cursor_empty = self.cell_pos(idx);
            }
        }
    }

    /// Right-click or press-and-hold in Edit mode: quick edit for a cart, the cell
    /// menu for an empty cell.
    fn cell_secondary(&mut self, idx: i32) {
        if !self.edit_mode {
            return;
        }
        match self.cart_at(idx) {
            Some(cart) => {
                self.selected = Some(cart);
                self.cursor_empty = None;
                self.open_quick_edit(cart, idx);
            }
            None => self.empty_cell_menu(idx),
        }
    }

    fn cell_drop(&mut self, from: i32, to: i32, copy: bool, intents: &mut Vec<Intent>) {
        if !self.edit_mode {
            return;
        }
        let (Some(a), Some(b)) = (self.cell_pos(from), self.cell_pos(to)) else {
            return;
        };
        if copy {
            if let Some(clip) = self.cart_at(from).and_then(|id| self.lock().copy_cart(id)) {
                intents.push(Intent::Paste(b.0, b.1, b.2, clip));
            }
        } else {
            intents.push(Intent::MoveCell(a, b));
        }
    }

    fn empty_cell_menu(&mut self, idx: i32) {
        let Some((page, r, c)) = self.cell_pos(idx) else {
            return;
        };
        let Some(at) = self.page_at(page) else { return };
        let groups: Vec<(Uuid, String)> = {
            let ctrl = self.lock();
            ctrl.project()
                .groups
                .iter()
                .enumerate()
                .map(|(i, g)| (g.id, g.display_name(i)))
                .collect()
        };
        use bubble_project::Control as K;
        let head = vec![
            (
                Popup::Assign(at, r, c),
                name("Assign Audio Files…", "Assign audio files…"),
                true,
            ),
            (
                Popup::PasteCart(at, r, c),
                name("Paste Tile", "Paste tile"),
                self.can_paste_tile(),
            ),
            (Popup::Separator, String::new(), false),
        ];
        let mut sub: Vec<PopupItem> = groups
            .into_iter()
            .map(|(id, label)| {
                let text = format!("Stop {label}");
                (Popup::Control(at, r, c, K::StopGroup, Some(id)), text, true)
            })
            .collect();
        if !sub.is_empty() {
            sub.push((Popup::Separator, String::new(), false));
        }
        sub.push((
            Popup::Control(at, r, c, K::StopPage, None),
            name("Stop Page", "Stop page"),
            true,
        ));
        sub.push((
            Popup::Control(at, r, c, K::StopAll, None),
            name("Stop All", "Stop all"),
            true,
        ));
        let Some(ui) = self.ui.upgrade() else { return };
        // At the pointer, or by touch where the finger is held.
        let (mut x, mut y) = (ui.get_press_x(), ui.get_press_y());
        let by_mouse = LAST_PRESS.get().is_none_or(|(_, by)| by == "mouse");
        if by_mouse && let Some((px, py)) = window::pointer_in_window(&ui) {
            if (px - x).abs() > 4.0 || (py - y).abs() > 4.0 {
                log_info(&format!(
                    "cell menu: pressed at {x:.0},{y:.0} but the pointer is at {px:.0},{py:.0}"
                ));
            }
            (x, y) = (px, py);
        }
        let sub_title = name("Add Control Button", "Add control button");
        self.show_popup(head, Some((sub_title, sub)), Vec::new(), x, y);
    }

    /// The page tab's menu: concise, one submenu (Grid Size), Delete set apart.
    fn page_menu(&mut self, page: usize, x: f32, y: f32) {
        // Show mode: no menu at all, since everything in it but Copy page and Stop page
        // changes the session (the bar's STOP PAGE covers stopping).
        if !self.edit_mode {
            return;
        }
        let Some(at) = self.page_at(page) else { return };
        let snap = self.core.snapshot();
        let Some(shown) = snap.project.pages.get(page) else { return };
        let edit = true;
        let multi = snap.project.pages.len() > 1;
        let (rows, cols) = (shown.rows, shown.cols);
        let mut sizes = bubble_core::menu::GRID_SIZES.to_vec();
        if !sizes.contains(&(rows, cols)) {
            sizes.push((rows, cols));
            sizes.sort();
        }
        let mut grid: Vec<PopupItem> = sizes
            .into_iter()
            .map(|(r, c)| {
                (
                    Popup::Grid(at, r, c, (r, c) == (rows, cols)),
                    bubble_core::menu::grid_label(r, c),
                    edit && bubble_core::menu::grid_fits(&snap, page, r, c),
                )
            })
            .collect();
        grid.extend([
            (Popup::Separator, String::new(), false),
            (Popup::PageSettings, name("Other…", "Other…"), edit),
        ]);
        // Rename and Grid Size nearest the tab, Delete farthest from it: the menu
        // opens away from the bar, so with the bar at the bottom the order is reversed
        // and Delete is never under the finger that opened it.
        let rename = (Popup::Rename(at), name("Rename…", "Rename…"), edit);
        let mut rest = vec![
            (Popup::Separator, String::new(), false),
            (Popup::CopyPage(at), name("Copy Page", "Copy page"), true),
            (
                Popup::PastePage(at),
                name("Paste Page (Replace)", "Paste page (replace)"),
                edit && self.page_clip.is_some(),
            ),
            (Popup::Separator, String::new(), false),
            (
                Popup::ClearPage(at),
                name("Clear Page", "Clear page"),
                edit && !shown.cells.is_empty(),
            ),
            (Popup::Separator, String::new(), false),
            (
                Popup::RemovePage(at),
                name("Delete Page…", "Delete page…"),
                edit && multi,
            ),
        ];
        let grid = Some((name("Grid Size", "Grid size"), grid));
        if self.prefs.bar_top {
            self.show_popup(vec![rename], grid, rest, x, y);
        } else {
            rest.reverse();
            self.show_popup(rest, grid, vec![rename], x, y);
        }
    }

    /// Shows a native context menu at (x, y): `head`, then an optional submenu, then
    /// `tail`.
    fn show_popup(
        &mut self,
        head: Vec<PopupItem>,
        sub: Option<(String, Vec<PopupItem>)>,
        tail: Vec<PopupItem>,
        x: f32,
        y: f32,
    ) {
        let Some(ui) = self.ui.upgrade() else { return };
        // A menu replaces quick edit.
        if self.quick_edit.is_some() {
            self.close_quick_edit();
        }
        self.popup.clear();
        let rows = |items: Vec<PopupItem>, all: &mut Vec<Popup>| {
            let rows: Vec<PopupRow> = items
                .into_iter()
                .map(|(p, text, enabled)| {
                    let separator = matches!(p, Popup::Separator);
                    let checked = matches!(p, Popup::Grid(.., true));
                    all.push(p);
                    PopupRow {
                        id: all.len() as i32 - 1,
                        text: if separator {
                            menu::SEPARATOR.into()
                        } else {
                            text.into()
                        },
                        enabled: enabled && !separator,
                        checked,
                    }
                })
                .collect();
            ModelRc::new(VecModel::from(rows))
        };
        let mut all = Vec::new();
        ui.set_popup_rows(rows(head, &mut all));
        let (title, sub) = sub.unwrap_or_default();
        ui.set_popup_sub_title(title.into());
        ui.set_popup_sub(rows(sub, &mut all));
        ui.set_popup_tail(rows(tail, &mut all));
        self.popup = all;
        self.open_popup(&ui, x, y);
    }

    /// A quick edit pop-up button's choices as a native menu below it, the current
    /// one checked.
    fn choice_menu(&mut self, field: &str, x: f32, y: f32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(cart) = self.qe_cart.clone() else { return };
        let snap = self.core.snapshot();
        let choices: Vec<(QePick, String, bool)> = match field {
            "output" => {
                let current = bubble_project::output_index(&cart.output).unwrap_or(0);
                let labels = self.core.output_labels(&cart.output).into_iter().enumerate();
                labels.map(|(i, l)| (QePick::Output(i), l, i == current)).collect()
            }
            "fade" => {
                let default = snap.project.settings.default_fade_out_ms;
                let (labels, values, current) = model::fade_choices(&cart, default);
                let all = labels.into_iter().zip(values).enumerate();
                all.map(|(i, (l, v))| (QePick::FadeOut(v), l, i == current)).collect()
            }
            _ => model::group_choices(&cart, &snap.project)
                .into_iter()
                .map(|(g, l)| (QePick::Group(g), l, g == cart.group))
                .collect(),
        };
        // A Stop Group button in a session without groups.
        if choices.is_empty() {
            return;
        }
        self.popup = choices.iter().map(|(pick, ..)| Popup::Choice(*pick)).collect();
        let rows: Vec<PopupRow> = choices
            .into_iter()
            .enumerate()
            .map(|(i, (pick, text, current))| PopupRow {
                id: i as i32,
                text: text.into(),
                // A letter not set up here is never chosen (owner, 2026-12-19); the
                // tile's own stays shown, ticked.
                enabled: current
                    || !matches!(pick, QePick::Output(o) if !self.core.output_set_up(o)),
                checked: current,
            })
            .collect();
        ui.set_popup_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_popup_sub_title("".into());
        ui.set_popup_sub(ModelRc::default());
        ui.set_popup_tail(ModelRc::default());
        self.open_popup(&ui, x, y);
    }

    fn open_popup(&self, ui: &MainWindow, x: f32, y: f32) {
        ui.set_popup_x(x);
        ui.set_popup_y(y);
        // The system menu takes the mouse until it closes, so the button that opened
        // it is never released in the window, and the next click would go to the tab
        // or cell that opened it. End that press first, then open the menu, both
        // outside this handler: the menu's tracking loop runs Slint's timers, which
        // must not happen inside one (a timer opened menus before; with a cart playing
        // that panicked); and a release sent from inside the press's own handler was
        // undone when that handler finished, which left the tab holding the mouse, so
        // the click that closed the menu dragged the tab there.
        let w = self.ui.clone();
        window::on_main(move || {
            let Some(ui) = w.upgrade() else { return };
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: slint::LogicalPosition::new(x, y),
                    button: slint::platform::PointerEventButton::Right,
                });
            let opened = Instant::now();
            // Forget the right-click that opened the menu.
            let _ = window::right_button_down();
            window::run_menu(x, y, || ui.invoke_open_popup());
            // The menu kept the mouse while it was open, so whatever Slint thinks is
            // pressed or held may be stale (with a mouse on Windows a tab could still
            // drag to the click that closed the menu). The pointer leaving and coming
            // back cancels every press and grab.
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
            if let Some((px, py)) = window::pointer_in_window(&ui) {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                        position: slint::LogicalPosition::new(px, py),
                    });
            }
            // Windows: a right-click on another cell or tab closed the menu, and Windows
            // kept that click from the window. Pass it on, so it opens the menu (or quick
            // edit) there. The menu waits until it closes, so a button still down is the
            // one that closed it (and not the press that opened it); so is one pressed
            // and let go meanwhile (a quick right-click).
            MENU_CLOSED.set(Some(Instant::now()));
            if window::right_button_down()
                && opened.elapsed() > Duration::from_millis(150)
                && let Some((x, y)) = window::pointer_in_window(&ui)
            {
                let size = ui.window().size().to_logical(ui.window().scale_factor());
                if x >= 0.0 && y >= 0.0 && x < size.width && y < size.height {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                            position: slint::LogicalPosition::new(x, y),
                            button: slint::platform::PointerEventButton::Right,
                        });
                    return;
                }
            }
            // The tap or click that closed the menu only closes it. A finger's tap
            // (and on some machines a click) still reaches the window after the menu
            // has gone, and selected or moved the tab, or played the cart, under it:
            // a shield over the window takes presses for a moment.
            ui.set_menu_shield(true);
            let w = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(350), move || {
                if let Some(ui) = w.upgrade() {
                    ui.set_menu_shield(false);
                }
            });
        });
    }

    fn popup_chosen(&mut self, idx: usize, intents: &mut Vec<Intent>) {
        let Some(p) = self.popup.get(idx).cloned() else {
            return;
        };
        match p {
            Popup::Separator => {}
            Popup::Grid(at, r, c, _) => {
                if self.page_now(at).is_some() {
                    intents.push(Intent::ResizePage(at.id, Some(r), Some(c)));
                }
            }
            Popup::PageSettings => {
                self.open_settings(Some(4));
            }
            Popup::Choice(pick) => {
                self.qe_choice(pick, intents);
                self.qe_refresh();
            }
            Popup::Assign(at, row, col) => {
                if self.page_now(at).is_some() {
                    self.files.request(Purpose::Assign { page: at, row, col, tile: None, many: true });
                }
            }
            Popup::PasteCart(at, r, c) => {
                if let Some(p) = self.page_now(at)
                    && let Some(clip) = self.paste_clip()
                {
                    intents.push(Intent::Paste(p, r, c, clip));
                }
            }
            Popup::Control(at, r, c, k, g) => {
                if let Some(p) = self.page_now(at) {
                    intents.push(Intent::CreateControl(p, r, c, k, g));
                }
            }
            Popup::Rename(at) => {
                if let Some(p) = self.page_now(at) {
                    self.start_rename(p);
                }
            }
            Popup::CopyPage(at) => {
                if let Some(p) = self.page_now(at) {
                    let clip = self.lock().copy_page(p);
                    self.page_clip = clip;
                }
            }
            Popup::PastePage(at) => {
                if let Some(p) = self.page_now(at)
                    && let Some(clip) = self.page_clip.clone()
                {
                    intents.push(Intent::PastePage(p, clip));
                }
            }
            Popup::ClearPage(at) => intents.extend(self.page_now(at).map(Intent::ClearPage)),
            Popup::RemovePage(at) => self.delete_page = self.page_now(at).map(|_| at),
        }
    }

    fn start_rename(&mut self, page: usize) {
        let name = self
            .lock()
            .project()
            .pages
            .get(page)
            .map(|p| p.name.clone());
        let at = self.page_at(page);
        if let (Some(name), Some(at), Some(ui)) = (name, at, self.ui.upgrade()) {
            ui.set_rename_text(name.into());
            self.renaming = Some((page, at));
        }
    }

    /// Moves the keyboard cursor one cell (wrapping across rows).
    fn move_cursor(&mut self, snap: &Snapshot, dr: i32, dc: i32) {
        let Some(page) = snap.project.pages.get(snap.page) else {
            return;
        };
        let at = self
            .selected
            .and_then(|id| snap.project.cart_position(id))
            .filter(|(p, _, _)| *p == snap.page)
            .or(self.cursor_empty.filter(|(p, _, _)| *p == snap.page));
        let (r, c) = match at {
            Some((_, r, c)) => step_cell(page.rows, page.cols, (r, c), dr, dc),
            None => (0, 0),
        };
        match page.cell(r, c) {
            Some(cell) => {
                self.selected = Some(cell.cart.id);
                self.cursor_empty = None;
            }
            None => {
                self.selected = None;
                self.cursor_empty = Some((snap.page, r, c));
            }
        }
    }

    /// Where Paste goes: the selected cart's cell, the cursor, or the first empty cell.
    fn paste_target(&self, snap: &Snapshot) -> Option<(usize, u16, u16)> {
        if let Some(pos) = self.selected.and_then(|id| snap.project.cart_position(id)) {
            return Some(pos);
        }
        if let Some(pos) = self.cursor_empty.filter(|(p, _, _)| *p == snap.page) {
            return Some(pos);
        }
        first_empty_cell(&snap.project, snap.page)
    }

    // ---- keyboard ----

    fn key(&mut self, code: KeyCode, pressed: bool, repeat: bool, intents: &mut Vec<Intent>) {
        let Some(ui) = self.ui.upgrade() else { return };
        // The loading dialog has the keyboard: Enter presses Cancel, and nothing else
        // gets through, Escape included (a release does, or a held cart would never let go).
        if self.core.session_loading() && pressed {
            self.note_refused(code, repeat, "a session is loading");
            if !repeat && matches!(code, KeyCode::Enter | KeyCode::NumpadEnter) {
                self.core.cancel_load();
            }
            return;
        }
        let learning = self.lock().learning().is_some();
        let typing = ui.global::<TextCommand>().get_typing() && !learning;
        let command = keys::command(self.mods);
        // Menu shortcuts (the macOS menu handles its own), never while typing.
        if pressed
            && !typing
            && !cfg!(target_os = "macos")
            && self.main_shortcut(code, repeat, intents)
        {
            return;
        }
        // Escape is an ordinary key, except that it cancels a page rename being typed
        // (a text edit), and then goes no further.
        if code == KeyCode::Escape && pressed && self.renaming.is_some() {
            self.renaming = None;
            self.not_typing();
            return;
        }
        // A text field keeps its key presses, Escape included. Releases always go on,
        // so a hold-to-play cart never sticks.
        if typing && pressed {
            self.note_refused(code, repeat, "a text field has the keyboard");
            return;
        }
        // It closes the list of alerts, unless it is a trigger: that goes first, as in the
        // Windows hook.
        if code == KeyCode::Escape
            && pressed
            && !learning
            && ui.get_alerts_open()
            && !self.key_bound("Escape")
        {
            ui.set_alerts_open(false);
            return;
        }
        // Edit mode: arrows move the cart cursor, Return opens quick edit. They are
        // not passed to triggers there.
        if self.edit_mode
            && self.quick_edit.is_none()
            && self.no_dialog_up()
            && !command
            && !typing
            && self.main_in_use()
        {
            let step = match code {
                KeyCode::ArrowLeft => Some((0, -1)),
                KeyCode::ArrowRight => Some((0, 1)),
                KeyCode::ArrowUp => Some((-1, 0)),
                KeyCode::ArrowDown => Some((1, 0)),
                _ => None,
            };
            if let Some((dr, dc)) = step {
                if pressed {
                    let snap = self.core.snapshot();
                    self.move_cursor(&snap, dr, dc);
                }
                return;
            }
            if matches!(code, KeyCode::Enter | KeyCode::NumpadEnter) && !learning {
                if pressed
                    && let Some(id) = self.selected
                    && let Some(idx) = self.ids.iter().position(|c| *c == Some(id))
                {
                    self.open_quick_edit(id, idx as i32);
                }
                return;
            }
        }
        // Outside Edit mode, with Step to next in use, the arrows move its border (D-77):
        // Left and Right back or on a tile, Up and Down a row.
        // An arrow that is a tile's or Step to next's own trigger plays instead, as the
        // Windows hook would have it; releases always go on.
        if !self.edit_mode
            && self.quick_edit.is_none()
            && self.no_dialog_up()
            && !command
            && pressed
            && !learning
            && self.main_in_use()
            && !keys::code_name(code).is_some_and(|n| self.key_bound(&n))
        {
            let moved = match code {
                KeyCode::ArrowLeft => self.lock().step_move(-1),
                KeyCode::ArrowRight => self.lock().step_move(1),
                KeyCode::ArrowUp => self.lock().step_move_row(false),
                KeyCode::ArrowDown => self.lock().step_move_row(true),
                _ => false,
            };
            if moved {
                return;
            }
        }
        // App shortcuts with ⌘/Ctrl belong to the menus.
        if command && keys::menu_key(code) {
            return;
        }
        let Some(name) = keys::code_name(code) else {
            return;
        };
        // With the hook alive, a bound key pressed while keys can trigger never reaches
        // the window on Windows: logged once a run, as a clue that the hook is missing keys.
        if cfg!(windows)
            && pressed
            && !repeat
            && !self.hook_miss_logged
            && self.key_gate.live.load(Ordering::Relaxed)
            && !command
            && !self.mods.alt_key()
            && !self.mods.super_key()
            && self.key_bound(&name)
        {
            self.hook_miss_logged = true;
            log_info(&format!(
                "hot keys: {name} reached the main window instead of the keyboard hook \
                 (played from the window)"
            ));
        }
        if cfg!(windows)
            && pressed
            && !repeat
            && self.key_gate.live.load(Ordering::Relaxed)
            && !command
            && !self.mods.alt_key()
            && !self.mods.super_key()
            && self.key_bound(&name)
        {
            hotkeys::WINDOW_PRESSES.fetch_add(1, Ordering::Relaxed);
        }
        intents.push(Intent::Input(InputEvent::Key {
            code: name,
            modifiers: keys::modifier_names(self.mods),
            pressed,
            repeat,
        }));
    }

    /// A menu shortcut pressed in the main window, or in Tile setup while Learn waits for a
    /// key there, on Windows. Whether it is one: it goes no further then.
    fn main_shortcut(&mut self, code: KeyCode, repeat: bool, intents: &mut Vec<Intent>) -> bool {
        let Some(cmd) = self.shortcuts.find(code, self.mods) else { return false };
        if self.mods.is_empty() {
            self.note_refused(code, repeat, "it is also a menu shortcut");
        }
        if repeat {
            return true;
        }
        // Under Tile setup the main window is off and its menus with it: Ctrl+W closes Tile
        // setup, and Stop All Now stops.
        if self.setup.is_none() || cmd == Cmd::StopAllNow {
            self.command(cmd, intents);
        } else if cmd == Cmd::CloseSession {
            self.close_window_in_front(intents);
        }
        true
    }

    // ---- menu commands ----

    /// Shows an appearance (not saved): the interface, and the parts Windows or macOS
    /// draws (every title bar, the menu bar, the menus). The audit and the soak switch
    /// through here too, so they see what Settings does (B-122).
    fn show_appearance(&self, a: Appearance) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<Theme>().set_appearance(appearance_index(a));
            window::set_title_bar_theme(&ui, a);
            if let Some(dark) = window::system_dark(&ui).filter(|_| a == Appearance::System) {
                ui.global::<Theme>().set_system_dark(dark);
            }
        }
    }

    /// What the Mac's menus are for now (see [`MenusFor`]). Always the main window elsewhere:
    /// Windows turns that off, and its menus with it.
    fn menus_for(&self) -> MenusFor {
        if !cfg!(target_os = "macos") {
            return MenusFor::Main;
        }
        if self.save_open || self.core.files.in_progress() {
            return MenusFor::Panel;
        }
        // One that could not be shown is not on screen.
        if self.alerts.is_open() && !self.alerts.waiting() {
            return MenusFor::Question;
        }
        let beside = self.system_window_in_front();
        if self.setup.is_none() && self.settings.is_none() {
            return if beside { MenusFor::Beside } else { MenusFor::Main };
        }
        if beside {
            return MenusFor::Panel;
        }
        MenusFor::Tool { typing: self.typing_in_tool() }
    }

    /// Whether a field in Tile setup or Settings has the keyboard.
    fn typing_in_tool(&self) -> bool {
        self.setup.as_ref().is_some_and(|s| window::is_key(s.win.window()) && s.win.invoke_typing())
            || self.settings.as_ref().is_some_and(|s| {
                window::is_key(s.win.window()) && s.win.global::<TextCommand>().get_typing()
            })
    }

    /// Where a key pressed with ⌘ goes on a Mac, asked before the menu bar has it. With a
    /// question or a panel of the system's in front, Bubble's shortcuts are that window's:
    /// ⌘. is its Cancel. But for the editing ones, which the bar passes on (`menu_command`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn menu_key_goes(&self, key: MenuKey) -> KeyGoes {
        if self.colours_key(key) || self.front_key(key) || self.log_key(key) {
            KeyGoes::Taken
        } else if self.own_window_in_front() {
            match key {
                // Nothing in the main window: there is nothing to cancel.
                window::PERIOD => KeyGoes::Taken,
                // Not from a field typed in, as on Windows.
                window::STOP_ALL_NOW if self.typing_in_main() => KeyGoes::ToWindow,
                _ => KeyGoes::On,
            }
        } else if key == window::PERIOD {
            KeyGoes::Cancel
        } else if self.menu_keys.contains(&key) && self.menus_for() != MenusFor::Main {
            KeyGoes::ToWindow
        } else {
            KeyGoes::On
        }
    }

    /// Whether a field in the main window has the keyboard, and Learn does not.
    fn typing_in_main(&self) -> bool {
        self.ui.upgrade().is_some_and(|ui| {
            window::is_key(ui.window()) && ui.global::<TextCommand>().get_typing()
        }) && self.lock().learning().is_none()
    }

    /// ⌘W, ⌘. and Escape with the Colours panel in front are for that panel.
    fn colours_key(&self, key: MenuKey) -> bool {
        matches!(key, (false, 'w') | window::PERIOD | window::ESCAPE) && self.picker.in_front()
    }

    /// Does what a key `menu_key_goes` took is for.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn take_key(&mut self, key: MenuKey, intents: &mut Vec<Intent>) {
        if self.colours_key(key) {
            // ⌘. and Escape put the colour back, as Cancel in Windows' Colour box, but never another
            // tile's; ⌘W keeps it, as the panel's close button.
            let same = self.picker_setup || self.picker_cart == self.quick_edit;
            self.picker.dismiss(key != (false, 'w') && same);
            if let Some(s) = self.setup.as_ref().filter(|_| self.picker_setup) {
                window::focus(s.win.window());
            } else if let Some(ui) = self.ui.upgrade() {
                window::focus(ui.window());
            }
        } else if self.log_key(key) {
            if let Some(l) = self.playout_log.as_ref().filter(|_| key == window::COPY) {
                l.copy();
            }
        } else if self.front_key(key) && !self.core.session_loading() {
            let setup = self.setup.as_ref().is_some_and(|s| window::is_key(s.win.window()));
            if setup && key == window::PERIOD {
                // Its Cancel, which never asks.
                self.close_setup(false, intents);
            } else {
                self.close_window_in_front(intents);
            }
        }
    }

    /// ⌘C in the Playout Log copies the chosen rows, whatever else is open, as Ctrl+C does on
    /// Windows. The menu bar would have it copy the tile chosen in the main window. Cut, Paste
    /// and Duplicate do nothing there: that tile is not what is looked at.
    fn log_key(&self, key: MenuKey) -> bool {
        matches!(key, window::COPY | (false, 'x' | 'd') | (_, 'v')) && self.log_in_front()
    }

    fn log_in_front(&self) -> bool {
        self.playout_log.as_ref().is_some_and(|l| window::is_key(l.win.window()))
    }

    /// Whether ⌘W or ⌘. is for the window of Bubble's in front, other than the main one. ⌘W is
    /// the menu bar's to pass on (`command`) unless Tile setup or Settings has turned that off.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn front_key(&self, key: MenuKey) -> bool {
        let main = self.ui.upgrade().is_some_and(|ui| window::is_key(ui.window()));
        let asked = match key {
            window::PERIOD => true,
            (false, 'w') => self.setup.is_some() || self.settings.is_some(),
            _ => false,
        };
        asked && !main && self.own_window_in_front()
    }

    /// The main window has come to the front on a Mac: with Tile setup or Settings open the
    /// keyboard goes back there, as Windows leaves it.
    fn keep_tool_in_front(&self) {
        if !matches!(self.menus_for(), MenusFor::Tool { .. }) {
            return;
        }
        if let Some(s) = &self.setup {
            window::focus(s.win.window());
        } else if let Some(s) = &self.settings {
            window::focus(s.win.window());
        }
    }

    /// Whether the window with the keyboard is one of Bubble's own, not the system's.
    fn own_window_in_front(&self) -> bool {
        self.ui.upgrade().is_some_and(|ui| window::is_key(ui.window()))
            || self.setup.as_ref().is_some_and(|s| window::is_key(s.win.window()))
            || self.settings.as_ref().is_some_and(|s| window::is_key(s.win.window()))
            || self.playout_log.as_ref().is_some_and(|l| window::is_key(l.win.window()))
            || self.speed_bars.iter().any(|b| window::is_key(b.win.window()))
    }

    /// Whether the window with the keyboard is the system's: a panel, a sheet of one, or any
    /// other that is not Bubble's. The keys are that window's then, never the show's.
    fn system_window_in_front(&self) -> bool {
        !self.own_window_in_front() && (window::a_window_is_key() || window::panel_open())
    }

    /// Whether the main window may be worked in. On a Mac it can be clicked to the front
    /// under a tool window; Windows turns it off, and is always answered yes.
    fn main_in_use(&self) -> bool {
        matches!(self.menus_for(), MenusFor::Main | MenusFor::Beside)
    }

    /// Whether files may be dropped on the main window. Under the Start box they may: there is
    /// no session to change, and one dropped takes the box down.
    fn takes_drops(&self) -> bool {
        self.main_in_use()
            || (self.menus_for() == MenusFor::Question && self.alert_for == Some(Dialog::Start))
    }

    /// A command from the menu bar. On a Mac the bar may still show what was on a moment ago.
    fn menu_command(&mut self, cmd: Cmd, intents: &mut Vec<Intent>) {
        let menus = self.menus_for();
        if !menus.item(&cmd, true) {
            return;
        }
        if let Some(what) = edit_text(&cmd).filter(|t| !t.is_empty())
            && matches!(menus, MenusFor::Panel | MenusFor::Beside)
        {
            if !self.own_window_in_front() {
                window::edit_in_panel(what);
                return;
            }
            // Settings can be typed in beside a panel, but nothing goes to the main window.
            if menus == MenusFor::Panel && !self.typing_in_tool() {
                return;
            }
        }
        self.command(cmd, intents);
    }

    /// A menu shortcut pressed in the Playout Log or a Speed Bar on Windows. With Tile setup,
    /// Settings or a question open the main window is off and its menus with it, so only Ctrl+W
    /// goes on, for the window in front (and Stop All Now under a question).
    fn tool_shortcut(&mut self, code: KeyCode) {
        let Some(cmd) = self.shortcuts.find(code, self.mods) else { return };
        // From the log, none that is for the tile chosen in the main window (see `log_key`).
        let edits_tile = edit_text(&cmd).is_some() && !matches!(cmd, Cmd::Undo | Cmd::Redo);
        if edits_tile && self.log_in_front() {
            return;
        }
        let mut intents = Vec::new();
        let tool = self.setup.is_some() || self.settings.is_some();
        if !tool && (self.no_dialog_up() || cmd == Cmd::StopAllNow) {
            self.last_input = Instant::now();
            self.command(cmd, &mut intents);
        } else if cmd == Cmd::CloseSession {
            self.last_input = Instant::now();
            self.close_window_in_front(&mut intents);
        } else {
            return;
        }
        self.apply_intents(intents);
        self.tick();
    }

    /// Closes the window in front as its close button does (Tile setup, Settings, the Playout
    /// Log or a Speed Bar). False with none of them in front.
    fn close_window_in_front(&mut self, intents: &mut Vec<Intent>) -> bool {
        if self.setup.as_ref().is_some_and(|s| window::is_key(s.win.window())) {
            self.close_setup_asking(intents);
            return true;
        }
        if let Some(s) = self
            .settings
            .as_ref()
            .filter(|s| window::is_key(s.win.window()))
        {
            let _ = s.win.hide();
            self.close_tool(false);
            return true;
        }
        if let Some(s) = self
            .session_settings
            .as_ref()
            .filter(|s| window::is_key(s.win.window()))
        {
            let _ = s.win.hide();
            self.close_tool(true);
            return true;
        }
        // The Playout Log and a Speed Bar pass the menu's shortcuts on (see
        // `tool_keys`): Ctrl+W there closes that window, never the session.
        if self
            .playout_log
            .as_ref()
            .is_some_and(|l| window::is_key(l.win.window()))
        {
            self.close_playout_log();
            return true;
        }
        if let Some(i) = self
            .speed_bars
            .iter()
            .position(|b| window::is_key(b.win.window()))
        {
            let b = self.speed_bars.remove(i);
            let _ = b.win.hide();
            return true;
        }
        false
    }

    fn command(&mut self, cmd: Cmd, intents: &mut Vec<Intent>) {
        if self.core.session_loading() {
            return;
        }
        // ⌘W / Ctrl+W closes the tool window in front rather than the session.
        if cmd == Cmd::CloseSession && self.close_window_in_front(intents) {
            return;
        }
        let snap = self.core.snapshot();
        if bubble_core::menu::apply_common(&mut self.core, &cmd, &snap, intents) {
            return;
        }
        // While typing, the edit commands act on the text field of the window that has
        // the keyboard: Settings, Session Settings or Cart Setup.
        if let Some(t) = edit_text(&cmd) {
            let tool = |w: &slint::Window, typing: bool| window::is_key(w) && typing;
            if let Some(s) = self
                .settings
                .as_ref()
                .filter(|s| tool(s.win.window(), s.win.global::<TextCommand>().get_typing()))
            {
                if !t.is_empty() {
                    s.win.invoke_text_command(t.into());
                }
                return;
            }
            if let Some(s) = self
                .session_settings
                .as_ref()
                .filter(|s| tool(s.win.window(), s.win.global::<TextCommand>().get_typing()))
            {
                if !t.is_empty() {
                    s.win.invoke_text_command(t.into());
                }
                return;
            }
        }
        let setup_typing = self.setup.as_ref().filter(|s| {
            window::is_key(s.win.window()) && s.win.invoke_typing()
        });
        if let Some(s) = setup_typing {
            let text = match cmd {
                Cmd::Cut => Some("cut"),
                Cmd::Copy => Some("copy"),
                Cmd::Paste => Some("paste"),
                Cmd::Undo => Some("undo"),
                Cmd::Redo => Some("redo"),
                Cmd::PasteAttributes(_) | Cmd::DuplicateCart | Cmd::ClearCart => Some(""),
                _ => None,
            };
            if let Some(t) = text {
                if !t.is_empty() {
                    s.win.invoke_text_command(t.into());
                }
                return;
            }
        }
        let typing = self
            .ui
            .upgrade()
            .is_some_and(|ui| ui.global::<TextCommand>().get_typing());
        if typing {
            let text = match cmd {
                Cmd::Cut => Some("cut"),
                Cmd::Copy => Some("copy"),
                Cmd::Paste => Some("paste"),
                Cmd::Undo => Some("undo"),
                Cmd::Redo => Some("redo"),
                Cmd::PasteAttributes(_) | Cmd::DuplicateCart | Cmd::ClearCart => Some(""),
                _ => None,
            };
            if let Some(t) = text {
                if let (Some(ui), false) = (self.ui.upgrade(), t.is_empty()) {
                    ui.invoke_text_command(t.into());
                }
                return;
            }
        }
        // Show mode locks editing: a shortcut or menu item that would change a cart
        // does nothing (text fields have had their Cut and Paste above).
        if !self.edit_mode
            && matches!(
                cmd,
                Cmd::Cut
                    | Cmd::Paste
                    | Cmd::PasteAttributes(_)
                    | Cmd::DuplicateCart
                    | Cmd::ClearCart
                    | Cmd::ClearPage
                    | Cmd::RenamePage
                    | Cmd::PastePage
                    | Cmd::AddPage
                    | Cmd::RemovePage
                    | Cmd::AudioSetup
            )
        {
            return;
        }
        let sel = self.selection(&snap);
        match cmd {
            Cmd::New => self.request_from_ui(PendingAction::New, intents),
            Cmd::CloseSession => self.request_from_ui(PendingAction::Close, intents),
            Cmd::Open => self.request_from_ui(PendingAction::Browse, intents),
            Cmd::OpenRecent(p) => self.request_from_ui(PendingAction::Open(p), intents),
            Cmd::Save => self.core.save_or_save_as(&snap, intents),
            Cmd::SaveAs => self.core.begin_new_session(
                format!("{} copy", bubble_core::view::session_name(&snap)),
                AfterCreate::SaveAs,
            ),
            Cmd::Relink => self.relink = true,
            Cmd::ReloadAudio => {
                intents.push(Intent::Refresh);
                self.reloading = Some((0, Instant::now()));
            }
            Cmd::Quit => {
                if let Some(ui) = self.ui.upgrade() {
                    let w = ui.as_weak();
                    // After this callback: closing re-enters the app.
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(ui) = w.upgrade() {
                            ui.window()
                                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
                        }
                    });
                }
            }
            Cmd::Undo => intents.push(Intent::Undo),
            Cmd::Redo => intents.push(Intent::Redo),
            Cmd::Copy | Cmd::Cut => {
                if let Some(id) = sel {
                    let clip = if cmd == Cmd::Cut {
                        self.lock().cut_cart(id)
                    } else {
                        self.lock().copy_cart(id)
                    };
                    self.clipboard = clip;
                    if cmd == Cmd::Cut
                        && let Some((p, r, c)) = snap.project.cart_position(id)
                    {
                        intents.push(Intent::ClearCell(p, r, c));
                        self.selected = None;
                    }
                }
            }
            Cmd::Paste => {
                if let Some((p, r, c)) = self.paste_target(&snap)
                    && let Some(clip) = self.paste_clip()
                {
                    intents.push(Intent::Paste(p, r, c, clip));
                }
            }
            Cmd::PasteAttributes(what) => {
                if let (Some(clip), Some(sel)) = (self.clipboard.clone(), sel) {
                    intents.push(Intent::PasteAttrs(clip.cart, vec![sel], what.set()));
                }
            }
            Cmd::ClearCart => {
                if let Some((p, r, c)) = sel.and_then(|id| snap.project.cart_position(id)) {
                    intents.push(Intent::ClearCell(p, r, c));
                    self.selected = None;
                }
            }
            Cmd::DuplicateCart => {
                if let Some(id) = sel {
                    let free = free_cell_after(&snap.project, id);
                    let clip = self.lock().copy_cart(id);
                    match (free, clip) {
                        (Some((p, r, c)), Some(clip)) => intents.push(Intent::Paste(p, r, c, clip)),
                        (None, _) => self.prompts.error = Some("This page is full.".into()),
                        _ => {}
                    }
                }
            }
            Cmd::ToggleEditMode => self.toggle_edit_mode(),
            Cmd::AddPage => intents.push(Intent::AddPage),
            // Delete Page… asks first.
            Cmd::RemovePage => self.delete_page = self.page_at(snap.page),
            Cmd::ClearPage => intents.push(Intent::ClearPage(snap.page)),
            Cmd::RenamePage => self.start_rename(snap.page),
            Cmd::PlaySelected => {
                if let Some(id) = sel {
                    intents.push(Intent::Trigger(id));
                }
            }
            Cmd::StopAll => intents.push(Intent::StopAll(true)),
            Cmd::StopPage => intents.push(Intent::StopPage(snap.page)),
            Cmd::StopAllNow => intents.push(Intent::StopAll(false)),
            Cmd::UserGuide => bubble_core::dialogs::open(USER_GUIDE),
            Cmd::Acknowledgements => open_acknowledgements(),
            Cmd::About => self.about = true,
            Cmd::ShowLogs => {
                if let Some(d) = bubble_core::log::dir() {
                    bubble_core::dialogs::reveal(&d.join("bubble.log"));
                }
            }
            Cmd::RestoreBackup(file) => self.core.request_restore(file, &snap, intents),
            Cmd::OpenBubbleFiles => {
                self.core.prefs.no_file_link = !self.core.prefs.no_file_link;
                self.core.save_prefs();
                window::link_session_files(!self.core.prefs.no_file_link);
            }
            Cmd::RevealSession => {
                if let Some(p) = &snap.path {
                    bubble_core::dialogs::reveal(p);
                }
            }
            Cmd::CopyPage => {
                let clip = self.lock().copy_page(snap.page);
                self.page_clip = clip;
            }
            Cmd::PastePage => {
                if let Some(clip) = self.page_clip.clone() {
                    intents.push(Intent::PastePage(snap.page, clip));
                }
            }
            Cmd::Appearance(a) => {
                self.prefs.appearance = a;
                self.core.save_prefs();
                self.show_appearance(a);
            }
            Cmd::AudioSetup => {
                if let Some(id) = sel {
                    self.open_setup(id);
                }
            }
            // Windows not in this interface yet (their menu items are disabled).
            Cmd::Settings => self.open_settings(None),
            Cmd::Outputs => self.open_settings(Some(2)),
            Cmd::ProjectSettings => self.open_settings(Some(1)),
            Cmd::PageSettings => self.open_settings(Some(4)),
            Cmd::SpeedBar => {
                if let Some(id) = sel {
                    self.open_speed_bar(id);
                }
            }
            Cmd::ShowLog => self.open_playout_log(),
            Cmd::ReassignOutputs => {
                self.open_settings(Some(2));
                if let Some(s) = &self.session_settings {
                    s.win.invoke_s_action("move-open".into(), 0);
                }
            }
            Cmd::MoveGroupTiles => {
                self.open_settings(Some(5));
                if let Some(s) = &self.session_settings {
                    s.win.invoke_s_action("gmove-open".into(), 0);
                }
            }
            // Handled by `apply_common`.
            _ => {}
        }
    }

    /// New/Open: asks about unsaved changes first.
    fn request_from_ui(&mut self, a: PendingAction, intents: &mut Vec<Intent>) {
        let edited = self.setup_edited();
        self.core.tile_setup_edited(edited);
        let snap = self.core.snapshot();
        self.core.request(a, &snap, intents);
    }

    // ---- quick edit ----

    fn open_quick_edit(&mut self, cart: Uuid, idx: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.quick_edit = Some(cart);
        self.qe_cart = None;
        self.qe_seen = None;
        self.qe_soft = false;
        // Beside the cart (right of it, or left when there is no room).
        let width = ui
            .window()
            .size()
            .to_logical(ui.window().scale_factor())
            .width;
        let (x, w) = (ui.invoke_cell_x(idx), ui.invoke_cell_w());
        let (qe_x, on_right) = places::quick_edit_x(x, w, width);
        ui.set_qe_x(qe_x);
        ui.set_qe_arrow_left(on_right);
        let y = ui.invoke_cell_y(idx);
        ui.set_qe_y(y);
        ui.set_qe_point_y(y + ui.invoke_cell_h() / 2.0);
    }

    // ---- Cart Setup ----

    /// Opens Cart Setup for a cart (a control button has none). Another cart's setup
    /// with edits not kept stays as it is and comes to the front.
    fn open_setup(&mut self, id: Uuid) {
        let Some(cart) = self
            .lock()
            .project()
            .cart(id)
            .cloned()
            .filter(|c| c.control.is_none())
        else {
            return;
        };
        if let Some(s) = &self.setup {
            if s.id == id || self.setup_edited() {
                let _ = s.win.show();
                return;
            }
            let _ = s.win.hide();
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let began = Instant::now();
        self.stall_expected_until = Some(began + Duration::from_millis(1500));
        window::set_enabled(ui.window(), false);
        // Whatever goes wrong from here until Cart Setup is up (an error, a panic), the
        // main window is turned back on when this goes out of scope.
        let mut main_off = EnableOnDrop { ui: ui.as_weak(), armed: true };
        // Test aid: "1" makes the window fail to open, "hang" makes it never draw.
        let test_fail = std::env::var("BUBBLE_TEST_FAIL_TOOL_OPEN").unwrap_or_default();
        let created = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if test_fail == "1" {
                return None;
            }
            crate::CartSetupWindow::new().ok()
        }))
        .ok()
        .flatten();
        let Some(win) = created else {
            log_info("Cart Setup could not be created; main window re-enabled");
            self.core.hold_error(
                "Tile setup could not be opened",
                "Tile setup could not be opened. The main window is available as usual.".into(),
            );
            return;
        };
        settings::share_theme!(ui, win);
        win.set_window_icon(window::icon());
        wire_setup(&win, &self.me);
        // Every opening at the default size, settings shown (the window is made new each
        // time, so nothing carries over): 860 × 652 dp, over the main window. Shorter only
        // on a screen that cannot hold it; under 616 its buttons would be cut off.
        let put = window::open_over(win.window(), ui.window(), (860.0, 652.0), (860.0, 616.0));
        win.set_least_height(put.map_or(652.0, |p| p.size.height));
        if win.show().is_err() {
            log_info("Cart Setup could not be shown; main window re-enabled");
            self.core.hold_error(
                "Tile setup could not be opened",
                "Tile setup could not be opened. The main window is available as usual.".into(),
            );
            return;
        }
        // The hot keys take bound keys from it at once: it has the keyboard from now,
        // while still hidden and before the app has it as `self.setup` (the main
        // window is already disabled), and a key pressed then must not wait or be lost.
        self.key_gate
            .add_tool(window::hwnd(win.window()), hotkeys::CART_SETUP);
        // Hidden from the screen until its first frame is drawn: no white window first.
        window::cloak(win.window(), true);
        window::finish_fixed_tool(&win, &ui);
        if let Some(put) = put {
            window::settle(&win, put);
        }
        let mut stage = 0;
        let close_qe = std::mem::take(&mut self.close_qe_after_setup);
        let (me, weak) = (self.me.clone(), win.as_weak());
        let drawn = Rc::new(std::cell::Cell::new(false));
        let seen = drawn.clone();
        // Under the "hang" test aid there is no notifier: the window exists and never
        // counts as drawn.
        let frames = REPORTS_FRAMES.load(Ordering::Relaxed);
        if test_fail != "hang" {
            let trail = Trail::new(&win);
            let _ = win.window().set_rendering_notifier(move |state, _| {
                if matches!(state, slint::RenderingState::AfterRendering) {
                    seen.set(true);
                    trail.frame();
                }
                if matches!(state, slint::RenderingState::AfterRendering) && stage == 2 {
                    let (me, weak) = (me.clone(), weak.clone());
                    slint::Timer::single_shot(Duration::from_millis(0), move || {
                        if let Some(w) = weak.upgrade() {
                            window::cloak(w.window(), false);
                        }
                        if close_qe && let Some(app) = me.upgrade() {
                            act(&app, |a, _| {
                                if a.setup.is_some() {
                                    a.close_quick_edit();
                                }
                            });
                        }
                    });
                }
                let name = match state {
                    slint::RenderingState::RenderingSetup => "graphics ready",
                    slint::RenderingState::BeforeRendering if stage < 2 => "first draw starts",
                    slint::RenderingState::AfterRendering if stage < 3 => "first draw done",
                    _ => return,
                };
                stage += 1;
                log_info(&format!(
                    "Cart Setup opening: {name} at {} ms",
                    began.elapsed().as_millis()
                ));
            });
        }
        // Shown anyway after a moment: the software renderer reports no frames, and a
        // window must never stay hidden.
        let weak = win.as_weak();
        let me = self.me.clone();
        let seen = drawn.clone();
        slint::Timer::single_shot(Duration::from_millis(600), move || {
            let mut shown = false;
            if let Some(w) = weak.upgrade() {
                window::cloak(w.window(), false);
                // Quick edit stays open until Cart Setup is really there: drawn, or (a
                // renderer that reports no frames) a window that exists.
                shown = seen.get() || (!frames && w.window().with_winit_window(|_| ()).is_some());
            }
            if close_qe && shown && let Some(app) = me.upgrade() {
                act(&app, |a, _| {
                    if a.setup.is_some() && a.quick_edit.is_some() {
                        a.close_quick_edit();
                    }
                });
            }
        });
        // Watchdog: Cart Setup is given up (main window turned back on) if it has not
        // drawn, or has no window at all, when checked at 3 s and again 1 s later. A
        // renderer that reports no frames (the software one) is only given up while there
        // is no window; the second check covers a stall right after `show`, before the
        // window had its turn to be created.
        self.setup_seq += 1;
        let seq = self.setup_seq;
        let (weak, me) = (win.as_weak(), self.me.clone());
        let stuck = move || {
            weak.upgrade().is_some_and(|w| {
                !drawn.get() && (frames || w.window().with_winit_window(|_| ()).is_none())
            })
        };
        slint::Timer::single_shot(Duration::from_secs(3), move || {
            if !stuck() {
                return;
            }
            slint::Timer::single_shot(Duration::from_secs(1), move || {
                if stuck() && let Some(app) = me.upgrade() {
                    let _ = with(&app, move |a| a.give_up_setup(seq));
                }
            });
        });
        self.setup = Some(cartsetup::Setup::new(win, cart));
        self.core.tile_setup_opened(id);
        main_off.armed = false;
    }

    /// Cart Setup did not open in time: drops it, turns the main window back on, clears
    /// its slot for the hot keys and holds a note for the next quiet moment.
    fn give_up_setup(&mut self, seq: u64) {
        // Only the window the watchdog was armed for, not a newer one.
        if self.setup_seq != seq || self.setup.is_none() {
            return;
        }
        let Some(s) = self.setup.take() else { return };
        self.core.tile_setup = None;
        log_info("Cart Setup didn't open in 4 s; main window re-enabled");
        self.lock().edit_in_memory(None);
        self.setup_close_ask = false;
        self.core.prompts.confirm_setup = None;
        let _ = s.win.hide();
        drop(s);
        if let Some(ui) = self.ui.upgrade() {
            window::set_enabled(ui.window(), true);
            window::focus(ui.window());
            ui.set_blocked(false);
            window::sync_pointer(&ui);
        }
        self.publish_tools();
        self.core.hold_error(
            "Tile setup did not open",
            "Tile setup did not open in time. The main window is available as usual.".into(),
        );
    }

    /// A key pressed while Cart Setup has the keyboard, for the hot keys: all but its
    /// own keys and typing in its fields. Releases always go on, so a hold-to-play cart
    /// never sticks. On Windows the hook takes a bound key first, and then Cart Setup
    /// never sees it (press or release), so it is not played twice; this is for macOS,
    /// and for a key the hook left to the window (one moment's gate out of date).
    fn setup_hotkey(
        &mut self,
        code: KeyCode,
        pressed: bool,
        repeat: bool,
        intents: &mut Vec<Intent>,
    ) {
        let Some(s) = &self.setup else { return };
        let own = hotkeys::setup_own_key(code);
        let typing = s.win.invoke_typing();
        let command = keys::command(self.mods);
        if own || (pressed && (typing || command)) {
            return;
        }
        let Some(name) = keys::code_name(code) else {
            return;
        };
        // A bound key the hook left to Cart Setup (B-033's count).
        if cfg!(windows)
            && pressed
            && !repeat
            && !self.mods.alt_key()
            && !self.mods.super_key()
            && self.key_bound(&name)
        {
            hotkeys::WINDOW_PRESSES.fetch_add(1, Ordering::Relaxed);
        }
        intents.push(Intent::Input(InputEvent::Key {
            code: name,
            modifiers: keys::modifier_names(self.mods),
            pressed,
            repeat,
        }));
    }

    /// Closes Cart Setup: `keep` replaces the cart with the draft (one undo step),
    /// otherwise the draft is dropped and an audition stops.
    /// Tile setup has edits Cancel would drop: its draft, or a key or note learned or
    /// cleared there.
    fn setup_edited(&self) -> bool {
        self.setup.as_ref().is_some_and(|s| s.changed()) || self.setup_bindings_changed()
    }

    /// Closes Tile setup as its close button does: edits not kept are asked about.
    fn close_setup_asking(&mut self, intents: &mut Vec<Intent>) {
        if self.setup_edited() {
            self.setup_close_ask = true;
        } else {
            self.close_setup(false, intents);
        }
    }

    fn setup_bindings_changed(&self) -> bool {
        let (Some(s), Some(was)) = (&self.setup, &self.core.tile_setup) else { return false };
        let key = |b: &bubble_project::Binding| (b.id, b.source.clone(), b.action);
        let mut now: Vec<_> = self.lock().bindings_for(s.id).into_iter().map(key).collect();
        let mut was: Vec<_> = was.bindings().iter().map(key).collect();
        now.sort_by_key(|k| k.0);
        was.sort_by_key(|k| k.0);
        now != was
    }

    fn close_setup(&mut self, keep: bool, intents: &mut Vec<Intent>) {
        // Nothing is kept for a session that has gone.
        let keep = keep && self.core.tile_setup.is_some();
        // OK with a play delay that cannot be used: Cart Setup stays, showing why.
        if keep && self.setup.as_ref().is_some_and(|s| s.delay_error.is_some()) {
            if let Some(s) = &self.setup {
                s.win.invoke_focus_delay();
            }
            return;
        }
        if keep && self.setup_edited() {
            self.core.tile_setup_kept();
        }
        let Some(s) = self.setup.take() else { return };
        let was = self.core.tile_setup.take();
        self.lock().edit_in_memory(None);
        let snap = self.core.snapshot();
        let playing = snap
            .runtime
            .get(&s.id)
            .is_some_and(|r| matches!(r.state, Cs::Playing | Cs::Stopping));
        // A playing cart carries on as if triggered from the wall. Only one held paused
        // here stops: nothing else could set it going again.
        let paused = playing && snap.runtime.get(&s.id).is_some_and(|r| r.speed < 0.005);
        if keep && s.changed() {
            let (was, now) = (Box::new(s.base.clone()), Box::new(s.draft.clone()));
            intents.push(Intent::ReplaceCartOf(was, now, s.file.clone().map(Box::new)));
        }
        let replaced = was.as_ref().is_some_and(|w| w.replaced());
        if !keep && let Some(was) = &was {
            // The old file back, also if the new one is still on its way.
            intents.extend(self.core.cancel_tile_setup(was));
        }
        if !keep && replaced {
            // What played was the new one.
            if playing {
                log_info("Tile setup stopped the cart: closed with its file replaced");
                intents.push(Intent::KillCart(s.id));
            }
        } else if paused {
            log_info("Tile setup stopped the cart: closed while it was held paused");
            intents.push(Intent::KillCart(s.id));
        } else if !keep {
            s.restore_live(&snap, intents);
        }
        if snap.learning.is_some_and(|l| l.cart == s.id) {
            intents.push(Intent::CancelLearn);
        }
        // Learn and ✕ went straight to the session: Cancel takes them back (B-108).
        // In line behind edits still waiting, which may be some of those.
        if !keep && let Some(was) = &was {
            intents.push(Intent::RestoreBindings(s.id, was.bindings().to_vec()));
        }
        if self.picker_setup {
            self.picker.close();
            self.picker_setup = false;
        }
        self.setup_close_ask = false;
        self.core.prompts.confirm_setup = None;
        let Some(ui) = self.ui.upgrade() else {
            let _ = s.win.hide();
            return;
        };
        // Back to the main window first: Windows would otherwise bring forward whatever
        // was behind Bubble.
        window::set_enabled(ui.window(), true);
        window::focus(ui.window());
        let win = s.win;
        let _ = win.hide();
        self.setup_guard = Some(Instant::now() + Duration::from_millis(250));
        // Kept a moment: this may be running inside one of its own callbacks.
        let w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(250), move || {
            drop(win);
            if let Some(ui) = w.upgrade() {
                ui.set_blocked(false);
                window::sync_pointer(&ui);
            }
        });
    }

    fn show_setup(&mut self, ui: &MainWindow, snap: &Snapshot) {
        let Some(mut s) = self.setup.take() else {
            return;
        };
        settings::share_theme!(ui, s.win);
        s.show(&mut self.core, snap);
        self.setup = Some(s);
    }

    // ---- Settings and Session Settings ----

    /// Opens Settings at a page if given (0 Appearance, 1 Playback, 2 Audio, 3 Controllers, 4 Pages,
    /// 5 Groups, 6 Session), or brings it to the
    /// front. One window for this computer's settings and the session's (D-74): it
    /// opens at 920 × 620 with its title bar, shorter only on a screen that cannot hold
    /// that, and keeps the main window off until it closes.
    fn open_settings(&mut self, section: Option<i32>) {
        // Quick edit closes behind Settings: what Settings changes (outputs, groups)
        // would not show in it until reopened (owner, 2026-12-19).
        if self.quick_edit.is_some() {
            self.close_quick_edit();
        }
        if let Some(s) = &self.settings {
            if let Some(i) = section {
                s.win.set_section(i);
            }
            let _ = s.win.show();
            return;
        }
        let (Ok(win), Some(ui)) = (crate::SettingsWindow::new(), self.ui.upgrade()) else {
            return;
        };
        Trail::attach(&win);
        settings::share_theme!(ui, win);
        win.set_window_icon(window::icon());
        if let Some(i) = section {
            win.set_section(i);
        }
        wire_settings(&win, &self.me);
        wire_session_settings(&win, &self.me);
        self.core.scan_devices();
        let snap = self.core.snapshot();
        let mut ss = settings::SessionSettings::new(win.clone_strong());
        ss.set_outputs(self.core.prefs.effective_outputs());
        ss.show(&snap);
        let mut s = settings::Settings::new(win, &self.core);
        s.show(&self.core, &snap);
        // 920 × 620 with the title bar (owner, 2026-12-17), never kept; a long page
        // scrolls. Over the main window every time, as Tile setup.
        let put = window::open_over(s.win.window(), ui.window(), (920.0, 588.0), (920.0, 420.0));
        if let Err(e) = s.win.show() {
            // As Tile setup: no window, so the main window stays on.
            log_info(&format!("Settings could not be shown: {e}"));
            self.core.hold_error(
                "Settings did not open",
                "Settings could not be opened. The main window is available as usual.".into(),
            );
            return;
        }
        window::finish_fixed_tool(&s.win, &ui);
        if let Some(put) = put {
            window::settle(&s.win, put);
        }
        // The main window stays off while Settings is open (as for Cart Setup); hot
        // keys and MIDI still play, as from every window (D-56).
        window::set_enabled(ui.window(), false);
        // Watchdog, as Tile setup's: a window Windows could not make leaves `show` none the
        // wiser (B-114: no window could be made after 1.5 h of the soak), and the main
        // window would stay off with no Settings to close. Given up if its window still
        // does not exist at 3 s and again 1 s later.
        self.settings_seq += 1;
        let seq = self.settings_seq;
        let (weak, me) = (s.win.as_weak(), self.me.clone());
        let stuck =
            move || weak.upgrade().is_some_and(|w| w.window().with_winit_window(|_| ()).is_none());
        slint::Timer::single_shot(Duration::from_secs(3), move || {
            if !stuck() {
                return;
            }
            slint::Timer::single_shot(Duration::from_secs(1), move || {
                if stuck() && let Some(app) = me.upgrade() {
                    let _ = with(&app, move |a| a.give_up_settings(seq));
                }
            });
        });
        self.settings = Some(s);
        self.session_settings = Some(ss);
    }

    /// No alert is up. One that is due but could not be shown (its prompt waits to be
    /// tried again) counts as none, the quit and close questions included: keys must
    /// not go dead with nothing on screen.
    fn no_dialog_up(&self) -> bool {
        self.alerts.waiting()
            || (self.dialog.is_none()
                && !self.confirm_close
                && !self.confirm_quit
                && !self.setup_asked())
    }

    /// Settings did not open in time: drops it and turns the main window back on, with a
    /// note for the next quiet moment. Changes not applied go with it.
    fn give_up_settings(&mut self, seq: u64) {
        if self.settings_seq != seq || self.settings.is_none() {
            return;
        }
        log_info("Settings didn't open in 4 s; main window re-enabled");
        if let Some(s) = self.settings.take() {
            let _ = s.win.hide();
        }
        self.session_settings = None;
        // As a normal close: no test, Learn or typing outlives Settings.
        self.lock().stop_output_test();
        self.lock().learn_step(None);
        self.not_typing();
        if let Some(ui) = self.ui.upgrade() {
            window::set_enabled(ui.window(), true);
            window::focus(ui.window());
            ui.set_blocked(false);
            window::sync_pointer(&ui);
        }
        self.publish_tools();
        self.core.hold_error(
            "Settings did not open",
            "Settings did not open in time. The main window is available as usual.".into(),
        );
    }

    /// Opens the Playout Log, or brings it to the front.
    /// Closes the Playout Log, remembering where it was and how big.
    fn close_playout_log(&mut self) {
        if let Some(l) = self.playout_log.take() {
            let w = l.win.window();
            self.log_place = Some(window::keep(w));
            let v = &l.win;
            self.log_columns = Some([
                v.get_col_cart(),
                v.get_col_started(),
                v.get_col_duration(),
                v.get_col_source(),
                v.get_col_result(),
            ]);
            let _ = l.win.hide();
        }
    }

    fn open_playout_log(&mut self) {
        if let Some(l) = &self.playout_log {
            let _ = l.win.show();
            return;
        }
        let (Ok(win), Some(ui)) = (crate::PlayoutLogWindow::new(), self.ui.upgrade()) else {
            return;
        };
        Trail::attach(&win);
        settings::share_theme!(ui, win);
        win.set_window_icon(window::icon());
        wire_playout_log(&win, &self.me);
        if let Some([cart, started, duration, source, result]) = self.log_columns {
            win.set_col_cart(cart);
            win.set_col_started(started);
            win.set_col_duration(duration);
            win.set_col_source(source);
            win.set_col_result(result);
            // Drawn at those widths now: their total may equal the defaults', when the
            // change handler that fits them would not run.
            win.invoke_fit_columns();
        }
        let mut l = playoutlog::PlayoutLog::new(win);
        l.show(&self.core, &self.core.snapshot());
        // Where it was last closed, if that is still on a screen; else over the window.
        let w = l.win.window();
        let put = self
            .log_place
            .and_then(|kept| window::put_back(w, ui.window(), kept))
            // Its size in playoutlog.slint, and the least it can be made.
            .or_else(|| window::open_over(w, ui.window(), (940.0, 480.0), (620.0, 260.0)));
        let _ = l.win.show();
        window::finish_tool(&l.win, &ui);
        if let Some(put) = put {
            window::settle(&l.win, put);
        }
        self.playout_log = Some(l);
    }

    /// A tile, if it is on the page shown, in the main window's coordinates.
    fn tile_area(&self, ui: &MainWindow, id: Uuid) -> Option<Area> {
        self.ids.iter().position(|c| *c == Some(id)).map(|i| Area {
            x: ui.invoke_cell_x(i as i32),
            y: ui.invoke_cell_y(i as i32),
            w: ui.invoke_cell_w(),
            h: ui.invoke_cell_h(),
        })
    }

    /// Where quick edit is while it is open, likewise.
    fn quick_edit_area(&self, ui: &MainWindow) -> Option<Area> {
        let tile = self.tile_area(ui, self.quick_edit?)?;
        let wall = Area {
            x: 0.0,
            y: ui.get_wall_top(),
            w: ui.window().size().to_logical(ui.window().scale_factor()).width,
            h: ui.get_wall_h(),
        };
        Some(places::quick_edit(&tile, &wall))
    }

    /// Opens a cart's Speed Bar below or above its tile (`places::speed_bar`), or brings
    /// it to the front where it is. With four open, the oldest closes first.
    fn open_speed_bar(&mut self, id: Uuid) {
        if let Some(b) = self.speed_bars.iter().find(|b| b.id == id) {
            let _ = b.win.show();
            return;
        }
        let (Ok(win), Some(ui)) = (crate::SpeedBarWindow::new(), self.ui.upgrade()) else {
            return;
        };
        Trail::attach(&win);
        if self.speed_bars.len() >= speedbar::MAX_OPEN {
            let old = self.speed_bars.remove(0);
            let _ = old.win.hide();
        }
        settings::share_theme!(ui, win);
        win.set_window_icon(window::icon());
        wire_speed_bar(&win, &self.me, id);
        let mut b = speedbar::SpeedBar::new(win, id);
        b.show(&self.core.snapshot());
        let put = window::place_speed_bar(
            b.win.window(),
            ui.window(),
            (360.0, b.win.get_full_height()),
            self.tile_area(&ui, id),
            self.quick_edit_area(&ui),
            self.speed_bars.iter().map(|o| (o.win.window(), o.opened_at)),
        );
        b.opened_at = put.map(|(at, _)| at);
        let _ = b.win.show();
        window::finish_fixed_tool(&b.win, &ui);
        if let Some((_, put)) = put {
            window::settle(&b.win, put);
        }
        self.speed_bars.push(b);
    }

    /// Settings is closing (its close button, Ctrl+W). Outputs not applied are
    /// dropped; the main window and the triggers come back.
    fn close_tool(&mut self, _session: bool) {
        self.session_settings = None;
        if self.settings.take().is_some() {
            self.core.save_prefs();
            // A test runs only while Settings is open (D-75).
            if self.lock().output_test().is_some() {
                bubble_core::log::info("Output test stopped: Settings closed");
            }
            self.lock().stop_output_test();
        }
        // A Learn for Step to next's Play or Reset ends with Settings, so the next key
        // in the show plays as usual.
        self.lock().learn_step(None);
        if let Some(ui) = self.ui.upgrade() {
            // Back to the main window first: Windows would otherwise bring forward
            // whatever was behind Bubble.
            window::set_enabled(ui.window(), true);
            window::focus(ui.window());
        }
        self.not_typing();
    }

    fn close_quick_edit(&mut self) {
        // Learn started from quick edit ends with it.
        if let Some(id) = self.quick_edit {
            let mut c = self.lock();
            if c.learning().is_some_and(|l| l.cart == id) {
                c.cancel_learn();
            }
        }
        self.picker.close();
        self.quick_edit = None;
        self.qe_cart = None;
        self.qe_seen = None;
        self.qe_soft = false;
        self.not_typing();
    }

    /// A text field that had the keyboard is gone (its panel closed), and it reports no
    /// focus loss when it is removed: hot keys and arrows work again.
    fn not_typing(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TextCommand>().set_typing(false);
        }
    }

    /// Shows the panel again from the cart's current settings (after a change made
    /// outside the panel's own fields, e.g. a reset or undo).
    /// Show the panel's own edit (a colour, a toggle) once it lands, without rebuilding
    /// the panel, so it does not fade in again.
    fn qe_refresh(&mut self) {
        self.qe_soft = true;
    }

    fn show_quick_edit(&mut self, ui: &MainWindow, snap: &Snapshot) {
        let cart = self
            .quick_edit
            .filter(|_| self.edit_mode)
            .and_then(|id| snap.project.cart(id).cloned());
        let Some(cart) = cart else {
            if self.quick_edit.take().is_some() || ui.get_qe_gen().row_count() > 0 {
                self.close_quick_edit();
                ui.set_qe_gen(ModelRc::default());
            }
            return;
        };
        // What the session says of the tile (its hotkeys, its group's name): shown as it
        // changes, without rebuilding the panel.
        let around = model::QeAround::of(&self.core, snap, &cart);
        if around != self.qe_around {
            let mut q = ui.get_qe();
            around.clone().show_in(&mut q);
            // The panel does not say here what is typed in it: that stays.
            if let Some(c) = &self.qe_cart {
                q.label = c.label.as_str().into();
                q.gain = c.gain_db;
            }
            self.qe_around = around;
            ui.set_qe(q);
        }
        if self.qe_soft && self.qe_cart.as_ref() == Some(&cart) {
            self.qe_soft = false;
            self.qe_seen = Some(cart.clone());
            ui.set_qe(model::quick_edit(&self.core, snap, &cart));
            return;
        }
        // Rebuild the panel only when the cart changed from outside it, so typing in
        // it is never interrupted.
        if self.qe_seen.as_ref() == Some(&cart) {
            return;
        }
        self.qe_seen = Some(cart.clone());
        if self.qe_cart.as_ref() == Some(&cart) {
            return;
        }
        self.qe_cart = Some(cart.clone());
        ui.set_qe(model::quick_edit(&self.core, snap, &cart));
        self.qe_gen += 1;
        ui.set_qe_gen(ModelRc::new(VecModel::from(vec![self.qe_gen])));
    }

    fn qe_edit(&mut self, intents: &mut Vec<Intent>, f: impl FnOnce(&mut Cart)) {
        let Some(cart) = self.qe_cart.clone() else {
            return;
        };
        let mut c = cart.clone();
        f(&mut c);
        if c != cart {
            self.qe_cart = Some(c.clone());
            intents.push(Intent::ReplaceCart(Box::new(cart), Box::new(c)));
        }
    }

    fn qe_choice(&mut self, pick: QePick, intents: &mut Vec<Intent>) {
        match pick {
            QePick::Output(i) => {
                self.qe_edit(intents, |c| c.output = bubble_project::output_letter(i));
            }
            QePick::FadeOut(v) => self.qe_edit(intents, |c| {
                let curve = c.fade_out.map(|f| f.curve).unwrap_or_default();
                c.fade_out = v.map(|ms| FadeSpec {
                    curve,
                    ..FadeSpec::ms(ms)
                });
            }),
            QePick::Group(g) => {
                // Deleted while the list was open: the tile stays as it is.
                let there = |g| self.lock().project().groups.iter().any(|x| x.id == g);
                if g.is_none_or(there) {
                    self.qe_edit(intents, |c| c.group = g);
                }
            }
        }
    }

    fn qe_action(&mut self, action: &str, intents: &mut Vec<Intent>) {
        let Some(id) = self.quick_edit else { return };
        let at = self.lock().project().cart_position(id);
        match action {
            "done" => self.close_quick_edit(),
            // Quick edit closes once Cart Setup is on screen (see `open_setup`), so
            // nothing disappears before it appears.
            "setup" => {
                self.close_qe_after_setup = true;
                self.open_setup(id);
                if self.setup.as_ref().is_none_or(|s| s.id != id) {
                    self.close_qe_after_setup = false;
                    self.close_quick_edit();
                }
            }
            // Quick edit stays open: the key or note learned shows in it.
            "learn" => {
                let learning = self.lock().learning().is_some_and(|l| l.cart == id);
                intents.push(if learning {
                    Intent::CancelLearn
                } else {
                    Intent::LearnDefault(id)
                });
            }
            "clear-key" => intents.push(Intent::ClearBindings(id, Some(true))),
            "clear-midi" => intents.push(Intent::ClearBindings(id, Some(false))),
            "replace" => {
                if let Some((page, row, col)) = at {
                    self.ask_for_files(page, row, col, false);
                }
                self.close_quick_edit();
            }
            "copy" => {
                let clip = self.lock().copy_cart(id);
                self.clipboard = clip;
                self.close_quick_edit();
            }
            // As the Edit menu's Cut: the cart is kept for Paste and its cell is cleared.
            "cut" => {
                let clip = self.lock().cut_cart(id);
                self.clipboard = clip;
                if let Some((p, r, c)) = at {
                    intents.push(Intent::ClearCell(p, r, c));
                    self.selected = None;
                }
                self.close_quick_edit();
            }
            "paste" => {
                if let Some((p, r, c)) = at
                    && let Some(clip) = self.paste_clip()
                {
                    intents.push(Intent::Paste(p, r, c, clip));
                }
                self.close_quick_edit();
            }
            "delete" => {
                if let Some((p, r, c)) = at {
                    intents.push(Intent::ClearCell(p, r, c));
                    self.selected = None;
                }
                self.close_quick_edit();
            }
            "gain-reset" => {
                self.qe_edit(intents, |c| c.gain_db = 0.0);
                self.qe_refresh();
            }
            "pick-colour" => {
                if let (Some(ui), Some(cart)) = (self.ui.upgrade(), self.qe_cart.as_ref()) {
                    let [r, g, b] = model::parse_rgb(cart.color.as_deref())
                        .unwrap_or(model::DEFAULT_CART_COLOR);
                    self.picker_cart = self.quick_edit;
                    self.picker.open((r, g, b), ui.window());
                }
            }
            _ => {}
        }
    }

    // ---- dialogs ----

    fn current_dialog(&self, quiet: bool) -> Option<Dialog> {
        let p = &self.core.prompts;
        if p.error.is_some() {
            Some(Dialog::Error)
        } else if self.setup_asked() {
            Some(Dialog::SetupClose)
        } else if self.confirm_close {
            Some(Dialog::ConfirmClose)
        } else if self.confirm_quit {
            Some(Dialog::ConfirmQuit)
        } else if !p.recover.is_empty() && !self.core.change_under_way() {
            // Restoring changes the session too: one at a time.
            self.core.recover_ready().then_some(Dialog::Recover)
        } else if p.confirm_discard.is_some() {
            Some(Dialog::ConfirmDiscard)
        } else if p.confirm_change.is_some() {
            Some(Dialog::ConfirmChange)
        } else if p.import_choice.is_some() {
            Some(Dialog::ImportChoice)
        } else if p.volume_low.is_some() && quiet {
            Some(Dialog::VolumeLow)
        } else if self.ask_audio && p.new_session.is_some() {
            Some(Dialog::AudioFiles)
        } else if p.new_session.is_some() {
            Some(Dialog::NewSession)
        } else if self.delete_page.is_some() {
            Some(Dialog::DeletePage)
        } else if self.delete_group.is_some() {
            Some(Dialog::DeleteGroup)
        } else if self.clean_up.is_some() {
            Some(Dialog::CleanUp)
        } else if self.clear_log {
            Some(Dialog::ClearLog)
        } else if self.about {
            Some(Dialog::About)
        } else if self.relink {
            Some(Dialog::Relink)
        } else if self.needs_session() {
            Some(Dialog::Start)
        } else {
            None
        }
    }

    /// Nothing open, being opened or imported, and nothing on the grid.
    fn needs_session(&self) -> bool {
        if self.first_tick
            || !self.started
            || self.start_answered
            || self.start_in_progress()
        {
            return false;
        }
        !self.session_open()
    }

    /// A session is open, or something is on the grid.
    fn session_open(&self) -> bool {
        let c = self.lock();
        c.path().is_some() || c.project().carts().next().is_some()
    }

    /// Something chosen from the Start box (or the menus) is under way: a file panel, a
    /// session opening or coming in, an import, New Session being filled in.
    fn start_in_progress(&self) -> bool {
        self.core.opening.is_some()
            || self.core.open_at_start.is_some()
            || self.core.has_jobs()
            || self.core.session_loading()
            || self.core.files.in_progress()
            || self.core.prompts.new_session.is_some()
    }

    /// After the Start box was answered: it may come back once a session has opened and
    /// closed again, or when what was chosen came to nothing (a panel cancelled), after
    /// 1 s with nothing in progress (a file panel's answer is taken in on the next frame,
    /// so the only gap is one frame). It used to come back at once, behind the Open panel,
    /// and the session then loaded behind it (2026-11-29, Surface Pro 7).
    fn rearm_start(&mut self) {
        if !self.start_answered {
            return;
        }
        if self.start_in_progress() {
            self.start_idle = None;
        } else if self.session_open()
            || self
                .start_idle
                .get_or_insert_with(Instant::now)
                .elapsed()
                >= Duration::from_secs(1)
        {
            self.start_answered = false;
            self.start_idle = None;
        }
    }

    /// Alerts nobody asked for (low volume after a device came back, a background check's
    /// warning) and late questions wait until nothing has played for a couple of seconds
    /// and no session is loading: a modal then would lock the tiles mid-show. Meanwhile
    /// the alerts in the page bar carry them.
    fn quiet(&self, snap: &Snapshot) -> bool {
        playing_count(snap) == 0
            && self.last_playing.elapsed() >= Duration::from_secs(2)
            && !self.core.session_loading()
    }

    /// The button of an alert's row. Nothing if the row has gone meanwhile.
    fn alert_action(&mut self, id: u64) {
        let Some(action) = self.core.alerts().find(|a| a.id == id).and_then(|a| a.action) else {
            return;
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_alerts_open(false);
        }
        match action {
            Action::AudioSettings => self.open_settings(Some(2)),
            Action::Relink => self.relink = true,
            Action::Locate(asset) => {
                let snap = self.core.snapshot();
                self.locate(&snap, asset);
            }
        }
    }

    /// Opens the Open panel to choose another file for this one.
    fn locate(&mut self, snap: &Snapshot, asset: Uuid) {
        let name = |path: &str| {
            let name = std::path::Path::new(path).file_name();
            name.map_or(path.into(), |n| n.to_string_lossy().to_string())
        };
        let file = snap.project.asset(asset).map(|a| name(&a.path)).unwrap_or_default();
        self.core.files.request_titled(
            Purpose::Relink(asset),
            format!("Locate \u{201c}{file}\u{201d}"),
        );
    }

    /// The alerts, their button in the page bar, and their list: opened by that button only,
    /// it closes when its last row goes.
    fn show_alerts(&mut self, ui: &MainWindow, snap: &Snapshot) {
        let open = ui.get_alerts_open();
        let side = if self.prefs.bar_top { Open::Downwards } else { Open::Upwards };
        self.core.update_alerts(snap, open.then_some(side));
        let rows = model::alert_rows(&self.core);
        ui.set_alert_level(model::alert_level(&self.core));
        ui.set_alerts_open(open && !rows.is_empty());
        keep_places(&self.alert_rows, rows.len(), side);
        sync(&self.alert_rows, rows);
    }

    fn show_dialog(&mut self, ui: &MainWindow, snap: &Snapshot) {
        self.rearm_start();
        // A session set to Convert to WAV converts without asking (chosen with it).
        if !self.on_the_way_out()
            && let Some(files) = self.core.prompts.convert_offer.take()
        {
            self.core.start_conversion(files);
        }
        let quiet = self.quiet(snap);
        if quiet {
            self.core.release_held();
        }
        self.core.poll_recover_times();
        // The page asked about has gone, or its session: the question goes by itself.
        if self.delete_page.is_some_and(|at| self.page_now(at).is_none()) {
            self.delete_page = None;
            if self.alert_for == Some(Dialog::DeletePage) && self.alerts.withdraw() {
                log_info("the page to delete has gone: the question is taken down");
            }
        }
        let d = self.current_dialog(quiet);
        self.dialog = d;
        // The alert that could not be shown is no longer due (answered another way, or
        // another dialog's turn): keys follow the dialog again.
        if self.alerts.waiting() && d != self.alert_for {
            self.alerts.forget_failure();
        }
        // A session came in while the Start box was up (a file opened from the Finder or
        // Explorer as Bubble started, say): the box goes by itself. Left up, it locked the
        // tiles behind a question that no longer applied. So it does for an error, which
        // would wait behind it unseen (a dropped file that failed to open before this looked,
        // B-186); the box comes back after that by itself.
        if self.alert_for == Some(Dialog::Start)
            && self.alerts.is_open()
            && (self.session_open() || self.start_in_progress() || d == Some(Dialog::Error))
            && self.alerts.withdraw()
        {
            log_info("a session is opening or open, or an error is due: the Start box is taken down");
        }
        let busy = self.alerts.is_open() || self.save_open || self.core.files.is_open();
        // New Session, Save As, Import: the system Save panel.
        if d == Some(Dialog::NewSession) {
            if !busy && let Some(ns) = &self.core.prompts.new_session {
                let (title, button) = match ns.then {
                    AfterCreate::Import(_) => ("Import into a New Session", "Import"),
                    AfterCreate::SaveAs => ("Save Session As", "Save"),
                    _ => ("New Session", "Create"),
                };
                let req = savepanel::Request {
                    title: title.into(),
                    button: button.into(),
                    name: ns.name.clone(),
                    location: ns.location.clone(),
                    ask_audio: !matches!(ns.then, AfterCreate::SaveAs),
                };
                self.save_open = true;
                let tx = self.save_tx.clone();
                let wake = self.core.repaint.clone();
                (self.save_panel)(
                    req,
                    ui.window(),
                    Box::new(move |c| {
                        let _ = tx.send(c);
                        wake();
                    }),
                );
            }
            return;
        }
        // The system's own alert; one at a time, never over a file dialog.
        if let Some(d) = d
            && !busy
        {
            let alert = self.native_alert(d, snap);
            self.alert_for = Some(d);
            self.alerts
                .show(alert, ui.window(), self.core.repaint.clone());
        }
    }

    /// The prompt as a native alert. Buttons keep `dialog_button`'s order: the system
    /// puts Cancel last itself (NSAlert, TaskDialog).
    fn native_alert(&self, d: Dialog, snap: &Snapshot) -> Alert {
        let p = &self.core.prompts;
        let session = || {
            snap.path
                .as_deref()
                .and_then(|p| p.file_stem())
                .map_or("Untitled".to_string(), |n| n.to_string_lossy().to_string())
        };
        let buttons = |v: &[String]| v.to_vec();
        match d {
            Dialog::Error => {
                let (title, info) = headline(p.error.as_deref().unwrap_or_default());
                Alert {
                    title,
                    info,
                    buttons: buttons(&["OK".into(), name("Copy Details", "Copy details")]),
                    error: true,
                    ..Default::default()
                }
            }
            Dialog::ConfirmQuit => {
                let playing = playing_count(snap);
                // "Quit" on a Mac, "Exit" on Windows, as each names closing an app.
                let quit = if cfg!(target_os = "macos") {
                    "Quit"
                } else {
                    "Exit"
                };
                Alert {
                    title: format!("{quit} BubbleWorks?"),
                    info: will_stop(playing),
                    buttons: buttons(&[quit.into(), "Cancel".into()]),
                    // Nothing will be lost: Bubble's logo, not a warning sign. Carts
                    // playing keep the warning (they will stop).
                    logo: playing == 0,
                    ..Default::default()
                }
            }
            Dialog::ConfirmChange => {
                let s = session();
                // The question is always about this session (it closes first) and the
                // button is the verb, so they agree.
                let (title, button) = match p.confirm_change.as_ref() {
                    Some(PendingAction::Restore(b)) => (
                        b.question(&s, jiff::Zoned::now().date()),
                        "Restore".into(),
                    ),
                    _ => (format!("Close \u{201c}{s}\u{201d}?"), name("Close", "Close")),
                };
                Alert {
                    title,
                    info: will_stop(playing_count(snap)),
                    buttons: buttons(&[button, "Cancel".into()]),
                    ..Default::default()
                }
            }
            Dialog::ConfirmClose | Dialog::ConfirmDiscard => Alert {
                title: if cfg!(target_os = "macos") {
                    format!(
                        "Do you want to save the changes you made to \u{201c}{}\u{201d}?",
                        session()
                    )
                } else {
                    format!("Do you want to save changes to {}?", session())
                },
                info: {
                    let lost = name(
                        "Your changes will be lost if you don\u{2019}t save them.",
                        "",
                    );
                    // Which backup comes next: there is no other question about it.
                    let next = match p.confirm_discard.as_ref() {
                        Some(PendingAction::Restore(b)) if d == Dialog::ConfirmDiscard => {
                            b.after_changes(jiff::Zoned::now().date())
                        }
                        _ => String::new(),
                    };
                    sentences(&[next, will_stop(playing_count(snap)), lost])
                },
                buttons: buttons(&[
                    "Save".into(),
                    "Cancel".into(),
                    name("Don\u{2019}t Save", "Don\u{2019}t save"),
                ]),
                ..Default::default()
            },
            Dialog::Recover => {
                let (file, project) = p.recover.first().cloned().unwrap_or_default();
                let n = project
                    .as_deref()
                    .unwrap_or(file.as_path())
                    .file_stem()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                Alert {
                    title: format!("Restore unsaved changes to \u{201c}{n}\u{201d}?"),
                    info: sentences(&[
                        "BubbleWorks closed before they were saved.".into(),
                        self.core.recover_time().map_or(String::new(), |at| {
                            let at = bubble_core::backups::label(at, jiff::Zoned::now().date());
                            format!("They are from {at}.")
                        }),
                        "Restoring doesn\u{2019}t change the session file until you save.".into(),
                    ]),
                    buttons: buttons(&[
                        "Restore".into(),
                        name("Discard Changes", "Discard changes"),
                    ]),
                    destructive: Some(1),
                    ..Default::default()
                }
            }
            Dialog::ImportChoice => {
                let n = p
                    .import_choice
                    .as_ref()
                    .and_then(|c| c.file.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                Alert {
                    title: format!("Import \u{201c}{n}\u{201d}?"),
                    info: "Add its tiles to the open session, or start a new session from it."
                        .into(),
                    buttons: buttons(&[
                        name("Add to This Session", "Add to this session"),
                        "Cancel".into(),
                        name("New Session\u{2026}", "Start a new session\u{2026}"),
                    ]),
                    links: true,
                    ..Default::default()
                }
            }
            Dialog::AudioFiles => {
                let n = p
                    .new_session
                    .as_ref()
                    .map(|ns| ns.name.clone())
                    .unwrap_or_default();
                Alert {
                    title: format!("How should \u{201c}{n}\u{201d} keep its audio files?"),
                    info: "Convert to WAV converts each file once, when it is added, so the \
                           session opens faster on slower computers. Playback is the same \
                           either way."
                        .into(),
                    buttons: vec![
                        name("Keep as Imported", "Keep as imported"),
                        name("Convert to WAV", "Convert to WAV"),
                    ],
                    links: true,
                    ..Default::default()
                }
            }
            Dialog::Start => Alert {
                title: "Start with a session".into(),
                info: "BubbleWorks keeps its tiles and audio in a session. Create a new one, or \
                       open one you already have."
                    .into(),
                buttons: vec![
                    name("New Session\u{2026}", "New session\u{2026}"),
                    "Open\u{2026}".into(),
                    name("Quit", "Exit"),
                ],
                links: true,
                logo: true,
                ..Default::default()
            },
            Dialog::SetupClose => {
                let n = self
                    .setup
                    .as_ref()
                    .map(|s| bubble_control::display_label(&s.draft, &snap.project))
                    .unwrap_or_default();
                Alert {
                    title: format!("Keep the changes to \u{201c}{n}\u{201d}?"),
                    info: "You changed this tile\u{2019}s setup and have not pressed OK.".into(),
                    buttons: vec!["Keep".into(), "Cancel".into(), "Discard".into()],
                    destructive: Some(2),
                    ..Default::default()
                }
            }
            Dialog::VolumeLow => {
                let low = p.volume_low.clone().unwrap_or_default();
                let list = low
                    .iter()
                    .map(|(n, d)| format!("{n}: {d}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let one = low.len() == 1;
                Alert {
                    title: if one {
                        "Set the output\u{2019}s volume to full?".into()
                    } else {
                        "Set the outputs\u{2019} volume to full?".into()
                    },
                    info: list,
                    buttons: buttons(&[
                        name("Set to Full", "Set to full"),
                        name("Leave It", "Leave it"),
                        name("Don\u{2019}t Check", "Don\u{2019}t check"),
                    ]),
                    ..Default::default()
                }
            }
            Dialog::About => Alert {
                title: format!("BubbleWorks {}", env!("CARGO_PKG_VERSION")),
                info: "A cart player for live playout.\n\n\
                       Made with Slint (slint.dev), and built on open-source libraries: \
                       Acknowledgements lists them with their licences.\n\n\
                       BubbleWorks is free software under the GNU General Public License, \
                       version 3 or later."
                    .into(),
                buttons: buttons(&["OK".into(), "Acknowledgements".into()]),
                // Bubble's logo, not a warning sign: About is not a warning.
                logo: true,
                ..Default::default()
            },
            Dialog::ClearLog => Alert {
                title: if cfg!(target_os = "macos") {
                    "Clear the Playout Log?".into()
                } else {
                    "Clear the playout log?".into()
                },
                info: "Its entries are not kept anywhere else.".into(),
                buttons: buttons(&["Clear".into(), "Cancel".into()]),
                destructive: Some(0),
                ..Default::default()
            },
            Dialog::DeletePage => {
                let n = self
                    .delete_page
                    .and_then(|at| snap.project.pages.iter().find(|p| p.id == at.id))
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                Alert {
                    title: format!("Delete the page \u{201c}{n}\u{201d}?"),
                    info: "Its tiles are deleted with it. You can undo this.".into(),
                    buttons: buttons(&["Delete".into(), "Cancel".into()]),
                    destructive: Some(0),
                    ..Default::default()
                }
            }
            Dialog::DeleteGroup => {
                let row = self
                    .delete_group
                    .and_then(|id| snap.project.groups.iter().position(|g| g.id == id))
                    .unwrap_or(0);
                let (g, n) = snap.project.groups.get(row).map_or((String::new(), 0), |g| {
                    let n = snap.project.carts().filter(|(_, c)| c.cart.group == Some(g.id)).count();
                    let g = if g.name.is_empty() { format!("Group {}", row + 1) } else { g.name.clone() };
                    (g, n)
                });
                let tiles = if n == 1 { "Its tile".to_string() } else { format!("Its {n} tiles") };
                Alert {
                    title: format!("Delete the group \u{201c}{g}\u{201d}?"),
                    info: format!("{tiles} will then belong to no group. You can undo this."),
                    buttons: buttons(&["Delete".into(), "Cancel".into()]),
                    destructive: Some(0),
                    ..Default::default()
                }
            }
            Dialog::CleanUp => {
                let files = self.clean_up.as_deref().unwrap_or_default();
                let n = files.len();
                let bytes: u64 = files.iter().map(|(_, b)| b).sum();
                const SHOWN: usize = 8;
                let mut list: Vec<String> = files
                    .iter()
                    .take(SHOWN)
                    .map(|(p, _)| {
                        let f = p.file_name().map(|n| n.to_string_lossy().to_string());
                        format!("\u{201c}{}\u{201d}", f.unwrap_or_default())
                    })
                    .collect();
                if n > SHOWN {
                    list.push(format!("\u{2026} and {} more", n - SHOWN));
                }
                let bin = if cfg!(windows) { "Recycle Bin" } else { "Bin" };
                let what = if n == 1 { "file" } else { "files" };
                Alert {
                    title: format!("Move {n} unused audio {what} to the {bin}?"),
                    info: format!(
                        "{}\n\n{} in all. You can restore them from the {bin}.",
                        list.join("\n"),
                        size_text(bytes)
                    ),
                    buttons: buttons(&[name("Move to Bin", "Move to Recycle Bin"), "Cancel".into()]),
                    destructive: Some(0),
                    ..Default::default()
                }
            }
            Dialog::Relink => {
                let names: Vec<String> = snap
                    .missing
                    .iter()
                    .filter_map(|a| snap.project.asset(*a))
                    .map(|a| {
                        let f = std::path::Path::new(&a.path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| a.path.clone());
                        format!("\u{201c}{f}\u{201d}")
                    })
                    .collect();
                let n = names.len();
                let list = match n {
                    0 => String::new(),
                    1 => names[0].clone(),
                    2 => format!("{} and {}", names[0], names[1]),
                    _ => format!("{}, {} and {} more", names[0], names[1], n - 2),
                };
                Alert {
                    title: if n == 1 {
                        "1 audio file is missing.".into()
                    } else {
                        format!("{n} audio files are missing.")
                    },
                    info: if n == 1 {
                        format!("{list} was moved, renamed or deleted.")
                    } else {
                        format!(
                            "{list}. Locate one and BubbleWorks also finds others that moved with it."
                        )
                    },
                    buttons: buttons(&[name("Locate\u{2026}", "Locate\u{2026}"), "Later".into()]),
                    ..Default::default()
                }
            }
            _ => Alert::default(),
        }
    }

    /// The Save panel closed: create the session there, or ask Audio files first.
    fn save_chosen(&mut self, choice: Option<savepanel::Choice>, intents: &mut Vec<Intent>) {
        let Some(c) = choice else {
            self.core.new_session_cancelled();
            return;
        };
        let Some(dir) = c.path.parent().map(|p| p.to_path_buf()) else {
            return;
        };
        // The name as typed (a Mac panel may add no extension; drop one if it did).
        let typed = c
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let name = typed.strip_suffix(".bubble").unwrap_or(&typed).to_string();
        self.core.set_session_location(dir);
        let Some(ns) = &mut self.core.prompts.new_session else {
            return;
        };
        ns.name = name;
        let ask = !matches!(ns.then, AfterCreate::SaveAs);
        match c.convert {
            Some(wav) => {
                ns.convert_to_wav = wav;
                self.create_new_session(intents);
            }
            None if ask => self.ask_audio = true,
            None => self.create_new_session(intents),
        }
    }

    /// Creates the session; if that fails (a session already there), says why.
    fn create_new_session(&mut self, intents: &mut Vec<Intent>) {
        self.core.create_session(intents);
        if let Some(ns) = &self.core.prompts.new_session {
            let why = ns.error.as_deref().unwrap_or_default();
            self.core.prompts.error = Some(format!(
                "BubbleWorks couldn\u{2019}t create the session \u{201c}{}\u{201d}.\n{why}",
                ns.name
            ));
            self.core.new_session_cancelled();
        }
    }

    /// A native alert was answered: the same as pressing that button in the prompt.
    fn alert_answer(&mut self, d: Dialog, i: usize, intents: &mut Vec<Intent>) {
        self.dialog = Some(d);
        match d {
            Dialog::Error => {
                if i == 1
                    && let Some(text) = &self.core.prompts.error
                    && let Ok(mut c) = arboard::Clipboard::new()
                {
                    let _ = c.set_text(text.clone());
                }
                self.core.prompts.error = None;
            }
            Dialog::Recover => self.dialog_row(0, i, intents),
            Dialog::SetupClose => {
                let own = std::mem::take(&mut self.setup_close_ask);
                let then = self.core.prompts.confirm_setup.take();
                match i {
                    0 => self.close_setup(true, intents),
                    2 => self.close_setup(false, intents),
                    _ => {}
                }
                let Some(then) = then else { return };
                // Cancelled, or it stays open to show what cannot be kept.
                if self.setup.is_some() {
                    // The close button's question was up already: the answer was not about a
                    // file opened behind it.
                    if own {
                        self.core.offer_again(then);
                    }
                    return;
                }
                // What it closed for goes on, asking about the session as always.
                self.apply_intents(std::mem::take(intents));
                match then {
                    AfterSave::Perform(a) => {
                        let snap = self.core.snapshot();
                        self.core.after_setup(a, &snap, intents);
                    }
                    AfterSave::Quit => self.ask_to_quit(),
                    AfterSave::Assign(..) => {}
                }
            }
            Dialog::Start => {
                self.start_answered = true;
                self.start_idle = None;
                // A session came in while the box was up (opened from Explorer, say):
                // the answer no longer applies, and the box just goes.
                if self.session_open() || self.start_in_progress() {
                    log_info("Start box answered while a session was opening or open: answer ignored");
                } else {
                    match i {
                        // An untitled session without tiles may still have work in it.
                        0 => self.request_from_ui(PendingAction::New, intents),
                        1 => self.core.files.request(Purpose::Open(None)),
                        _ => self.quit_after_apply(),
                    }
                }
            }
            Dialog::AudioFiles => {
                self.ask_audio = false;
                if let Some(ns) = &mut self.core.prompts.new_session {
                    ns.convert_to_wav = i == 1;
                    self.create_new_session(intents);
                }
            }
            Dialog::Relink => {
                // Locate… opens the Open panel for the first missing file; whatever is
                // still missing after it stays in the alerts (Locate file… comes back here).
                self.relink = false;
                let snap = self.core.snapshot();
                if i == 0
                    && let Some(a) = snap.missing.first()
                {
                    self.locate(&snap, *a);
                }
            }
            _ => self.dialog_button(i, intents),
        }
    }

    fn dialog_button(&mut self, idx: usize, intents: &mut Vec<Intent>) {
        let Some(d) = self.dialog else { return };
        let snap = self.core.snapshot();
        let p = &mut self.core.prompts;
        match (d, idx) {
            (Dialog::Error, _) => p.error = None,
            (Dialog::ConfirmClose, 0) => {
                log_info("unsaved changes question answered: save");
                self.confirm_close = false;
                // Quits once it is safely written (`tick`), and not if that fails.
                self.core.save_first(AfterSave::Quit, &snap, intents);
            }
            (Dialog::ConfirmClose, 2) => {
                log_info("unsaved changes question answered: don't save");
                self.confirm_close = false;
                self.core.discard_on_exit = true;
                self.quit_after_apply();
            }
            (Dialog::ConfirmClose, _) => {
                log_info("unsaved changes question answered: cancel");
                self.confirm_close = false;
            }
            (Dialog::ConfirmQuit, 0) => {
                log_info("quit question answered: quit");
                self.confirm_quit = false;
                self.quit_after_apply();
            }
            (Dialog::ConfirmQuit, _) => {
                log_info("quit question answered: stay");
                self.confirm_quit = false;
            }
            (Dialog::ConfirmChange, i) => {
                if let Some(action) = p.confirm_change.take()
                    && i == 0
                {
                    self.core.close_agreed(action, &snap, intents);
                }
            }
            (Dialog::ConfirmDiscard, i) => {
                let action = p.confirm_discard.take();
                if let Some(action) = action {
                    match i {
                        0 => {
                            // Follows once it is safely written, and not if that
                            // fails, so the changes are still there.
                            self.core
                                .save_first(AfterSave::Perform(action), &snap, intents);
                        }
                        2 => self.core.leave_unsaved(action, intents),
                        _ => {}
                    }
                }
            }
            (Dialog::ImportChoice, i) => {
                if let Some(choice) = p.import_choice.take() {
                    match i {
                        0 => self.core.import_into_current(choice.file),
                        2 => self.core.import_as_new(choice, &snap, intents),
                        _ => {}
                    }
                }
            }
            // The Save panel answers these (save_chosen, alert_answer).
            (Dialog::NewSession | Dialog::AudioFiles | Dialog::Start | Dialog::SetupClose, _) => {}
            (Dialog::Relink, _) => self.relink = false,
            (Dialog::VolumeLow, i) => match i {
                0 => self.core.set_full_volume(),
                2 => {
                    p.volume_low = None;
                    self.core.prefs.skip_volume_check = true;
                    self.core.save_prefs();
                }
                _ => p.volume_low = None,
            },
            (Dialog::About, i) => {
                self.about = false;
                if i == 1 {
                    open_acknowledgements();
                }
            }
            (Dialog::ClearLog, i) => {
                self.clear_log = false;
                if i == 0 {
                    self.lock().clear_log();
                    let snap = self.core.snapshot();
                    if let Some(l) = &mut self.playout_log {
                        l.cleared(&self.core, &snap);
                    }
                }
            }
            (Dialog::CleanUp, i) => {
                if let Some(files) = self.clean_up.take()
                    && i == 0
                {
                    let n = files.len();
                    log_info(&format!("unused audio files: moving {n} to the Recycle Bin (asked)"));
                    // Windows' question (a file too big for the Recycle Bin) sits on
                    // Session Settings, never disabling the cart wall.
                    let owner = self
                        .session_settings
                        .as_ref()
                        .map_or(0, |s| window::hwnd(s.win.window()));
                    self.core
                        .recycle_unused(files.into_iter().map(|(p, _)| p).collect(), owner);
                }
            }
            (Dialog::DeleteGroup, i) => {
                if let Some(id) = self.delete_group.take()
                    && i == 0
                    && self.settings.is_some()
                {
                    intents.push(Intent::RemoveGroup(id));
                }
            }
            (Dialog::DeletePage, i) => {
                if let Some(at) = self.delete_page.take()
                    && i == 0
                    && let Some(p) = self.page_now(at)
                {
                    intents.push(Intent::RemovePage(p));
                }
            }
            (Dialog::Recover, _) => {}
        }
    }

    fn dialog_row(&mut self, row: usize, action: usize, _intents: &mut Vec<Intent>) {
        match self.dialog {
            Some(Dialog::Recover) => {
                let snap = self.core.snapshot();
                self.core.answer_recover(row, action == 0, &snap);
            }
            Some(Dialog::Relink) => {
                let snap = self.core.snapshot();
                if let Some(a) = snap.missing.get(row) {
                    self.files.request(Purpose::Relink(*a));
                }
            }
            _ => {}
        }
    }

    /// The window is to close: whether it stays for now, as something is asked or waited for.
    fn close_requested(&mut self) -> bool {
        // A job still running (converting to WAV, copying files) finishes first: its
        // files would otherwise be made but not in the saved session, and made again
        // when it next opens. Its progress stays shown and it can be cancelled.
        // Asked again meanwhile: closing goes ahead now (a job that never ends, a
        // share that stopped answering, must not keep Bubble open).
        if let Some(label) = self.core.waited_job().filter(|_| !self.allow_close) {
            if self.quit_after_job {
                log_info(&format!(
                    "close requested again while \"{}\" runs: closing now",
                    label
                ));
                self.core.cancel_jobs();
            } else {
                log_info(&format!(
                    "close requested while \"{}\" runs: closing once it is done",
                    label
                ));
                self.quit_after_job = true;
                self.core.closing_after_job = Some(label);
                self.tick();
                return true;
            }
        }
        if !self.allow_close {
            self.quit_after_job = false;
            self.core.closing_after_job = None;
            self.core.newer_choice();
            self.ask_to_quit();
            self.tick();
            true
        } else {
            self.on_exit();
            false
        }
    }

    /// Quitting is waiting for a job, asked about or agreed: Bubble starts nothing by itself
    /// that changes the session.
    fn on_the_way_out(&self) -> bool {
        self.quit_after_job
            || self.confirm_close
            || self.confirm_quit
            || self.quit_asks_setup()
            || self.allow_close
    }

    /// Quitting was asked for, and Tile setup's edits are asked about first.
    fn quit_asks_setup(&self) -> bool {
        matches!(self.core.prompts.confirm_setup, Some(AfterSave::Quit))
    }

    /// Whether Tile setup's close question is up, or is to be.
    fn setup_asked(&self) -> bool {
        self.setup_close_ask || self.core.prompts.confirm_setup.is_some()
    }

    /// Quitting is always asked about: the save question when something is unsaved.
    fn ask_to_quit(&mut self) {
        // What was typed in Tile setup has its own question, and then this one.
        let edited = self.setup_edited();
        self.core.tile_setup_edited(edited);
        if self.core.ask_about_setup(AfterSave::Quit) {
            return;
        }
        // Edits still on their way in (a slow folder being checked) count as unsaved.
        let dirty = self.lock().is_dirty() || self.core.has_unapplied_work();
        if dirty {
            log_info("close requested: asking about unsaved changes");
            self.confirm_close = true;
        } else {
            // Nothing to save, but quitting is still asked: a show may be on.
            log_info("close requested: asking whether to quit");
            self.confirm_quit = true;
        }
    }

    /// Quits once this callback's intents (a save) are applied.
    fn quit_after_apply(&mut self) {
        self.allow_close = true;
        let w = self.ui.clone();
        slint::Timer::single_shot(Duration::from_millis(1), move || {
            if let Some(ui) = w.upgrade() {
                ui.window()
                    .dispatch_event(slint::platform::WindowEvent::CloseRequested);
            }
        });
    }

    // ---- the window ----

    fn track_place(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        // Opening maximised (Windows): the place it opens at is not the one to keep.
        if window::restore_pending() {
            return;
        }
        let Some(mut p) = window::place(&ui) else { return };
        // A window whose frame is exactly the screen's work area without being
        // maximised is one Windows has stretched over it (tablet posture, keyboard cover
        // off): kept as maximised, so the size to restore to stays the last real one,
        // not the whole screen (B-065).
        if !p.maximized && window::stretched_over_screen(&ui) {
            p.maximized = true;
        }
        if self.place.update(&mut self.core, p) {
            self.core.save_prefs();
        }
    }

    /// Repaints the whole window twice. After a minimise and restore the software
    /// renderer otherwise kept stale areas (seen on Windows with the prototype).
    fn full_redraw(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_redraw_nonce(ui.get_redraw_nonce() + 1);
        let w = self.ui.clone();
        slint::Timer::single_shot(Duration::from_millis(60), move || {
            if let Some(ui) = w.upgrade() {
                ui.set_redraw_nonce(ui.get_redraw_nonce() + 1);
            }
        });
    }

    /// The screen is back on (Windows): what was drawn while it was off may never have
    /// reached it, and the windows stayed white until something changed in them (B-266).
    /// All are drawn again at once, and a few times more in case that was too early.
    #[cfg(any(windows, test))]
    fn draw_after_screen_off(&mut self, why: &str) {
        let windows = self.draw_all_again();
        log_info(&format!("{why}: drawing Bubble's windows again ({windows} open)"));
        for ms in [300, 1000, 3000] {
            let me = self.me.clone();
            slint::Timer::single_shot(Duration::from_millis(ms), move || {
                if let Some(app) = me.upgrade() {
                    with(&app, |a| {
                        a.draw_all_again();
                    });
                }
            });
        }
    }

    /// Draws every open window again; how many there are.
    #[cfg(any(windows, test))]
    fn draw_all_again(&mut self) -> usize {
        self.full_redraw();
        let tools = (self.setup.iter().map(|s| s.win.window()))
            .chain(self.settings.iter().map(|s| s.win.window()))
            .chain(self.playout_log.iter().map(|l| l.win.window()))
            .chain(self.speed_bars.iter().map(|b| b.win.window()));
        // One asked of a hidden window would stay waiting, and block later ones.
        1 + tools.filter(|w| w.is_visible()).map(|w| w.request_redraw()).count()
    }

    /// Apart from playing carts: how soon the next update is needed (loading, a job,
    /// the MIDI light, a window place to save), else the idle second.
    fn other_wake(&self, snap: &Snapshot) -> Duration {
        if snap.pending > 0
            || self.core.has_jobs()
            || self.core.is_preparing()
            || self.core.opening.is_some()
            || self.picker.is_open()
        {
            BUSY
        } else if self.core.midi.active_recently(150) {
            // Clears the MIDI activity light.
            Duration::from_millis(200)
        } else if self.place.pending() {
            Duration::from_millis(500)
        } else {
            IDLE
        }
    }

    /// While carts play: how long until something shown changes. A countdown shows
    /// whole seconds, so it changes once a second; a bar or dial moves a step at a
    /// time; a cart turns red at the ending warning and stops at its end. The update
    /// is timed for just after the next of those (one a second with the countdown
    /// only, where it was 30). Triggers, MIDI and jobs wake it at once as before.
    /// Things that move all the time keep the steady rate: Cart Setup (meters and
    /// playhead), quick edit, a Speed Bar, a fade, a speed change.
    fn playing_wake(&self, snap: &Snapshot) -> Duration {
        if self.setup.is_some() || self.quick_edit.is_some() || !self.speed_bars.is_empty() {
            return PLAYING;
        }
        let warn = self.core.prefs.ending_warning();
        let mut next = IDLE.as_secs_f32();
        let mut steps_next = f32::INFINITY;
        // Only the carts on the page shown: starts and ends elsewhere come as events.
        for (id, rt) in self.ids.iter().flatten().filter_map(|id| snap.runtime.get(id).map(|rt| (id, rt))) {
            match rt.state {
                Cs::Playing => {}
                Cs::Stopping => return PLAYING,
                _ => continue,
            }
            // Paused in Cart Setup: nothing moves.
            if rt.speed < 0.005 {
                continue;
            }
            let set = snap.project.cart(*id).map_or(1.0, |c| c.speed);
            if rt.slowed || (rt.speed - set).abs() > 0.005 {
                return PLAYING;
            }
            let (exact, step) = time_to_change(rt, self.progress_steps, warn);
            next = next.min(exact);
            steps_next = steps_next.min(step);
        }
        // Bar and dial steps share a steady 33 ms beat, so several carts' next pixels
        // are drawn in one frame, not one frame each.
        if steps_next.is_finite() {
            static BEAT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            let beat = PLAYING.as_secs_f64();
            let phase = BEAT.get_or_init(Instant::now).elapsed().as_secs_f64() % beat;
            let wait = ((phase + steps_next as f64) / beat).ceil() * beat - phase;
            next = next.min(wait as f32);
        }
        // The Playout Log's playing rows count up on each wall-clock second.
        if self.playout_log.is_some() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            next = next.min(1.0 - now.subsec_nanos() as f32 / 1e9);
        }
        // A few milliseconds after the change, so it has happened when this looks.
        // Never more often than the steady rate (a cart held still, in its play delay
        // or with its output lost, would otherwise give the same tiny wait each time).
        Duration::from_secs_f32((next + 0.003).clamp(PLAYING.as_secs_f32(), IDLE.as_secs_f32()))
    }

    /// Files dragged over a page tab other than the one shown: held there for a moment,
    /// that page comes to the front, as folders open under a drag in Explorer and
    /// Finder. Not while the window is blocked (Cart Setup open) or a session is
    /// loading, as a click would not.
    fn drag_over_tabs(&mut self, ui: &MainWindow, snap: &Snapshot, intents: &mut Vec<Intent>) {
        const HOLD: Duration = Duration::from_millis(500);
        let tab = (self.drag_hover
            && !ui.get_blocked()
            && self.takes_drops()
            && !self.core.session_loading())
            .then(|| window::pointer_in_window(ui))
            .flatten()
            .map(|(x, y)| ui.invoke_tab_at(x, y))
            .and_then(|t| usize::try_from(t).ok())
            .filter(|&t| t != snap.page && t < snap.project.pages.len());
        self.drag_tab = match (tab, self.drag_tab) {
            (Some(t), Some((held, since))) if t == held => {
                if since.elapsed() >= HOLD {
                    log_info(&format!("files held over page tab {}: shown", t + 1));
                    // As a click on the tab would: it lands outside quick edit.
                    if self.quick_edit.is_some() {
                        self.close_quick_edit();
                    }
                    intents.push(Intent::SetPage(t));
                    None
                } else {
                    Some((held, since))
                }
            }
            (Some(t), _) => Some((t, Instant::now())),
            (None, _) => None,
        };
    }

    /// Files dropped from Finder or Explorer: a session opens (or imports); audio is
    /// assigned from the cell under the pointer, or the first empty cell: of the page
    /// whose tab it is dropped on, else of the page shown.
    fn finish_drop(&mut self, intents: &mut Vec<Intent>) {
        let at = self.ui.upgrade().and_then(|ui| window::pointer_in_window(&ui));
        self.finish_drop_at(at, intents);
    }

    /// The same, with the point in the window they are dropped at, if it is known.
    fn finish_drop_at(&mut self, at: Option<(f32, f32)>, intents: &mut Vec<Intent>) {
        self.drag_hover = false;
        self.drag_tab = None;
        let dropped = std::mem::take(&mut self.drops);
        if self.core.session_loading() {
            return;
        }
        if dropped.is_empty() {
            return;
        }
        if !self.takes_drops() {
            log_info("files dropped while the main window is off: not taken");
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        if at.is_some_and(|(x, y)| ui.invoke_on_alert_list(x, y)) {
            log_info("files dropped on the list of alerts: not taken");
            return;
        }
        let snap = self.core.snapshot();
        let ext_in = |p: &PathBuf, list: &[&str]| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
        };
        if let Some(p) = dropped.iter().find(|p| ext_in(p, OPEN_EXTS)) {
            self.core.open_any(p.clone(), &snap, intents);
            return;
        }
        let mut files: Vec<PathBuf> = dropped
            .into_iter()
            .filter(|p| ext_in(p, AUDIO_EXTS))
            .collect();
        files.sort();
        if files.is_empty() {
            return;
        }
        let target = at
            .map(|at| drop_cell(&ui, at))
            .and_then(|idx| self.cell_pos(idx));
        // On a page tab: that page's first empty cells (not while the window is blocked,
        // where a click on a tab does nothing either).
        let page = at
            .filter(|_| !ui.get_blocked())
            .map(|(x, y)| ui.invoke_tab_at(x, y))
            .and_then(|t| usize::try_from(t).ok())
            .filter(|&t| t < snap.project.pages.len())
            .unwrap_or(snap.page);
        log_info(&format!(
            "{} file(s) dropped at {at:?}: cell {target:?}, page {}",
            files.len(),
            page + 1
        ));
        match target.or_else(|| first_empty_cell(&snap.project, page)) {
            Some((p, r, c)) => self.core.assign_into_session(p, r, c, files),
            None => self.core.prompts.error = Some("This page is full.".into()),
        }
    }

    fn on_exit(&mut self) {
        // Quitting may wait on edits being kept: not a stall.
        crate::stall::stop();
        // Slint runs until the last window has gone: every one of Bubble's closes too.
        if let Some(s) = self.setup.take() {
            let _ = s.win.hide();
        }
        if let Some(s) = self.settings.take() {
            let _ = s.win.hide();
        }
        if let Some(s) = self.session_settings.take() {
            let _ = s.win.hide();
        }
        if let Some(l) = self.playout_log.take() {
            let _ = l.win.hide();
        }
        for b in self.speed_bars.drain(..) {
            let _ = b.win.hide();
        }
        if self.exited {
            return;
        }
        self.exited = true;
        if let Some(ui) = self.ui.upgrade()
            && let Some(p) = window::place(&ui)
        {
            self.place.update(&mut self.core, p);
        }
        if self.place.pending() {
            self.core.save_prefs();
        }
        // Work still waiting on a slow folder gets a moment to land: edits, so they are
        // in the autosave, and a New Session, so its folder is not left without its file.
        // This holds for "Don't save" too. Whatever is left after that is logged. The
        // main window goes first (the others closed above), so quitting does not look
        // frozen while it waits (B-009).
        if self.core.has_unapplied_work()
            && let Some(ui) = self.ui.upgrade()
        {
            let _ = ui.hide();
        }
        self.core.settle(Duration::from_secs(4));
        if self.core.discard_on_exit {
            self.core.remove_autosave();
        } else {
            if self.core.has_unapplied_work() {
                log_info("quitting with edits still waiting on the disk");
            }
            self.core.write_autosave();
        }
        self.core.finish_writes();
    }
}

/// Replaces only the rows that changed (all of them if the length changed).
/// Seconds until a playing cart's tile next changes, as (the countdown's next whole
/// second, shown rounded up as `fmt_clock` does, or the ending warning `warn` seconds
/// before the end, or the end; its bar or dial's next step, `steps` of them, infinite
/// when not drawn). Times are at the cart's current speed, as the countdown is.
fn time_to_change(rt: &bubble_control::CartRuntime, steps: u32, warn: f32) -> (f32, f32) {
    let left = rt.remaining_s.max(0.0);
    // The countdown shows ceil(left − 1 ms): it changes when that crosses a whole second.
    let t = (left - 1e-3).max(0.0);
    let mut next = if t > 0.0 { t - t.floor() } else { left };
    if next <= 0.0 {
        next = 1.0;
    }
    next = next.min(left);
    if left > warn {
        next = next.min(left - warn);
    }
    let mut step = f32::INFINITY;
    if steps > 0 && rt.duration_s > 0.0 {
        let n = steps as f32;
        let p = rt.progress.clamp(0.0, 1.0);
        // Progress is rounded to the nearest step: the next one shows half way past.
        let boundary = ((p * n + 0.5).floor() + 0.5) / n;
        step = ((boundary - p) * rt.duration_s).max(0.0);
    }
    (next.max(0.0), step)
}

/// Makes the list of alerts as long as it is to be at the end that moves, for [`sync`] to
/// fill in: what is drawn under the pointer stays there, so a press on it that was begun
/// is not lost when a row comes or goes.
fn keep_places(model: &VecModel<AlertRow>, len: usize, side: Open) {
    let end = |len: usize| if side == Open::Upwards { 0 } else { len };
    while model.row_count() > len {
        model.remove(end(model.row_count() - 1));
    }
    while model.row_count() < len {
        model.insert(end(model.row_count()), AlertRow::default());
    }
}

fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, r) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&r) {
            model.set_row_data(i, r);
        }
    }
}

const USER_GUIDE: &str = "https://github.com/amsound/BubbleWorks/blob/main/docs/user-guide.md";

/// The licences file that comes with every download, beside BubbleWorks.exe or BubbleWorks.app;
/// the list on the web when it is not there (a build from source).
fn open_acknowledgements() {
    const FILE: &str = "THIRD-PARTY-LICENSES.txt";
    let exe = std::env::current_exe().ok();
    // BubbleWorks.exe's folder; BubbleWorks.app/Contents/MacOS/BubbleWorks → the app's folder.
    let dir = exe.as_deref().and_then(|e| {
        if cfg!(target_os = "macos") {
            e.ancestors().nth(4)
        } else {
            e.parent()
        }
    });
    match dir.map(|d| d.join(FILE)).filter(|f| f.is_file()) {
        Some(f) => bubble_core::dialogs::open(&f.to_string_lossy()),
        None => bubble_core::dialogs::open(
            "https://github.com/amsound/BubbleWorks/blob/main/docs/acknowledgements.md",
        ),
    }
}

/// The unused audio files row: "12 files, 340 MB (3 kept for backups)", "Counting…" or "None",
/// or why it is not known, and whether
/// Clean up… has anything to do.
fn unused_text(state: Option<&UnusedState>) -> (String, bool) {
    match state {
        None | Some(UnusedState::Counting) => ("Counting\u{2026}".into(), false),
        Some(UnusedState::Counted(u)) if u.files.is_empty() => {
            (format!("None{}", for_backups(u)), false)
        }
        Some(UnusedState::Counted(u)) => {
            let n = u.files.len();
            let what = if n == 1 { "file" } else { "files" };
            (format!("{n} {what}, {}{}", size_text(u.bytes), for_backups(u)), true)
        }
        // What could not be read is said whole: nothing is offered.
        Some(UnusedState::Failed(e)) => {
            (e.lines().next().unwrap_or_default().trim_end_matches(':').into(), false)
        }
    }
}

/// Said after the unused files: how many more stay because a backup uses them.
fn for_backups(u: &bubble_core::app::cleanup::Unused) -> String {
    match u.for_backups {
        0 => String::new(),
        n => format!(" ({n} kept for backups)"),
    }
}

/// A file size as people read it: "820 KB", "4.2 MB", "340 MB", "1.3 GB".
fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    let (v, unit) = if b >= 1e9 {
        (b / 1e9, "GB")
    } else if b >= 1e6 {
        (b / 1e6, "MB")
    } else {
        (b / 1e3, "KB")
    };
    if v < 10.0 && unit != "KB" {
        format!("{v:.1} {unit}")
    } else {
        format!("{:.0} {unit}", v.max(if bytes > 0 { 1.0 } else { 0.0 }))
    }
}

#[cfg(test)]
mod alert_tests;
#[cfg(test)]
mod leave_tests;
#[cfg(test)]
mod page_menu_tests;
#[cfg(test)]
mod quick_edit_tests;
#[cfg(test)]
mod screen_tests;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod setup_tests;
#[cfg(test)]
mod start_tests;
#[cfg(test)]
mod menu_tests;
#[cfg(all(test, target_os = "macos"))]
pub(crate) mod menu_bar_tests;

#[cfg(test)]
mod wake_tests {
    use super::{sentences, time_to_change, will_stop};
    use bubble_control::{CartRuntime, CartState};

    fn rt(remaining: f32, duration: f32) -> CartRuntime {
        CartRuntime {
            state: CartState::Playing,
            remaining_s: remaining,
            duration_s: duration,
            progress: 1.0 - remaining / duration,
            speed: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn a_question_says_which_tiles_stop_only_when_some_play() {
        let (next, lost) = ("Next.".to_string(), "Lost.".to_string());
        assert_eq!(sentences(&[String::new(), will_stop(0), String::new()]), "");
        assert_eq!(sentences(&[next.clone(), will_stop(0), lost.clone()]), "Next. Lost.");
        assert_eq!(
            sentences(&[next, will_stop(1), String::new()]),
            "Next. 1 tile is playing and will stop."
        );
        assert_eq!(
            sentences(&[String::new(), will_stop(3), lost]),
            "3 tiles are playing and will stop. Lost."
        );
    }

    #[test]
    fn countdown_wakes_just_as_its_second_changes() {
        // 12.4 s left shows 13; it shows 12 once 12.001 s are left, 0.399 s from now.
        let (t, step) = time_to_change(&rt(12.4, 60.0), 0, 3.0);
        assert!((t - 0.399).abs() < 1e-3, "{t}");
        // No bar or dial drawn: no step to wait for.
        assert!(step.is_infinite());
        // Never longer than a second, even right on a change.
        assert!(time_to_change(&rt(12.001, 60.0), 0, 3.0).0 <= 1.0);
    }

    #[test]
    fn the_ending_warning_and_the_end_come_first_when_sooner() {
        // 2.7 s left with a 2.5 s warning: red in 0.2 s, before the next second (0.7 s).
        let t = time_to_change(&rt(2.7, 60.0), 0, 2.5).0;
        assert!((t - 0.2).abs() < 1e-3, "{t}");
        // Nearly over: it wakes for the end.
        assert!(time_to_change(&rt(0.0005, 60.0), 0, 3.0).0 <= 0.0005 + 1e-6);
    }

    #[test]
    fn a_bar_wakes_for_its_next_pixel() {
        // A 100 s cart on a 500-pixel bar: a pixel every 0.2 s, so never more than that.
        let t = time_to_change(&rt(50.05, 100.0), 500, 3.0).1;
        assert!(t <= 0.2 + 1e-3, "{t}");
        assert!(t > 0.0);
    }
}
