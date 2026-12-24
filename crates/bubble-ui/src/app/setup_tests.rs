//! Tile setup and a session coming in, with the app itself on Slint's in-memory window:
//! nothing is shown, and no graphics or window system is used. Each in a process of its own.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bubble_control::Controller;
use bubble_core::Intent;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use uuid::Uuid;

use super::{App, Dialog, PendingAction};
use crate::own_process;

struct InMemory;

impl Platform for InMemory {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

thread_local! {
    /// The titles of the alerts that would have been shown.
    pub(super) static SEEN: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The app, its main window (it goes with this) and a folder of its own.
pub(super) fn app() -> (App, crate::MainWindow, tempfile::TempDir) {
    app_on(Box::new(InMemory))
}

/// The same with windows of another kind.
pub(super) fn app_on(platform: Box<dyn Platform>) -> (App, crate::MainWindow, tempfile::TempDir) {
    own_process::must_be_own();
    // In the process's own temporary folder, which is removed after it.
    let home = tempfile::tempdir().unwrap().keep();
    // SAFETY: this process runs one test, and nothing of Bubble's has started yet.
    unsafe {
        std::env::set_var("BUBBLE_HOME", home);
        std::env::set_var("BUBBLE_TEST_DEVICE", "8");
    }
    slint::platform::set_platform(platform).unwrap();
    again()
}

/// Another [`app`] in the same test, with the same home folder.
fn again() -> (App, crate::MainWindow, tempfile::TempDir) {
    let ui = crate::MainWindow::new().unwrap();
    let mut core = bubble_core::Core::new(Arc::new(|| {}));
    // Not what the test's first app chose and saved there.
    core.prefs = Default::default();
    let mut app = App::new(core, &ui);
    // No alert of the system's: a test shows nothing.
    app.alerts = crate::alerts::Alerts::unseen(|a| SEEN.with_borrow_mut(|s| s.push(a.title)));
    app.save_panel = |_, _, _| {};
    (app, ui, tempfile::tempdir().unwrap())
}

/// Silence as a WAV file: 16-bit, one channel, 48 kHz.
pub(super) fn wav(path: &Path, frames: u32) {
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&96_000u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(frames * 2).to_le_bytes());
    b.resize(b.len() + frames as usize * 2, 0);
    std::fs::write(path, b).unwrap();
}

pub(super) fn tick_until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done(app) {
        assert!(Instant::now() < until, "never: {what}");
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn asset(app: &App, cart: Uuid) -> Option<Uuid> {
    app.lock().project().cart(cart).and_then(|c| c.asset)
}

/// Tile setup open on a tile, with its file replaced from there and its label typed over.
fn with_setup(app: &mut App, dir: &Path) -> (Uuid, Option<Uuid>) {
    let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
    wav(&a, 4800);
    wav(&b, 9600);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
    app.core.settle(Duration::from_secs(10));
    // Two files given within a second would be one undo step.
    app.apply_intents(vec![Intent::AddPage]);
    let id = app.lock().project().carts().next().expect("the tile").1.cart.id;
    let before = asset(app, id);
    app.open_setup(id);
    assert!(app.setup.is_some(), "Tile setup did not open");
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![b])]);
    app.core.settle(Duration::from_secs(10));
    app.tick();
    assert_ne!(asset(app, id), before);
    app.setup.as_mut().unwrap().draft.label = "Typed".into();
    (id, before)
}

#[test]
fn tile_setup_stays_as_it_was_when_an_open_fails() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (id, before) = with_setup(&mut app, dir.path());
    let bad = dir.path().join("Bad.bubble");
    std::fs::write(&bad, b"not a session").unwrap();
    app.apply_intents(vec![Intent::Open(bad)]);
    tick_until(&mut app, "the error", |a| a.core.prompts.error.is_some());
    app.tick();
    let seen = SEEN.take();
    assert!(seen.iter().any(|t| t.starts_with("Could not open")), "alerts: {seen:?}");
    let setup = app.setup.as_ref().expect("Tile setup closed though nothing changed");
    assert_eq!(setup.draft.label, "Typed");
    assert_ne!(asset(&app, id), before);
}

