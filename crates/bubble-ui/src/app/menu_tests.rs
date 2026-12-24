//! The menus with the app itself and nothing shown: an open menu's rows stay where they are
//! on Windows (B-146), and a Mac's menus go off with the main window (B-143). Each in a process of its own: whether a menu is open is the process's.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bubble_control::Controller;
use bubble_core::Intent;
use bubble_core::menu::Cmd;
use i_slint_backend_winit::DrawTrouble;
use slint::{ComponentHandle, Model};

use super::App;
use super::setup_tests::{app, tick_until};
use crate::{MainWindow, own_process, window};

/// The app with a session open, updated only when something wakes it.
struct Running {
    app: Rc<RefCell<App>>,
    ui: MainWindow,
    _dir: tempfile::TempDir,
    woken: Arc<AtomicBool>,
}

impl Running {
    fn new() -> Self {
        let (mut app, ui, dir) = app();
        let at = dir.path().join("Show.bubble");
        bubble_project::io::save(&mut Controller::new_project("Show"), &at).unwrap();
        app.started = true;
        app.apply_intents(vec![Intent::Open(at)]);
        tick_until(&mut app, "the session", |a| a.lock().path().is_some() && !a.core.session_loading());
        // Opening it made a backup, which has come into the list.
        tick_until(&mut app, "its backup", |a| !a.core.backup_versions.is_empty());
        let woken = Arc::new(AtomicBool::new(false));
        let w = woken.clone();
        app.core.repaint = Arc::new(move || w.store(true, Ordering::Relaxed));
        let r = Running { app: Rc::new(RefCell::new(app)), ui, _dir: dir, woken };
        r.versions(&[11, 10]);
        r.tick();
        assert_eq!(r.rows(), [11, 10]);
        r
    }

    fn tick(&self) {
        self.app.borrow_mut().tick();
    }

    /// The session's backups, by the hour they were made, newest first.
    fn versions(&self, hours: &[i8]) {
        let version = |h: &i8| (file(*h), jiff::civil::date(2026, 1, 5).at(*h, 0, 0, 0));
        self.app.borrow_mut().core.backup_versions = hours.iter().map(version).collect();
    }

    /// What a click on each row of the backup list restores. Its title says the same hour.
    fn rows(&self) -> Vec<i8> {
        let app = self.app.borrow();
        let list = self
            .ui
            .get_menus()
            .iter()
            .flat_map(|top| top.slots.iter().collect::<Vec<_>>())
            .find(|slot| slot.sub_title.to_lowercase().contains("backup"))
            .expect("the backup list");
        list.sub
            .iter()
            .map(|row| {
                let hour = (0..24)
                    .find(|h| app.menu_cmds[row.id as usize] == Cmd::RestoreBackup(file(*h)))
                    .unwrap_or_else(|| panic!("{} is no backup: {:?}", row.title, app.menu_cmds[row.id as usize]));
                assert!(row.title.contains(&format!("{hour}:00")), "{} restores {hour}:00", row.title);
                hour
            })
            .collect()
    }