#[test]
fn tile_setup_closes_when_another_session_comes_in_and_cancel_has_the_old_file() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (id, before) = with_setup(&mut app, dir.path());
    // Nothing typed: that is asked about.
    let s = app.setup.as_mut().unwrap();
    s.draft = s.base.clone();
    let other = dir.path().join("Other.bubble");
    bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
    app.core.start_open(other, false);
    let until = Instant::now() + Duration::from_secs(20);
    while app.lock().project().name != "Other" {
        assert!(app.setup.is_some());
        assert!(Instant::now() < until, "it never opened");
        app.core.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    // Cancelled at once: the next tick has the old session again, without Tile setup.
    app.core.cancel_load();
    app.tick();
    assert!(app.setup.is_none(), "Tile setup stayed open");
    assert_eq!(asset(&app, id), before);
}

#[test]
fn cancel_in_tile_setup_takes_back_the_file_it_replaced() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (id, before) = with_setup(&mut app, dir.path());
    let mut intents = Vec::new();
    app.close_setup(false, &mut intents);
    app.apply_intents(intents);
    app.tick();
    assert!(app.setup.is_none() && app.core.tile_setup.is_none());
    assert_eq!(asset(&app, id), before);
}

#[test]
fn a_file_still_being_copied_when_tile_setup_closes_comes_only_with_ok() {
    if !own_process::is_here() {
        return;
    }
    for keep in [false, true] {
        let (mut app, _ui, dir) = if keep { again() } else { app() };
        let file = bubble_project::session::create_session_folder(dir.path(), "Show").unwrap();
        bubble_project::io::save(&mut Controller::new_project("Show"), &file).unwrap();
        app.lock().open(&file).unwrap();
        let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
        wav(&a, 4800);
        wav(&b, 9600);
        app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
        app.core.settle(Duration::from_secs(10));
        let id = app.lock().project().carts().next().expect("the tile").1.cart.id;
        let before = asset(&app, id);
        app.open_setup(id);
        app.core.assign_into_session(0, 0, 0, vec![b]);
        assert!(app.core.has_jobs());
        let mut intents = Vec::new();
        app.close_setup(keep, &mut intents);
        app.apply_intents(intents);
        tick_until(&mut app, "the copy", |a| !a.core.has_jobs() && !a.core.has_unapplied_work());
        assert_eq!(asset(&app, id) != before, keep);
    }
}

fn triggers(app: &App, cart: Uuid) -> usize {
    app.lock().bindings_for(cart).len()
}

/// A tile with a hot key, and Tile setup open on it.
fn with_hot_key(app: &mut App, dir: &Path) -> Uuid {
    let a = dir.join("a.wav");
    wav(&a, 4800);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
    app.core.settle(Duration::from_secs(10));
    let id = app.lock().project().carts().next().expect("the tile").1.cart.id;
    let key = bubble_project::BindingSource::Key {
        key: "KeyQ".into(),
        modifiers: Default::default(),
    };
    app.lock().set_binding(id, key, bubble_project::Action::Play);
    app.open_setup(id);
    app.tick();
    assert!(app.setup.is_some());
    id
}

#[test]
fn cancel_in_tile_setup_puts_back_a_trigger_removed_there() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let id = with_hot_key(&mut app, dir.path());
    app.apply_intents(vec![Intent::ClearBindings(id, Some(true))]);
    assert_eq!(triggers(&app, id), 0);
    let mut intents = Vec::new();
    app.close_setup(false, &mut intents);
    app.apply_intents(intents);
    assert_eq!(triggers(&app, id), 1);
}

#[test]
fn tile_setup_closes_for_a_new_a_closed_and_a_recovered_session() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    for way in ["new", "close", "recover"] {
        with_hot_key(&mut app, dir.path());
        match way {
            "new" => {
                app.apply_intents(vec![Intent::CreateSession(
                    dir.path().to_path_buf(),
                    "New".into(),
                    false,
                    bubble_core::app::AfterCreate::Empty,
                )]);
                app.core.settle(Duration::from_secs(10));
            }
            "close" => app.apply_intents(vec![Intent::CloseSession]),
            _ => {
                let kept = dir.path().join("Kept.bubble");
                bubble_project::io::save(&mut Controller::new_project("Kept"), &kept).unwrap();
                app.core.recover(&kept, None);
            }
        }
        assert_eq!(app.lock().project().carts().count(), 0, "{way}: not another session");
        app.tick();
        assert!(app.setup.is_none(), "{way}: Tile setup stayed open");
    }
}

#[test]
fn the_unused_files_row_says_what_is_kept_for_backups_and_what_could_not_be_read() {
    if !own_process::is_here() {
        return;
    }
    use bubble_core::app::cleanup::{Unused, UnusedState};
    let row = |files: usize, for_backups| {
        super::unused_text(Some(&UnusedState::Counted(Unused {
            files: vec![(std::path::PathBuf::new(), 1_000_000); files],
            bytes: files as u64 * 1_000_000,
            for_backups,
        })))
    };
    assert_eq!(row(0, 0), ("None".into(), false));
    assert_eq!(row(0, 1), ("None (1 kept for backups)".into(), false));
    assert_eq!(row(2, 0).0, "2 files, 2.0 MB");
    assert_eq!(row(2, 3), ("2 files, 2.0 MB (3 kept for backups)".into(), true));
    let failed = UnusedState::Failed("Could not read the backup from 11:27 today:\nwhy".into());
    assert_eq!(
        super::unused_text(Some(&failed)),
        ("Could not read the backup from 11:27 today".into(), false)
    );
}

#[test]
fn ok_in_tile_setup_keeps_a_file_that_is_still_being_looked_at() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    wav(&a, 4800);
    wav(&b, 9600);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
    app.core.settle(Duration::from_secs(10));
    let id = app.lock().project().carts().next().expect("the tile").1.cart.id;
    let before = asset(&app, id);
    app.open_setup(id);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![b])]);
    assert!(app.core.has_unapplied_work());
    app.setup.as_mut().unwrap().draft.color = Some("#112233".into());
    let mut intents = Vec::new();
    app.close_setup(true, &mut intents);
    app.apply_intents(intents);
    app.core.settle(Duration::from_secs(10));
    assert_ne!(asset(&app, id), before);
    let c = app.lock();
    assert_eq!(c.project().cart(id).unwrap().color.as_deref(), Some("#112233"));
    assert!(bubble_project::validate::validate(c.project()).is_empty());
}

/// The file of a tile is converted to another sample rate while Tile setup is open.
#[test]
fn points_set_in_tile_setup_hold_though_the_file_is_converted_meanwhile() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    // The files are prepared for an engine without a device.
    let (engine, _mixer) = bubble_engine::Engine::new(bubble_engine::EngineConfig::new(48_000, 2));
    app.lock().attach_engine(engine);
    // `seen`: the window has followed the conversion before OK. If not, OK comes as it is
    // still being put in.
    for (col, seen) in [(0, true), (1, false)] {
        let (a, made) = (dir.path().join(format!("{col}.wav")), dir.path().join(format!("{col} 48k.wav")));
        wav(&a, 4800);
        // At 24 kHz: 200 ms.
        let mut bytes = std::fs::read(&a).unwrap();
        bytes[24..28].copy_from_slice(&24_000u32.to_le_bytes());
        bytes[28..32].copy_from_slice(&48_000u32.to_le_bytes());
        std::fs::write(&a, bytes).unwrap();
        wav(&made, 9600);
        let id = app.lock().assign_file(0, 0, col, &a).unwrap();
        let trim = |a: u64, b: u64| Some(bubble_project::Trim { in_frames: a, out_frames: b });
        app.lock().edit_cart(id, |c| c.trim = trim(240, 4560));
        app.open_setup(id);
        let ready = |a: &App| a.lock().assets_pending() == 0;
        tick_until(&mut app, "the file", ready);
        app.tick();
        // In at 50 ms.
        let snap = app.core.snapshot();
        let set = |app: &mut App, field: &str, time: &str, i: &mut Vec<Intent>| {
            app.setup.as_mut().unwrap().trim_typed(field, time, &snap, i);
        };
        let mut intents = Vec::new();
        set(&mut app, "in", "0:00.05", &mut intents);
        assert_eq!(app.setup.as_ref().unwrap().draft.trim, trim(1200, 4560));
        let asset = asset(&app, id).unwrap();
        let done = bubble_control::Conversion { asset, file: made, from_rate: 24_000, to_rate: 48_000 };
        let of = app.lock().project_shared();
        app.apply_intents(vec![Intent::Converted(vec![done], of)]);
        if seen {
            app.core.settle(Duration::from_secs(10));
            app.tick();
            assert_eq!(app.setup.as_ref().unwrap().draft.trim, trim(2400, 9120));
            tick_until(&mut app, "the WAV", ready);
            app.tick();
            // Out at 150 ms, in the WAV.
            set(&mut app, "out", "0:00.15", &mut intents);
        } else {
            assert!(app.core.has_unapplied_work());
        }
        app.close_setup(true, &mut intents);
        app.apply_intents(intents);
        app.core.settle(Duration::from_secs(10));
        let now = app.lock().project().cart(id).unwrap().trim;
        assert_eq!(now, trim(2400, if seen { 7200 } else { 9120 }), "{seen}");
    }
}