    /// Bubble goes on for this long, or until `done`.
    fn run(&self, ms: u64, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until && !done() {
            slint::platform::update_timers_and_animations();
            if self.woken.swap(false, Ordering::Relaxed) {
                self.tick();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Runs until a menu now closed lets the rows change, and checks it took its time.
    fn change_after_closing(&self, rows: &[i8]) {
        let closed = Instant::now();
        window::menu_closed();
        // Bubble is updated at once, as it is all the time while something plays.
        self.tick();
        self.run(10_000, || self.rows() == rows);
        assert_eq!(self.rows(), rows, "the menus were never changed");
        assert!(closed.elapsed() >= Duration::from_millis(95), "a click may have been on its way");
    }
}

fn file(hour: i8) -> PathBuf {
    PathBuf::from(format!("made at {hour}"))
}

#[test]
fn an_open_menus_rows_stay_until_it_has_closed() {
    if !own_process::is_here() {
        return;
    }
    let r = Running::new();
    window::menu_opened();
    // Nothing moved: a mark changes in the open menu.
    let marks = |r: &Running| -> Vec<bool> {
        let menus = r.ui.get_menus();
        let items = menus.iter().flat_map(|t| t.slots.iter().collect::<Vec<_>>());
        items.flat_map(|s| s.items.iter().collect::<Vec<_>>()).map(|i| i.checked).collect()
    };
    let before = marks(&r);
    let mode = r.app.borrow().edit_mode;
    r.app.borrow_mut().edit_mode = !mode;
    r.tick();
    assert_ne!(marks(&r), before);
    // A backup is made: every row would move down under the pointer.
    r.versions(&[12, 11]);
    r.tick();
    r.run(400, || false);
    assert_eq!(r.rows(), [11, 10]);
    r.change_after_closing(&[12, 11]);
    // With no menu open there is no wait.
    r.versions(&[13, 12]);
    r.tick();
    assert_eq!(r.rows(), [13, 12]);
}

/// Should Windows never say that a menu closed, the rows wait (each still does what it says)
/// until the next menu closes.
#[test]
fn a_menu_never_said_to_close_holds_the_rows_until_the_next_one_does() {
    if !own_process::is_here() {
        return;
    }
    let r = Running::new();
    window::menu_opened();
    r.versions(&[12, 11]);
    r.tick();
    r.run(2_000, || false);
    assert_eq!(r.rows(), [11, 10]);
    window::menu_opened();
    r.change_after_closing(&[12, 11]);
}

/// The one known way for it to happen: the window goes, and its open menu with it, when its
/// graphics are made again.
#[test]
fn a_menu_gone_with_its_window_does_not_hold_the_rows() {
    if !own_process::is_here() {
        return;
    }
    let r = Running::new();
    super::display::install(&r.app, &r.ui);
    window::menu_opened();
    r.versions(&[12, 11]);
    r.tick();
    assert_eq!(r.rows(), [11, 10]);
    let main = std::ptr::from_ref(r.ui.window()) as usize;
    r.app.borrow_mut().display_trouble(main, DrawTrouble::Recreated);
    r.run(10_000, || r.rows() == [12, 11]);
    assert_eq!(r.rows(), [12, 11]);
}

/// Bubble with its menus wired, a tile chosen in Edit mode and something to undo, so that
/// nearly every item is on.
fn editing() -> (Running, uuid::Uuid) {
    let r = Running::new();
    super::wire(&r.ui, &r.app);
    // As in `run`: the callbacks of the windows opened later find the app by it.
    r.app.borrow_mut().me = Rc::downgrade(&r.app);
    let file = r._dir.path().join("a.wav");
    super::setup_tests::wav(&file, 4800);
    let id = {
        let mut a = r.app.borrow_mut();
        a.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
        a.core.settle(Duration::from_secs(10));
        let id = a.lock().project().carts().next().expect("the tile").1.cart.id;
        a.edit_mode = true;
        a.selected = Some(id);
        a.command(Cmd::Copy, &mut Vec::new());
        id
    };
    r.tick();
    (r, id)
}

impl Running {
    /// Every item that is on, by its command.
    fn on(&self) -> Vec<Cmd> {
        let app = self.app.borrow();
        let menus = self.ui.get_menus();
        let slots = menus.iter().flat_map(|t| t.slots.iter().collect::<Vec<_>>());
        slots
            .flat_map(|s| s.items.iter().chain(s.sub.iter()).collect::<Vec<_>>())
            .filter(|i| i.enabled && i.id >= 0)
            .map(|i| app.menu_cmds[i.id as usize].clone())
            .collect()
    }

    /// Chooses an item, whether or not it is on.
    fn choose(&self, cmd: &Cmd) {
        let id = self.app.borrow().menu_cmds.iter().position(|c| c == cmd).expect("no such item");
        self.ui.invoke_menu_activated(id as i32);
    }

    /// The items on now: only these on a Mac, all that were on before elsewhere (Windows turns
    /// the main window off with them).
    fn expect(&self, what: &str, before: &[Cmd], mac: &[Cmd]) {
        self.tick();
        let now = self.on();
        assert_eq!(now, if cfg!(target_os = "macos") { mac } else { before }, "{what}");
    }

    /// Chooses every item that changes the session, and checks on a Mac that none did.
    fn nothing_changes(&self, what: &str) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let state = || {
            let a = self.app.borrow();
            let c = a.lock();
            (c.project().clone(), c.path().map(PathBuf::from), a.edit_mode, a.core.prefs.bar_top)
        };
        let before = state();
        for cmd in [
            Cmd::Undo,
            Cmd::Cut,
            Cmd::Paste,
            Cmd::DuplicateCart,
            Cmd::ClearCart,
            Cmd::AddPage,
            Cmd::PastePage,
            Cmd::ClearPage,
            Cmd::RemovePage,
            Cmd::GridSize(4, 4),
            Cmd::ToggleEditMode,
            Cmd::BarTop(true),
            Cmd::New,
            Cmd::Open,
            Cmd::CloseSession,
            Cmd::SaveAs,
            Cmd::StopAll,
            Cmd::StopPage,
            Cmd::StopAllNow,
        ] {
            self.choose(&cmd);
            assert!(state() == before, "{what}: {cmd:?} went through");
        }
        let a = self.app.borrow();
        assert!(a.delete_page.is_none() && a.core.prompts.new_session.is_none(), "{what}: asked");
        assert!(a.core.prompts.confirm_discard.is_none() && !a.core.files.in_progress(), "{what}: asked");
    }
}

const EDITS: [Cmd; 5] = [Cmd::Undo, Cmd::Redo, Cmd::Cut, Cmd::Copy, Cmd::Paste];

/// The window of Bubble's that has the keyboard, or none.
fn key(w: Option<&slint::Window>) {
    window::TEST_KEY.set(Some(w.map_or(0, |w| std::ptr::from_ref(w) as usize)));
}

#[test]
fn a_macs_menus_leave_the_session_alone_under_tile_setup() {
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let before = r.on();
    for cmd in [Cmd::Save, Cmd::Undo, Cmd::Cut, Cmd::Paste, Cmd::AddPage, Cmd::AudioSetup] {
        assert!(before.contains(&cmd), "{cmd:?} is off to begin with");
    }
    r.app.borrow_mut().open_setup(id);
    // The main window clicked, which a Mac lets come to the front.
    key(Some(r.ui.window()));
    r.expect("the main window in front", &before, &[]);
    r.nothing_changes("the main window in front");
    let win = r.app.borrow().setup.as_ref().expect("Tile setup").win.clone_strong();
    key(Some(win.window()));
    r.expect("Tile setup in front", &before, &[]);
    r.nothing_changes("Tile setup in front");
    assert!(r.app.borrow().setup.is_some(), "a menu item closed Tile setup");
    r.app.borrow_mut().close_setup(false, &mut Vec::new());
    key(None);
    r.tick();
    assert_eq!(r.on(), before, "the menus did not come back");
}

#[test]
fn a_macs_menus_leave_the_session_alone_under_settings() {
    if !own_process::is_here() {
        return;
    }
    let (r, _) = editing();
    let before = r.on();
    r.app.borrow_mut().open_settings(None);
    let win = r.app.borrow().settings.as_ref().expect("Settings").win.clone_strong();
    key(None);
    r.expect("no window in front", &before, &[]);
    r.nothing_changes("no window in front");
    // A field in Settings has the Edit commands while it is typed in.
    key(Some(win.window()));
    win.global::<crate::TextCommand>().set_typing(true);
    r.expect("typing in Settings", &before, &EDITS);
    if cfg!(target_os = "macos") {
        let project = r.app.borrow().lock().project().clone();
        r.choose(&Cmd::Paste);
        assert_eq!(win.global::<crate::TextCommand>().get_name(), "paste");
        assert!(*r.app.borrow().lock().project() == project, "pasted into the session");
    }
    r.app.borrow_mut().close_tool(false);
    key(None);
    r.tick();
    assert_eq!(r.on(), before, "the menus did not come back");
}

#[test]
fn a_macs_menus_leave_the_session_alone_under_a_question_or_a_panel() {
    if !own_process::is_here() {
        return;
    }
    let (r, _) = editing();
    let before = r.on();
    let screen = crate::alerts::Screen::default();
    r.app.borrow_mut().alerts = crate::alerts::Alerts::on(&screen);
    r.app.borrow_mut().confirm_quit = true;
    // Off in the same update that asks.
    r.expect("a question", &before, &[]);
    assert!(screen.title().is_some(), "nothing was asked");
    r.nothing_changes("a question");
    r.app.borrow_mut().confirm_quit = false;
    screen.answer(1);
    r.tick();
    r.tick();
    assert_eq!(r.on(), before, "the menus did not come back after the question");
    r.app.borrow_mut().save_open = true;
    r.expect("a file panel", &before, &EDITS);
    r.nothing_changes("a file panel");
    r.app.borrow_mut().save_open = false;
    r.tick();
    assert_eq!(r.on(), before, "the menus did not come back after the panel");
}

impl Running {
    /// Presses a key as on a Mac, one that Bubble takes, and says what it asked of the session.
    fn press(&self, k: window::MenuKey) -> Vec<Intent> {
        assert_eq!(self.app.borrow().menu_key_goes(k), window::KeyGoes::Taken, "{k:?}");
        let mut i = Vec::new();
        self.app.borrow_mut().take_key(k, &mut i);
        i
    }
}

/// ⌘W with Tile setup or Settings open, and ⌘. with any window but the main one in front: they
/// close that window, never the session. ⌘. does nothing in the main window, and stops nothing
/// anywhere.
#[test]
fn command_w_and_period_close_the_window_in_front() {
    use crate::window::KeyGoes::{Cancel, On, Taken};
    const CLOSE: window::MenuKey = (false, 'w');
    const CANCEL: window::MenuKey = (false, '.');
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let goes = |k| r.app.borrow().menu_key_goes(k);
    let quiet = |i: Vec<Intent>, what: &str| {
        assert!(!i.iter().any(|i| matches!(i, Intent::StopAll(_) | Intent::StopPage(_))), "{what}");
    };
    // With neither open ⌘W is the menu bar's.
    let main = || {
        key(Some(r.ui.window()));
        assert_eq!((goes(CLOSE), goes(CANCEL)), (On, Taken));
        assert!(r.press(CANCEL).is_empty(), "⌘. did something in the main window");
    };
    main();
    for k in [CLOSE, CANCEL] {
        r.app.borrow_mut().open_settings(None);
        let win = r.app.borrow().settings.as_ref().unwrap().win.clone_strong();
        // The system's own window in front: a question or a file panel.
        key(None);
        assert_ne!(goes(k), Taken);
        key(Some(win.window()));
        quiet(r.press(k), "Settings");
        assert!(r.app.borrow().settings.is_none(), "{k:?} did not close Settings");
        r.app.borrow_mut().open_setup(id);
        // The main window clicked under it.
        key(Some(r.ui.window()));
        assert!(r.app.borrow().setup.is_some() && goes(CLOSE) == On);
        assert!(r.press(CANCEL).is_empty() && r.app.borrow().setup.is_some());
        let win = r.app.borrow().setup.as_ref().unwrap().win.clone_strong();
        key(Some(win.window()));
        quiet(r.press(k), "Tile setup");
        assert!(r.app.borrow().setup.is_none(), "{k:?} did not close Tile setup");
        // A Speed Bar and the Playout Log, over Settings and with nothing else open.
        for settings in [true, false] {
            if !settings && k == CLOSE {
                continue;
            }
            if settings {
                r.app.borrow_mut().open_settings(None);
            }
            r.app.borrow_mut().open_speed_bar(id);
            let win = r.app.borrow().speed_bars[0].win.clone_strong();
            key(Some(win.window()));
            quiet(r.press(k), "Speed Bar");
            assert!(r.app.borrow().speed_bars.is_empty(), "{k:?} did not close the Speed Bar");
            r.app.borrow_mut().open_playout_log();
            let win = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
            key(Some(win.window()));
            quiet(r.press(k), "Playout Log");
            assert!(r.app.borrow().playout_log.is_none(), "{k:?} did not close the Playout Log");
            assert_eq!(r.app.borrow().settings.is_some(), settings, "{k:?} closed Settings too");
            r.app.borrow_mut().close_tool(false);
        }
    }
    main();
    key(None);
    assert_eq!(goes(CANCEL), Cancel);
    let a = r.app.borrow();
    assert!(a.lock().path().is_some() && a.core.prompts.confirm_change.is_none(), "the session");
}

/// Ctrl+W in Tile setup closes it as its close button does, from a field too: edits are asked
/// about first. (On a Mac ⌘W is taken before it gets to the window.)
#[test]
fn control_w_closes_tile_setup_and_asks_about_edits() {
    use slint::platform::{Key, WindowEvent};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let project = || r.app.borrow().lock().project().clone();
    let before = project();
    let open = || {
        r.app.borrow_mut().open_setup(id);
        let win = r.app.borrow().setup.as_ref().unwrap().win.clone_strong();
        win.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        win
    };
    let press = |win: &crate::CartSetupWindow, with: &[Key], w: &str| {
        let keys: Vec<slint::SharedString> =
            with.iter().map(|k| (*k).into()).chain([w.into()]).collect();
        for text in keys.iter().cloned() {
            win.window().dispatch_event(WindowEvent::KeyPressed { text });
        }
        for text in keys.into_iter().rev() {
            win.window().dispatch_event(WindowEvent::KeyReleased { text });
        }
    };
    let open_now = || r.app.borrow().setup.is_some();
    // Nothing changed: it goes at once, also with Caps Lock on and from a field.
    for (w, field) in [("w", false), ("W", false), ("w", true)] {
        let win = open();
        if field {
            win.invoke_focus_delay();
            assert!(win.invoke_typing());
        }
        press(&win, &[], w);
        press(&win, &[Key::Control, Key::Shift], w);
        press(&win, &[Key::Control, Key::Alt], w);
        assert!(open_now() && !r.app.borrow().setup_close_ask, "closed without Ctrl+W");
        r.app.borrow_mut().setup.as_mut().unwrap().draft = before.cart(id).unwrap().clone();
        press(&win, &[Key::Control], w);
        assert!(!open_now(), "Ctrl+{w} did not close Tile setup (in a field: {field})");
        assert!(project() == before);
    }
    // Edited: asked first, and still there with the edit.
    let win = open();
    r.app.borrow_mut().setup.as_mut().unwrap().draft.label = "Typed".into();
    press(&win, &[Key::Control], "w");
    assert!(open_now() && r.app.borrow().setup_close_ask, "the edit was not asked about");
    assert_eq!(r.app.borrow().setup.as_ref().unwrap().draft.label, "Typed");
    assert!(project() == before && r.app.borrow().lock().path().is_some());
}

/// ⌘C in the Playout Log copies the rows chosen there, also with Settings open, and never the
/// tile chosen in the main window; in the main window it is the menu bar's.
#[test]
fn command_c_in_the_playout_log_copies_its_rows() {
    use crate::playoutlog::TEST_COPIED;
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    r.app.borrow_mut().apply_intents(vec![Intent::Trigger(id)]);
    r.app.borrow_mut().open_playout_log();
    r.tick();
    let win = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    assert!(win.get_rows().row_count() > 0, "nothing in the log");
    r.app.borrow_mut().clipboard = None;
    for settings in [false, true] {
        if settings {
            r.app.borrow_mut().open_settings(None);
        }
        key(Some(win.window()));
        r.tick();
        TEST_COPIED.take();
        if !settings {
            // No row chosen: nothing is copied, and no tile either.
            assert!(r.press(window::COPY).is_empty());
            assert_eq!(TEST_COPIED.take(), "");
            win.invoke_row_pressed(0, false, false);
        }
        assert!(r.press(window::COPY).is_empty());
        let copied = TEST_COPIED.take();
        assert_eq!(copied.split('\t').count(), 6, "Settings {settings}: {copied:?}");
        assert!(r.app.borrow().clipboard.is_none(), "Settings {settings}: copied the tile");
    }
    r.app.borrow_mut().close_tool(false);
    key(Some(r.ui.window()));
    r.tick();
    assert_eq!(r.app.borrow().menu_key_goes(window::COPY), window::KeyGoes::On);
    r.choose(&Cmd::Copy);
    assert!(r.app.borrow().clipboard.is_some(), "no tile is ever copied");
}

/// Cut, Copy, Paste, Paste Attributes and Duplicate pressed in the Playout Log leave the tile
/// chosen in the main window alone, on Windows and on a Mac (B-233). Undo works from there, and
/// all of them from a Speed Bar and the main window.
#[test]
fn the_edit_shortcuts_in_the_playout_log_leave_the_chosen_tile_alone() {
    use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    r.app.borrow_mut().open_speed_bar(id);
    r.app.borrow_mut().open_playout_log();
    let bar = r.app.borrow().speed_bars[0].win.clone_strong();
    let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    let project = || r.app.borrow().lock().project().clone();
    let before = project();
    // On Windows.
    let held = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    let press = |code, mods| {
        let mut a = r.app.borrow_mut();
        a.mods = mods;
        a.tool_shortcut(code);
        a.mods = ModifiersState::empty();
    };
    key(Some(log.window()));
    r.tick();
    for (code, mods) in [
        (KeyCode::KeyX, held),
        (KeyCode::KeyC, held),
        (KeyCode::KeyV, held),
        (KeyCode::KeyV, held | ModifiersState::SHIFT),
        (KeyCode::KeyD, held),
    ] {
        r.app.borrow_mut().clipboard = None;
        if code == KeyCode::KeyV {
            r.app.borrow_mut().command(Cmd::Copy, &mut Vec::new());
            r.tick();
        }
        let had = r.app.borrow().clipboard.is_some();
        assert!(r.app.borrow().shortcuts.find(code, mods).is_some(), "{code:?} is off");
        press(code, mods);
        assert!(project() == before, "{code:?} in the Playout Log changed the session");
        assert_eq!(r.app.borrow().clipboard.is_some(), had, "{code:?} copied the tile");
    }
    // On a Mac, where the menu bar would have them.
    let goes = |k| r.app.borrow().menu_key_goes(k);
    let keys = [(false, 'x'), (false, 'v'), (true, 'v'), (false, 'd')];
    for k in keys {
        assert!(r.press(k).is_empty(), "{k:?}");
        assert!(project() == before, "{k:?} in the Playout Log changed the session");
    }
    assert_eq!(goes((false, 'z')), window::KeyGoes::On);
    for w in [bar.window(), r.ui.window()] {
        key(Some(w));
        r.tick();
        for k in keys {
            assert_eq!(goes(k), window::KeyGoes::On, "{k:?}");
        }
    }
    // The others work from the log, and these from a Speed Bar.
    let tiles = || project().carts().count();
    key(Some(bar.window()));
    press(KeyCode::KeyD, held);
    assert_eq!(tiles(), 2, "Duplicate from a Speed Bar");
    key(Some(log.window()));
    r.tick();
    press(KeyCode::KeyZ, held);
    assert_eq!(tiles(), 1, "Undo from the Playout Log");
}

/// Quit asks first whichever window of Bubble's is in front, and closes none of them. On a Mac
/// it is off under Tile setup and Settings, as the main window is on Windows, and edits in Tile
/// setup stay.
#[test]
fn quit_asks_whichever_window_is_in_front() {
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let asked = || {
        super::act(&r.app, |a, i| a.menu_command(Cmd::Quit, i));
        let is = || r.app.borrow().confirm_close || r.app.borrow().confirm_quit;
        r.run(200, is);
        let asked = is();
        let mut a = r.app.borrow_mut();
        assert!(!a.allow_close, "it quit without asking");
        (a.confirm_close, a.confirm_quit) = (false, false);
        // The question's answer: stay.
        a.alerts = crate::alerts::Alerts::unseen(|_| {});
        a.alert_for = None;
        asked
    };
    r.app.borrow_mut().open_speed_bar(id);
    r.app.borrow_mut().open_playout_log();
    let bar = r.app.borrow().speed_bars[0].win.clone_strong();
    let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    for w in [Some(r.ui.window()), Some(bar.window()), Some(log.window()), None] {
        key(w);
        assert!(asked(), "not asked");
        let a = r.app.borrow();
        assert!(a.playout_log.is_some() && a.speed_bars.len() == 1, "a window was closed");
    }
    if !cfg!(target_os = "macos") {
        return;
    }
    for settings in [true, false] {
        let win = if settings {
            r.app.borrow_mut().open_settings(None);
            None
        } else {
            r.app.borrow_mut().open_setup(id);
            r.app.borrow_mut().setup.as_mut().unwrap().draft.label = "Typed".into();
            Some(r.app.borrow().setup.as_ref().unwrap().win.clone_strong())
        };
        key(Some(win.as_ref().map_or(log.window(), slint::ComponentHandle::window)));
        assert!(!asked(), "asked under a tool window");
        let mut a = r.app.borrow_mut();
        if settings {
            assert!(a.settings.is_some(), "Settings closed");
            a.close_tool(false);
        } else {
            assert_eq!(a.setup.as_ref().expect("Tile setup closed").draft.label, "Typed");
        }
    }
}

/// Menu shortcuts pressed in the Playout Log or a Speed Bar on Windows: with Tile setup or
/// Settings open only Ctrl+W does anything, and only to that window. Keys given to tiles still
/// go on. With neither open they all work.
#[test]
fn a_tool_windows_shortcuts_leave_the_session_alone_under_tile_setup_or_settings() {
    use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let held = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    let press = |code, mods| {
        // As Windows has them; a Mac's are off by now.
        let all = crate::menu::Shortcuts::new(&menus(&r));
        let mut a = r.app.borrow_mut();
        a.shortcuts = all;
        a.mods = mods;
        a.tool_shortcut(code);
        a.mods = ModifiersState::empty();
    };
    let tiles = || r.app.borrow().lock().project().carts().count();
    for tool in ["Tile setup", "Settings"] {
        r.app.borrow_mut().open_speed_bar(id);
        r.app.borrow_mut().open_playout_log();
        if tool == "Settings" {
            r.app.borrow_mut().open_settings(None);
        } else {
            r.app.borrow_mut().open_setup(id);
        }
        let bar = r.app.borrow().speed_bars[0].win.clone_strong();
        let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
        let mode = r.app.borrow().edit_mode;
        for w in [bar.window(), log.window()] {
            key(Some(w));
            for code in [KeyCode::KeyZ, KeyCode::KeyX, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyQ] {
                press(code, held);
                assert_eq!(tiles(), 1, "{tool}: {code:?} changed the session");
            }
            r.run(20, || false);
            let mut a = r.app.borrow_mut();
            assert_eq!(a.edit_mode, mode, "{tool}: the mode changed");
            assert!(!a.confirm_close && !a.confirm_quit, "{tool}: asked to quit");
            let hot = a.tool_key_event("Playout Log", KeyCode::F5, true, false, false);
            assert!(hot.is_some(), "{tool}: a key given to a tile is lost");
        }
        for w in [bar.window(), log.window()] {
            key(Some(w));
            press(KeyCode::KeyW, held);
        }
        let mut a = r.app.borrow_mut();
        assert!(a.speed_bars.is_empty() && a.playout_log.is_none(), "{tool}: Ctrl+W did nothing");
        assert!(a.lock().path().is_some() && a.core.prompts.confirm_change.is_none());
        if tool == "Settings" {
            assert!(a.settings.is_some(), "Settings closed too");
            a.close_tool(false);
        } else {
            assert!(a.setup.is_some(), "Tile setup closed too");
            a.close_setup(false, &mut Vec::new());
        }
    }
    r.app.borrow_mut().open_playout_log();
    let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    key(Some(log.window()));
    press(KeyCode::KeyZ, held);
    assert_eq!(tiles(), 0, "with neither open Undo works");
}

/// With a question up, the menu shortcuts pressed in the Playout Log or a Speed Bar on Windows
/// (which turns off only the main window under it) leave the session alone too (B-232). Ctrl+W
/// still closes that window and Stop All Now still stops. One that could not be shown is no
/// question.
#[test]
fn a_tool_windows_shortcuts_leave_the_session_alone_under_a_question() {
    use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let held = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    let press = |code, mods| {
        // As Windows has them; a Mac's are off by now.
        let all = crate::menu::Shortcuts::new(&menus(&r));
        let mut a = r.app.borrow_mut();
        a.shortcuts = all;
        a.mods = mods;
        a.tool_shortcut(code);
        a.mods = ModifiersState::empty();
    };
    let state = || {
        let a = r.app.borrow();
        let c = a.lock();
        (c.project().clone(), c.path().map(PathBuf::from), a.edit_mode)
    };
    let until = |what: &str, done: &dyn Fn(&App) -> bool| {
        tick_until(&mut r.app.borrow_mut(), what, |a| done(a));
    };
    let playing = |a: &App| super::playing_count(&a.core.snapshot());
    super::alert_tests::open_audio(&mut r.app.borrow_mut());
    r.app.borrow().lock().edit_cart(id, |c| c.looping = true);
    until("the audio", &|a| {
        let ready = |c: &bubble_control::CartRuntime| matches!(c.state, super::Cs::Ready);
        !a.core.audio_opening() && a.core.snapshot().runtime.get(&id).is_some_and(ready)
    });
    r.app.borrow_mut().apply_intents(vec![Intent::Trigger(id)]);
    until("the tile plays", &|a| playing(a) == 1);
    r.app.borrow_mut().open_speed_bar(id);
    r.app.borrow_mut().open_playout_log();
    let bar = r.app.borrow().speed_bars[0].win.clone_strong();
    let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    let screen = crate::alerts::Screen::default();
    r.app.borrow_mut().alerts = crate::alerts::Alerts::on(&screen);
    let before = state();
    r.app.borrow_mut().confirm_quit = true;
    // Asked, and then on screen.
    for up in [false, true] {
        if up {
            r.tick();
            assert!(screen.title().is_some(), "nothing was asked");
        }
        for w in [bar.window(), log.window()] {
            key(Some(w));
            for code in [KeyCode::KeyZ, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyN] {
                r.app.borrow_mut().confirm_quit = true;
                press(code, held);
                assert!(state() == before, "{code:?} reached the session (on screen: {up})");
            }
        }
    }
    assert!(r.app.borrow().core.prompts.new_session.is_none(), "a second question");
    press(KeyCode::KeyA, held | ModifiersState::SHIFT);
    until("Stop All Now", &|a| playing(a) == 0);
    // The question could not be shown: nothing is in the way.
    screen.answer(usize::MAX);
    r.tick();
    assert!(r.app.borrow().confirm_quit && screen.title().is_none());
    press(KeyCode::KeyE, held);
    assert_ne!(r.app.borrow().edit_mode, before.2, "locked with nothing on screen");
    press(KeyCode::KeyE, held);
    r.app.borrow_mut().alerts.forget_failure();
    r.tick();
    assert!(screen.title().is_some(), "not asked again");
    for w in [bar.window(), log.window()] {
        key(Some(w));
        press(KeyCode::KeyW, held);
    }
    assert!(r.app.borrow().speed_bars.is_empty() && r.app.borrow().playout_log.is_none());
    assert!(state() == before && r.app.borrow().core.prompts.confirm_change.is_none());
}

/// While Learn waits for a key in Tile setup, menu shortcuts leave the session alone (B-230).
/// Ctrl+W still closes Tile setup and Stop All Now still stops; any other key is learned.
#[test]
fn a_menu_shortcut_does_not_reach_the_session_while_learn_waits_in_tile_setup() {
    use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let held = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    // As Windows has them; a Mac's are off by now, and its menu bar runs them, not `key`.
    let press = |code, mods| {
        let all = crate::menu::Shortcuts::new(&menus(&r));
        let mut a = r.app.borrow_mut();
        a.shortcuts = all;
        a.mods = mods;
        let mut i = Vec::new();
        if cfg!(target_os = "macos") {
            assert!(a.main_shortcut(code, false, &mut i), "{code:?} is no shortcut");
        } else {
            a.key(code, true, false, &mut i);
        }
        a.mods = ModifiersState::empty();
        let stops = i.iter().any(|i| matches!(i, Intent::StopAll(_)));
        a.apply_intents(i);
        stops
    };
    let learning = || r.app.borrow().lock().learning().is_some();
    r.app.borrow_mut().open_setup(id);
    let win = r.app.borrow().setup.as_ref().unwrap().win.clone_strong();
    key(Some(win.window()));
    r.app.borrow_mut().apply_intents(vec![Intent::LearnDefault(id)]);
    assert!(learning());
    let state = || {
        let a = r.app.borrow();
        let c = a.lock();
        (c.project().clone(), c.path().map(PathBuf::from), a.edit_mode)
    };
    let before = state();
    for code in [KeyCode::KeyZ, KeyCode::KeyX, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyN] {
        press(code, held);
        assert!(state() == before, "{code:?} reached the session");
        assert!(learning(), "{code:?} ended Learn");
    }
    let asked = || {
        let a = r.app.borrow();
        a.confirm_close || a.confirm_quit || a.core.prompts.new_session.is_some()
    };
    assert!(!asked(), "asked");
    if !cfg!(target_os = "macos") {
        press(KeyCode::KeyQ, held);
        assert!(!asked() && learning(), "asked to quit");
    }
    assert!(press(KeyCode::KeyA, held | ModifiersState::SHIFT), "Stop All Now is lost");
    // A plain key is the trigger.
    let mut i = Vec::new();
    r.app.borrow_mut().key(KeyCode::F5, true, false, &mut i);
    r.app.borrow_mut().apply_intents(i);
    assert!(!learning() && r.app.borrow().lock().bindings_for(id).len() == 1, "F5 was not learned");
    r.app.borrow_mut().apply_intents(vec![Intent::LearnDefault(id)]);
    press(KeyCode::KeyW, held);
    assert!(r.app.borrow().setup.is_none() || r.app.borrow().setup_close_ask, "Ctrl+W did nothing");
    // With Tile setup closed they work.
    let mut a = r.app.borrow_mut();
    a.setup_close_ask = false;
    a.close_setup(false, &mut Vec::new());
    a.apply_intents(vec![Intent::CancelLearn]);
    drop(a);
    key(Some(r.ui.window()));
    r.tick();
    let mode = r.app.borrow().edit_mode;
    press(KeyCode::KeyE, held);
    assert_ne!(r.app.borrow().edit_mode, mode, "with Tile setup closed Ctrl+E works");
}

/// ⇧⌘A is Stop All Now where Ctrl+Shift+A is on Windows: from the main window (not while
/// typing), a Speed Bar and the Playout Log, and off with the menus.
#[test]
fn stop_all_now_has_the_same_keys_as_on_windows() {
    use crate::window::KeyGoes::{On, ToWindow};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let keys = || crate::menu::mac_keys(&menus(&r), |c| *c == Cmd::StopAllNow);
    assert_eq!(keys(), [(false, ','), window::STOP_ALL_NOW]);
    assert_eq!(crate::menu::mac_keys(&menus(&r), |_| true).iter().find(|k| k.1 == '.'), None);
    let goes = || r.app.borrow().menu_key_goes(window::STOP_ALL_NOW);
    let on = || r.on().contains(&Cmd::StopAllNow);
    r.app.borrow_mut().open_speed_bar(id);
    r.app.borrow_mut().open_playout_log();
    let bar = r.app.borrow().speed_bars[0].win.clone_strong();
    let log = r.app.borrow().playout_log.as_ref().unwrap().win.clone_strong();
    for w in [r.ui.window(), bar.window(), log.window()] {
        key(Some(w));
        r.tick();
        assert!(on() && goes() == On);
    }
    key(Some(r.ui.window()));
    r.ui.global::<crate::TextCommand>().set_typing(true);
    assert_eq!(goes(), ToWindow, "from a field");
    r.ui.global::<crate::TextCommand>().set_typing(false);
    assert_eq!(goes(), On);
    // The bar has the key, and its item is off.
    r.app.borrow_mut().open_settings(None);
    key(Some(log.window()));
    r.tick();
    assert_eq!((on(), goes()), (!cfg!(target_os = "macos"), On));
}

/// The menus as they are with nothing in the way.
fn menus(r: &Running) -> bubble_core::menu::Menu {
    let a = r.app.borrow();
    let snap = a.core.snapshot();
    let state = super::MenuState {
        edit_mode: a.edit_mode,
        selected: a.selection(&snap),
        paste_target: a.paste_target(&snap),
    };
    bubble_core::menu::build(&a.core, &snap, &state)
}

/// The main window with the keyboard under a tool window, on a Mac: files dropped on it are
/// not taken, and in Edit mode Return and the arrows do nothing to the tiles.
#[cfg(target_os = "macos")]
#[test]
fn a_macs_main_window_takes_no_files_or_edit_keys_under_a_tool_window() {
    use slint::winit_030::winit::keyboard::KeyCode;
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let file = r._dir.path().join("b.wav");
    super::setup_tests::wav(&file, 9600);
    let project = || r.app.borrow().lock().project().clone();
    let drop_file = || {
        let mut a = r.app.borrow_mut();
        a.drops = vec![file.clone()];
        let mut i = Vec::new();
        a.finish_drop(&mut i);
        a.apply_intents(i);
        // It is copied into the session on another thread first.
        a.core.job.is_some()
    };
    let press = |code| r.app.borrow_mut().key(code, true, false, &mut Vec::new());
    for tool in ["Tile setup", "Settings"] {
        if tool == "Settings" {
            r.app.borrow_mut().open_settings(None);
        } else {
            r.app.borrow_mut().open_setup(id);
        }
        key(Some(r.ui.window()));
        r.tick();
        let before = project();
        assert!(!drop_file(), "{tool}: a file was taken");
        assert!(project() == before, "{tool}: the session changed");
        press(KeyCode::ArrowRight);
        assert_eq!(r.app.borrow().selected, Some(id), "{tool}: an arrow moved the choice");
        press(KeyCode::Enter);
        assert!(r.app.borrow().quick_edit.is_none(), "{tool}: Return opened quick edit");
        let mut a = r.app.borrow_mut();
        if tool == "Settings" {
            a.close_tool(false);
        } else {
            a.close_setup(false, &mut Vec::new());
        }
    }
    // With them closed all three work.
    r.tick();
    let before = project();
    assert!(drop_file(), "no file is ever taken");
    tick_until(&mut r.app.borrow_mut(), "the dropped file", |a| *a.lock().project() != before);
    press(KeyCode::Enter);
    assert!(r.app.borrow().quick_edit.is_some());
    r.app.borrow_mut().close_quick_edit();
    press(KeyCode::ArrowRight);
    assert_ne!(r.app.borrow().selected, Some(id));
}

/// With a file panel open and none of Bubble's windows in front (the panel, or a small window
/// of its own such as Go to Folder), Paste is the system's. Also for a panel Bubble does not
/// wait for (the Playout Log's Export).
#[cfg(target_os = "macos")]
#[test]
fn paste_in_a_file_panel_is_the_systems() {
    if !own_process::is_here() {
        return;
    }
    let (r, _) = editing();
    window::TEST_PANEL.set(true);
    let project = r.app.borrow().lock().project().clone();
    for waited_for in [true, false] {
        r.app.borrow_mut().save_open = waited_for;
        r.app.borrow_mut().clipboard = None;
        key(None);
        r.tick();
        for cmd in EDITS {
            assert!(r.on().contains(&cmd), "{cmd:?}");
        }
        window::TEST_PANEL_EDIT.set("");
        r.choose(&Cmd::Paste);
        assert_eq!(window::TEST_PANEL_EDIT.get(), "paste");
        assert!(*r.app.borrow().lock().project() == project, "pasted into the session");
        // Not with a window of Bubble's in front.
        key(Some(r.ui.window()));
        window::TEST_PANEL_EDIT.set("");
        r.choose(&Cmd::Copy);
        assert_eq!(window::TEST_PANEL_EDIT.get(), "");
    }
}

/// With a question or a file panel of the system's in front, on a Mac, Bubble's shortcuts are
/// that window's (⌘. is its Cancel), past the menu bar, and they are the menu bar's again in the
/// first update after, whichever way it went.
#[cfg(target_os = "macos")]
#[test]
fn shortcuts_are_the_systems_window_while_it_is_in_front() {
    use crate::window::KeyGoes::{Cancel, On, Taken, ToWindow};
    if !own_process::is_here() {
        return;
    }
    let (r, _) = editing();
    let before = r.on();
    let all = [(false, '.'), (false, 'w'), (false, 'd'), (false, 's'), (true, 's'), (false, ',')];
    let go = |k| r.app.borrow().menu_key_goes(k);
    let theirs = |what: &str| {
        key(None);
        for k in all {
            let goes = if k == (false, '.') { Cancel } else { ToWindow };
            assert_eq!(go(k), goes, "{what}: {k:?}");
        }
        // The Edit menu passes these on, and macOS' own menus keep theirs.
        for k in [(false, 'v'), (false, 'z'), (true, 'z'), (false, 'h'), (false, 'q')] {
            assert_eq!(go(k), On, "{what}: {k:?}");
        }
    };
    let ours = |what: &str| {
        key(Some(r.ui.window()));
        r.tick();
        assert_eq!(r.on(), before, "after {what}: the menus did not come back at once");
        for k in all {
            let goes = if k == (false, '.') { Taken } else { On };
            assert_eq!(go(k), goes, "after {what}: {k:?}");
        }
    };
    ours("nothing");

    let screen = crate::alerts::Screen::default();
    r.app.borrow_mut().alerts = crate::alerts::Alerts::on(&screen);
    let ask = || {
        r.app.borrow_mut().confirm_quit = true;
        r.tick();
        assert!(screen.title().is_some(), "nothing was asked");
    };
    ask();
    theirs("a question");
    screen.answer(1);
    ours("Cancel");
    // Taken down unanswered.
    ask();
    r.app.borrow_mut().confirm_quit = false;
    assert!(r.app.borrow_mut().alerts.withdraw());
    assert_eq!(screen.title(), None);
    ours("one withdrawn");

    for choice in [None, Some(crate::savepanel::Choice { path: r._dir.path().join("No.bubble"), convert: None })] {
        r.app.borrow_mut().save_open = true;
        r.tick();
        theirs("a file panel");
        r.app.borrow().save_tx.send(choice).unwrap();
        ours("a file panel");
    }

    // The Playout Log's Export: the main window's menus stay on for the mouse.
    window::TEST_PANEL.set(true);
    key(None);
    r.tick();
    assert!(r.on().contains(&Cmd::StopAllNow) && r.on().contains(&Cmd::Save));
    theirs("Export");
    // The main window clicked beside it, then the panel gone.
    key(Some(r.ui.window()));
    assert_eq!(go((false, 's')), On);
    window::TEST_PANEL.set(false);
    ours("Export");
}

/// Any other window of the system's in front, attached to nothing Bubble knows of: the keys are
/// that window's all the same, with Tile setup open and without.
#[cfg(target_os = "macos")]
#[test]
fn shortcuts_are_any_other_windows_of_the_systems_too() {
    use crate::window::KeyGoes::{Cancel, On, Taken, ToWindow};
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let before = r.on();
    let go = |k| r.app.borrow().menu_key_goes(k);
    for setup in [false, true] {
        if setup {
            r.app.borrow_mut().open_setup(id);
        }
        window::TEST_SYSTEM.set(true);
        key(None);
        r.tick();
        for k in [(false, 'w'), (false, 's'), (false, 'd'), window::STOP_ALL_NOW] {
            assert_eq!(go(k), ToWindow, "Tile setup {setup}: {k:?}");
        }
        assert_eq!(go(window::PERIOD), Cancel);
        let project = r.app.borrow().lock().project().clone();
        window::TEST_PANEL_EDIT.set("");
        r.choose(&Cmd::Paste);
        assert_eq!(window::TEST_PANEL_EDIT.get(), "paste");
        assert!(*r.app.borrow().lock().project() == project, "pasted into the session");
        // By mouse the main window's menus are on, or off under Tile setup.
        assert_eq!(r.on().contains(&Cmd::Save), !setup);
    }
    r.app.borrow_mut().close_setup(false, &mut Vec::new());
    window::TEST_SYSTEM.set(false);
    // No window at all has the keyboard (the main one minimised): the menu bar has its keys.
    r.tick();
    assert_eq!((go((false, 's')), go(window::STOP_ALL_NOW)), (On, On));
    key(Some(r.ui.window()));
    r.tick();
    assert_eq!(r.on(), before, "the menus did not come back");
    assert_eq!((go((false, 'w')), go(window::PERIOD)), (On, Taken));
}

/// The Colours panel in front, on a Mac, opened from quick edit or from Tile setup: ⌘. closes
/// it and puts the colour back, ⌘W closes it and keeps the colour, and the other shortcuts
/// and the Edit commands are the panel's. Nothing of the session's stops or closes, and the
/// keys are the window's again whichever way the panel went.
#[cfg(target_os = "macos")]
#[test]
fn the_colours_panel_has_its_keys_to_itself() {
    use crate::colour::{PRETEND, Pretend, Rgb};
    use crate::window::ESCAPE;
    use crate::window::KeyGoes::{Cancel, On, Taken, ToWindow};
    const CANCEL: window::MenuKey = (false, '.');
    const CLOSE: window::MenuKey = (false, 'w');
    if !own_process::is_here() {
        return;
    }
    let (r, id) = editing();
    let before = r.on();
    let go = |k| r.app.borrow().menu_key_goes(k);
    let press = |k| {
        assert_eq!(go(k), Taken, "{k:?}");
        super::act(&r.app, move |a, i| a.take_key(k, i));
        r.tick();
    };
    let hex = |c: Rgb| Some(crate::model::hex([c.0, c.1, c.2]));
    // A colour picked in the panel, which has the keyboard.
    let pick = |rgb: Rgb| {
        let p = PRETEND.get().unwrap();
        assert!(p.visible, "the panel was not opened");
        PRETEND.set(Some(Pretend { rgb, ..p }));
        key(None);
        r.tick();
    };
    let theirs = |what: &str| {
        for k in [(false, 's'), (false, 'd'), (true, 's'), (false, ',')] {
            assert_eq!(go(k), ToWindow, "{what}: {k:?}");
        }
        let project = r.app.borrow().lock().project().clone();
        for (cmd, edit) in EDITS.iter().zip(["undo", "redo", "cut", "copy", "paste"]) {
            assert!(r.on().contains(cmd), "{what}: {cmd:?} is off");
            r.choose(cmd);
            assert_eq!(window::TEST_PANEL_EDIT.get(), edit, "{what}");
        }
        assert!(*r.app.borrow().lock().project() == project, "{what}: the session was edited");
    };
    let gone = |what: &str| {
        assert!(!PRETEND.get().unwrap().visible, "{what}: the panel is still there");
        assert!(!r.app.borrow().picker.is_open(), "{what}: the panel counts as open");
        assert!(r.app.borrow().lock().path().is_some(), "{what}: the session was closed");
    };
    PRETEND.set(Some(Pretend::default()));
    // Whenever none of Bubble's windows has the keyboard, the panel or a sheet of it has.
    window::TEST_SYSTEM.set(true);

    // From quick edit, over the main window.
    let colour = || r.app.borrow().lock().project().cart(id).unwrap().color.clone();
    let open = |rgb: Rgb| {
        if r.app.borrow().quick_edit.is_none() {
            r.app.borrow_mut().open_quick_edit(id, 0);
            r.tick();
        }
        super::act(&r.app, |a, i| a.qe_action("pick-colour", i));
        pick(rgb);
        assert_eq!(colour(), hex(rgb), "the tile does not follow the panel");
    };
    let mains = |what: &str| {
        gone(what);
        key(Some(r.ui.window()));
        r.tick();
        assert_eq!(r.on(), before, "{what}: the menus are not as they were");
        for k in [CLOSE, ESCAPE, window::STOP_ALL_NOW] {
            assert_eq!(go(k), On, "{what}: {k:?} kept from the main window");
        }
    };
    let first = colour();
    open((10, 200, 30));
    theirs("quick edit");
    press(CANCEL);
    assert_eq!(colour(), first, "Cancel did not put the colour back");
    assert!(r.app.borrow().quick_edit.is_some(), "quick edit went too");
    mains("Cancel");
    open((10, 200, 30));
    press(CLOSE);
    assert_eq!(colour(), hex((10, 200, 30)), "the colour was not kept");
    mains("close");
    // Quick edit has gone to another tile meanwhile: Cancel gives it no other's colour.
    open((10, 20, 230));
    r.app.borrow_mut().picker_cart = None;
    press(CANCEL);
    assert_eq!(colour(), hex((10, 20, 230)));
    mains("Cancel for another tile");
    // The panel's own close button, and quick edit closing.
    open((1, 2, 3));
    PRETEND.set(Some(Pretend { visible: false, front: false, ..PRETEND.get().unwrap() }));
    r.tick();
    mains("its close button");
    open((4, 5, 6));
    r.app.borrow_mut().close_quick_edit();
    mains("quick edit closed");
    let first = colour();
    open((7, 8, 9));
    press(ESCAPE);
    assert_eq!(colour(), first, "Escape did not put the colour back");
    mains("Escape");
    // A sheet of the panel's has the keyboard: ⌘. and Escape are its own, and the panel stays.
    open((7, 8, 9));
    PRETEND.set(Some(Pretend { front: false, ..PRETEND.get().unwrap() }));
    r.tick();
    theirs("a sheet");
    assert_eq!((go(CANCEL), go(CLOSE), go(ESCAPE)), (Cancel, ToWindow, On));
    assert!(PRETEND.get().unwrap().visible);
    r.app.borrow_mut().close_quick_edit();
    mains("quick edit closed under a sheet");

    // Another app comes to the front and macOS takes the panel away until Bubble is back. It
    // may be seen gone with Bubble in front already, just before it returns.
    let hides = |away: bool| {
        PRETEND.set(Some(Pretend { visible: false, front: false, away, ..PRETEND.get().unwrap() }));
        r.tick();
    };
    let returns = || {
        let p = PRETEND.get().unwrap();
        PRETEND.set(Some(Pretend { visible: true, front: true, away: false, ..p }));
        key(None);
    };
    for late in [false, true] {
        let first = colour();
        open((11, 12, 13));
        hides(true);
        assert!(r.app.borrow().picker.is_open(), "hidden is not closed");
        if late {
            hides(false);
        }
        returns();
        // At once, before the next refresh.
        assert_eq!((go(CANCEL), go(CLOSE), go(ESCAPE)), (Taken, Taken, Taken), "late: {late}");
        if !late {
            pick((14, 15, 16));
            assert_eq!(colour(), hex((14, 15, 16)), "the tile stopped following");
        }
        press(CANCEL);
        assert_eq!(colour(), first, "Cancel after a switch, late: {late}");
        mains("Cancel after a switch");
        // The tile follows again after a late return too.
        open((11, 12, 13));
        hides(!late);
        returns();
        pick((17, 18, 19));
        assert_eq!(colour(), hex((17, 18, 19)), "late: {late}");
        press(CLOSE);
        mains("close after a switch");
    }
    // Quick edit closed meanwhile: the panel does not stay when macOS brings it back, and
    // until it has gone its keys are not the show's.
    open((21, 22, 23));
    hides(true);
    r.app.borrow_mut().close_quick_edit();
    r.tick();
    returns();
    assert_eq!((go(CANCEL), go(CLOSE)), (Taken, Taken));
    r.tick();
    mains("quick edit closed behind another app");
    assert_eq!(colour(), hex((21, 22, 23)));

    // From Tile setup.
    r.app.borrow_mut().open_setup(id);
    let draft = || r.app.borrow().setup.as_ref().expect("Tile setup went").draft.color.clone();
    let win = r.app.borrow().setup.as_ref().unwrap().win.clone_strong();
    let first = draft();
    let open = || {
        {
            let mut a = r.app.borrow_mut();
            let [x, y, z] = a.setup.as_ref().unwrap().current_rgb();
            a.picker_setup = true;
            a.picker.open((x, y, z), win.window());
        }
        pick((70, 80, 90));
        assert_eq!(draft(), hex((70, 80, 90)));
    };
    for (k, kept, switch) in [
        (CANCEL, first.clone(), false),
        (ESCAPE, first.clone(), true),
        (CANCEL, first, true),
        (CLOSE, hex((70, 80, 90)), true),
    ] {
        open();
        if switch {
            hides(true);
            returns();
            r.tick();
        }
        theirs("Tile setup");
        assert_eq!(r.on(), EDITS);
        press(k);
        gone("Tile setup");
        assert_eq!(draft(), kept, "{k:?}");
        // The keys are Tile setup's again.
        key(Some(win.window()));
        assert!(r.app.borrow().front_key(CLOSE) && r.app.borrow().front_key(CANCEL));
    }
    // Tile setup closing with the panel open, or hidden by another app.
    for switch in [false, true] {
        if r.app.borrow().setup.is_none() {
            r.app.borrow_mut().open_setup(id);
        }
        let win = r.app.borrow().setup.as_ref().unwrap().win.clone_strong();
        {
            let mut a = r.app.borrow_mut();
            a.picker_setup = true;
            a.picker.open((1, 1, 1), win.window());
        }
        pick((70, 80, 90));
        if switch {
            hides(true);
        }
        let saved = colour();
        super::act(&r.app, |a, i| a.close_setup(false, i));
        if switch {
            returns();
            assert_eq!((go(CANCEL), go(CLOSE)), (Taken, Taken));
        }
        r.tick();
        mains("Tile setup closed");
        assert_eq!(colour(), saved, "a colour not kept got to the tile");
    }
}