#[test]
fn a_stop_group_button_can_be_given_any_group_but_not_none() {
    if !own_process::is_here() {
        return;
    }
    use bubble_project::Control;
    let (mut app, ui, dir) = app();
    app.edit_mode = true;
    let none = crate::model::no_group();
    let groups: Vec<(Uuid, String)> = {
        let c = app.lock();
        let all = c.project().groups.iter().enumerate();
        all.map(|(i, g)| (g.id, g.display_name(i))).collect()
    };
    let names: Vec<String> = groups.iter().map(|(_, n)| n.clone()).collect();
    let last = groups.len() - 1;
    let stop = app.lock().create_control(0, 0, 0, Control::StopGroup, Some(groups[0].0)).unwrap();
    // Tile setup, which has no such button, keeps its own list.
    app.open_setup(stop);
    assert!(app.setup.is_none());
    let file = dir.path().join("a.wav");
    wav(&file, 4800);
    let tile = app.lock().assign_file(0, 0, 1, &file).unwrap();
    let group = |app: &App, id| app.lock().project().cart(id).unwrap().group;
    // What Quick edit offers, which of those is chosen, and what it shows.
    let quick = |app: &mut App, id| {
        app.quick_edit = Some(id);
        let snap = app.core.snapshot();
        app.show_quick_edit(&ui, &snap);
        app.choice_menu("group", 0.0, 0.0);
        let rows: Vec<_> = slint::Model::iter(&ui.get_popup_rows()).collect();
        let list: Vec<String> = rows.iter().map(|r| r.text.to_string()).collect();
        let ticked = rows.iter().position(|r| r.checked);
        (list, ticked, ui.get_qe().group_name.to_string())
    };
    assert_eq!(quick(&mut app, stop), (names.clone(), Some(0), names[0].clone()));
    let mut intents = Vec::new();
    app.popup_chosen(last, &mut intents);
    app.apply_intents(intents);
    assert_eq!(group(&app, stop), Some(groups[last].0));
    // Its group is deleted: it shows none until one is chosen.
    app.apply_intents(vec![Intent::RemoveGroup(groups[last].0)]);
    let names = names[..last].to_vec();
    assert_eq!(quick(&mut app, stop), (names.clone(), None, none.clone()));
    let mut intents = Vec::new();
    app.popup_chosen(0, &mut intents);
    app.apply_intents(intents);
    assert_eq!(group(&app, stop), Some(groups[0].0));
    // Any other tile can be in none.
    let all: Vec<String> = std::iter::once(none.clone()).chain(names).collect();
    assert_eq!(quick(&mut app, tile), (all, Some(0), none));
}

/// Show, saved, with Tile setup open on its tile and a name typed there; and Other, to open.
fn typed_in_setup(app: &mut App, dir: &Path) -> (Uuid, std::path::PathBuf) {
    let id = with_hot_key(app, dir);
    app.lock().save_as(&dir.join("Show.bubble")).unwrap();
    app.setup.as_mut().unwrap().draft.label = "Typed".into();
    let other = dir.join("Other.bubble");
    bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
    // Questions that are answered at once here are not on screen.
    app.alerts = crate::alerts::Alerts::unseen(|_| {});
    (id, other)
}

const KEEP: usize = 0;
const CANCEL: usize = 1;
const DISCARD: usize = 2;

fn answer(app: &mut App, d: Dialog, button: usize) {
    assert_eq!(app.current_dialog(true), Some(d));
    let mut intents = Vec::new();
    app.alert_answer(d, button, &mut intents);
    app.apply_intents(intents);
}

fn label(app: &App, id: Uuid) -> String {
    app.lock().project().cart(id).map(|c| c.label.clone()).unwrap_or_default()
}

#[test]
fn a_session_opened_from_outside_asks_about_what_was_typed_in_tile_setup() {
    if !own_process::is_here() {
        return;
    }
    for button in [KEEP, CANCEL, DISCARD] {
        let (mut app, _ui, dir) = if button == KEEP { app() } else { again() };
        let (id, other) = typed_in_setup(&mut app, dir.path());
        let was = label(&app, id);
        assert!(!app.lock().is_dirty());
        // As from Explorer or the Finder.
        app.core.open_at_start = Some(other.clone());
        app.tick();
        assert!(app.core.prompts.confirm_change.is_none(), "only \"Close?\" was asked");
        answer(&mut app, Dialog::SetupClose, button);
        assert!(app.lock().project().name != "Other" && app.core.opening.is_none());
        assert_eq!(label(&app, id), if button == KEEP { "Typed" } else { was.as_str() });
        // Then the session's own question: of its changes, now that it has some.
        let then = [Some(Dialog::ConfirmDiscard), None, Some(Dialog::ConfirmChange)][button];
        assert_eq!(app.current_dialog(true), then);
        assert_eq!(app.setup.is_some(), button == CANCEL);
        if let Some(s) = &app.setup {
            assert_eq!(s.draft.label, "Typed");
            continue;
        }
        let asked = if button == KEEP {
            &app.core.prompts.confirm_discard
        } else {
            &app.core.prompts.confirm_change
        };
        assert!(matches!(asked, Some(PendingAction::Open(p)) if *p == other));
    }
}

#[test]
fn what_cannot_be_kept_from_tile_setup_keeps_the_session_open() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (_, other) = typed_in_setup(&mut app, dir.path());
    app.setup.as_mut().unwrap().delay_error = Some("why");
    app.core.open_at_start = Some(other);
    app.tick();
    answer(&mut app, Dialog::SetupClose, KEEP);
    assert!(app.setup.is_some() && app.current_dialog(true).is_none());
}

#[test]
fn an_edit_in_tile_setup_while_the_next_session_is_read_is_asked_about() {
    if !own_process::is_here() {
        return;
    }
    for ok in [true, false] {
        let (mut app, _ui, dir) = if ok { app() } else { again() };
        let (id, other) = typed_in_setup(&mut app, dir.path());
        // It is being read, and OK is pressed or not.
        let (read, wait) = std::sync::mpsc::channel();
        app.core.opening = Some((other.clone(), false, wait));
        if ok {
            let mut intents = Vec::new();
            app.close_setup(true, &mut intents);
            app.apply_intents(intents);
        }
        app.tick();
        let project = bubble_project::io::load(&other).unwrap();
        read.send(Ok((project, Default::default()))).unwrap();
        tick_until(&mut app, "the question", |a| a.current_dialog(true).is_some());
        assert_eq!(app.lock().project().name, "Show", "opened over the edit");
        let d = if ok { Dialog::ConfirmDiscard } else { Dialog::SetupClose };
        assert_eq!(app.current_dialog(true), Some(d));
        assert_eq!(app.setup.is_some(), !ok);
        assert_eq!(label(&app, id) == "Typed", ok);
    }
}

#[test]
fn quitting_asks_about_what_was_typed_in_tile_setup() {
    if !own_process::is_here() {
        return;
    }
    for shutdown in [false, true] {
        for button in [KEEP, CANCEL, DISCARD] {
            let first = !shutdown && button == KEEP;
            let (mut app, _ui, dir) = if first { app() } else { again() };
            let (id, _) = typed_in_setup(&mut app, dir.path());
            if shutdown {
                assert!(app.core.holder_for_session_end()());
                app.tick();
            } else {
                assert!(app.close_requested());
            }
            assert!(!app.confirm_quit && !app.confirm_close, "only quitting was asked about");
            assert_eq!(app.shutdown_held, shutdown);
            app.alerts = crate::alerts::Alerts::unseen(|_| {});
            answer(&mut app, Dialog::SetupClose, button);
            let then = [Some(Dialog::ConfirmClose), None, Some(Dialog::ConfirmQuit)][button];
            assert_eq!(app.current_dialog(true), then);
            assert_eq!(label(&app, id) == "Typed", button == KEEP);
            app.tick();
            // Windows is told to wait until all of it is answered.
            assert_eq!(app.shutdown_held, shutdown && button != CANCEL);
        }
    }
}

/// Another session, saved beside the others.
fn another(dir: &Path, name: &str) -> std::path::PathBuf {
    let file = dir.join(format!("{name}.bubble"));
    bubble_project::io::save(&mut Controller::new_project(name), &file).unwrap();
    file
}

/// Opened from Explorer or the Finder.
fn from_outside(app: &mut App, file: &Path) {
    app.core.open_at_start = Some(file.to_path_buf());
    app.tick();
}

/// Nothing has played for long enough to ask about a file that waits.
fn quiet(app: &App) {
    while app.last_playing.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn asked_to_leave_for(app: &App) -> Option<&Path> {
    match app.core.prompts.confirm_change.as_ref()? {
        PendingAction::Open(p) => Some(p),
        _ => None,
    }
}

#[test]
fn a_second_file_opened_behind_tile_setups_question_waits_its_turn() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (_, other) = typed_in_setup(&mut app, dir.path());
    let second = another(dir.path(), "Second");
    from_outside(&mut app, &other);
    from_outside(&mut app, &second);
    answer(&mut app, Dialog::SetupClose, DISCARD);
    assert_eq!(asked_to_leave_for(&app), Some(other.as_path()));
    // Not this one: then the second, once it is quiet.
    answer(&mut app, Dialog::ConfirmChange, 1);
    tick_until(&mut app, "the second", |a| asked_to_leave_for(a) == Some(second.as_path()));
}

#[test]
fn a_file_opened_twice_behind_tile_setups_question_is_asked_about_once() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (_, other) = typed_in_setup(&mut app, dir.path());
    let import = dir.path().join("Old.dta");
    for file in [other, import] {
        let snap = app.core.snapshot();
        let ask = |app: &mut App| match file.extension().is_some_and(|e| e == "dta") {
            true => app.core.request(PendingAction::Import(file.clone()), &snap, &mut Vec::new()),
            false => app.core.open_any(file.clone(), &snap, &mut Vec::new()),
        };
        app.tick();
        ask(&mut app);
        ask(&mut app);
        answer(&mut app, Dialog::SetupClose, CANCEL);
        quiet(&app);
        app.tick();
        assert_eq!(app.current_dialog(true), None, "asked again about {}", file.display());
        assert!(app.setup.is_some());
    }
}

#[test]
fn a_file_opened_behind_tile_setups_own_close_question_is_asked_about_after_cancel() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (_, other) = typed_in_setup(&mut app, dir.path());
    // The close button, and then a file from Explorer.
    app.close_setup_asking(&mut Vec::new());
    from_outside(&mut app, &other);
    answer(&mut app, Dialog::SetupClose, CANCEL);
    assert!(app.setup.is_some());
    let mine = |a: &App| match &a.core.prompts.confirm_setup {
        Some(super::AfterSave::Perform(PendingAction::Open(p))) => *p == other,
        _ => false,
    };
    tick_until(&mut app, "the file's own question", mine);
    // This time it was about the file.
    answer(&mut app, Dialog::SetupClose, CANCEL);
    quiet(&app);
    app.tick();
    assert_eq!(app.current_dialog(true), None, "asked for ever");
}
