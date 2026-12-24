//! The alerts' button in the page bar and its list, with the app itself on Slint's in-memory
//! window: nothing is shown.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use bubble_control::CartState;
use bubble_core::{Intent, PendingAction};
use bubble_core::alerts::Kind;
use bubble_core::prefs::Appearance;
use bubble_project::{Action, BindingSource};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::winit_030::winit::keyboard::KeyCode;
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, PhysicalSize, Rgb8Pixel};

use super::App;
use super::setup_tests::{SEEN, app, app_on, tick_until, wav};
use crate::{MainWindow, TextCommand, own_process};

/// The page bar's button for the alerts, in `bar_button_at`.
const ALERTS: i32 = 4;

/// Slint's `changed` callbacks run, as between two frames.
fn settle() {
    slint::platform::update_timers_and_animations();
}

/// The middle of the page bar, in the window without its menu bar (which the in-memory
/// window draws itself, above the rest).
fn bar_middle(ui: &MainWindow) -> f32 {
    let half = ui.get_bar_height() / 2.0;
    if ui.get_bar_top() { half } else { ui.get_wall_h() + 12.0 + half }
}

/// How tall that menu bar is.
fn menu_bar(ui: &MainWindow) -> f32 {
    let height = ui.window().size().to_logical(ui.window().scale_factor()).height;
    height - ui.get_bar_height() - ui.get_wall_h() - 12.0
}

/// What the bar has along its middle, left to right, a run each: (what, from, width).
/// Tabs are 100 and up, buttons 1 Edit, 2 Page, 3 All and 4 the alerts.
fn along(ui: &MainWindow) -> Vec<(i32, f32, f32)> {
    let width = ui.window().size().to_logical(ui.window().scale_factor()).width;
    let y = bar_middle(ui);
    let mut out: Vec<(i32, f32, f32)> = Vec::new();
    let mut last = 0;
    for i in 0..(width * 2.0) as i32 {
        let x = i as f32 / 2.0;
        let (tab, button) = (ui.invoke_tab_at(x, y), ui.invoke_bar_button_at(x, y));
        assert!(tab < 0 || button == 0, "a tab under a button at {x}");
        let what = if tab >= 0 { 100 + tab } else { button };
        if what != 0 {
            if what != last {
                out.push((what, x, 0.0));
            }
            out.last_mut().unwrap().2 += 0.5;
        }
        last = what;
    }
    out
}

/// Bubble as it is once it has started, with nothing open.
fn running() -> (App, MainWindow, tempfile::TempDir) {
    let (mut app, ui, dir) = app();
    // No Start box.
    (app.started, app.start_answered) = (true, true);
    app.first_tick = false;
    (app, ui, dir)
}

/// The one output on the silent test device, not on this computer's.
pub(super) fn open_audio(app: &mut App) {
    app.core.prefs.outputs = vec![bubble_core::prefs::OutputPref {
        device: bubble_engine::device::test_device().unwrap().0,
        first_channel: 0,
        channels: 2,
        alias: String::new(),
    }];
    app.core.open_audio();
}

fn alert(app: &mut App) {
    app.core.autosave_problem = Some("Autosave failed: the disk is full".into());
    app.tick();
    settle();
}

fn no_alert(app: &mut App) {
    app.core.autosave_problem = None;
    app.tick();
    settle();
}

#[test]
fn the_button_takes_room_only_while_there_is_an_alert() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, ui, _dir) = running();
    for _ in 1..12 {
        app.lock().add_page("Page", 4, 4);
    }
    for (scale, width) in [(1.0, 640.0), (1.5, 640.0), (2.0, 900.0), (1.5, 1700.0)] {
        ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        ui.window().set_size(LogicalSize::new(width, 420.0));
        for (bar, side) in [(0, 36.0), (1, 44.0), (2, 52.0)] {
            for (top, edit) in [(false, false), (true, true)] {
                let what = format!("{scale} {width} {bar} {top}");
                (app.prefs.bar_size, app.prefs.bar_top, app.edit_mode) = (bar, top, edit);
                no_alert(&mut app);
                let before = along(&ui);
                assert_eq!(before.iter().filter(|b| b.0 == ALERTS).count(), 0, "{what}");
                assert_eq!(before.len(), 15, "{what}: {before:?}");
                alert(&mut app);
                let with = along(&ui);
                let button = with.iter().find(|b| b.0 == ALERTS).expect("no button");
                assert!((button.2 - side).abs() <= 0.5, "{what}: {button:?}");
                // Edit, Page and All stay where they are; so do the tabs if there is room.
                assert_eq!(with[with.len() - 3..], before[before.len() - 3..], "{what}");
                assert_eq!(with.len(), 16, "{what}");
                let edit = with[with.len() - 3].1;
                assert!((edit - button.1 - button.2 - 8.0).abs() <= 1.0, "{what}: {with:?}");
                if width > 1600.0 && bar == 0 {
                    assert_eq!(with[..12], before[..12], "{what}: tabs moved for nothing");
                }
                no_alert(&mut app);
                assert_eq!(along(&ui), before, "{what}: the tabs have the room back");
            }
        }
    }
}

#[test]
fn no_tab_moves_under_a_finger_for_the_button() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, ui, _dir) = running();
    for _ in 1..12 {
        app.lock().add_page("Page", 4, 4);
    }
    ui.window().set_size(LogicalSize::new(640.0, 420.0));
    ui.show().unwrap();
    app.tick();
    settle();
    let before = along(&ui);
    let position = LogicalPosition::new(before[3].1 + 5.0, bar_middle(&ui) + menu_bar(&ui));
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    alert(&mut app);
    assert_eq!(along(&ui), before, "moved while pressed");
    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    settle();
    assert_eq!(along(&ui).len(), before.len() + 1, "no button after the release");
}

/// The app with its callbacks connected and its window laid out.
fn wired() -> (Rc<RefCell<App>>, MainWindow, tempfile::TempDir) {
    let (app, ui, dir) = running();
    let app = Rc::new(RefCell::new(app));
    super::wire(&ui, &app);
    app.borrow_mut().me = Rc::downgrade(&app);
    ui.window().set_size(LogicalSize::new(900.0, 560.0));
    ui.show().unwrap();
    tick(&app);
    (app, ui, dir)
}

fn tick(app: &Rc<RefCell<App>>) {
    app.borrow_mut().tick();
    settle();
}

/// A press and release at a point of the window without its menu bar, as the window's hook
/// and Slint have it.
fn click(app: &Rc<RefCell<App>>, ui: &MainWindow, x: f32, y: f32) {
    super::pressed_at(ui, x, y);
    let position = LogicalPosition::new(x, y + menu_bar(ui));
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    tick(app);
}

fn click_button(app: &Rc<RefCell<App>>, ui: &MainWindow) {
    let button = along(ui).into_iter().find(|b| b.0 == ALERTS).expect("no button");
    click(app, ui, button.1 + button.2 / 2.0, bar_middle(ui));
}

/// The list's left, top, right and bottom edges.
fn list(ui: &MainWindow) -> (f32, f32, f32, f32) {
    let on = |x: f32, y: f32| ui.invoke_on_alerts(x, y) && ui.invoke_bar_button_at(x, y) == 0;
    let points = (0..1800).flat_map(|x| (0..1120).map(move |y| (x as f32 / 2.0, y as f32 / 2.0)));
    let (mut l, mut t, mut r, mut b) = (f32::MAX, f32::MAX, 0.0f32, 0.0f32);
    for (x, y) in points.filter(|(x, y)| on(*x, *y)) {
        (l, t, r, b) = (l.min(x), t.min(y), r.max(x + 0.5), b.max(y + 0.5));
    }
    (l, t, r, b)
}

fn texts(ui: &MainWindow) -> Vec<String> {
    ui.get_alert_rows().iter().map(|r| r.text.into()).collect()
}

#[test]
fn the_list_opens_and_closes_by_its_button_escape_and_a_press_outside() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    let file = dir.path().join("a.wav");
    wav(&file, 48_000);
    app.borrow().lock().assign_file(0, 0, 0, &file).unwrap();
    app.borrow_mut().core.midi.errors = vec!["Pad: busy".into(), "Keys: busy".into()];
    tick(&app);
    assert_eq!(ui.get_alert_level(), 1);
    assert!(!ui.get_alerts_open(), "it opened by itself");
    for top in [false, true] {
        app.borrow_mut().prefs.bar_top = top;
        tick(&app);
        click_button(&app, &ui);
        assert!(ui.get_alerts_open());
        let (l, t, r, b) = list(&ui);
        assert_eq!((r - l, b - t), (440.0, 2.0 * 40.0 + 16.0));
        if top {
            assert_eq!(t, ui.get_bar_height() + 12.0);
        } else {
            assert_eq!(b, ui.get_wall_h() + 12.0 - 12.0);
        }
        // Its button again.
        click_button(&app, &ui);
        assert!(!ui.get_alerts_open());
        click_button(&app, &ui);
        // On it, nothing under it is pressed and it stays.
        let edit = app.borrow().edit_mode;
        click(&app, &ui, l + 200.0, t + 20.0);
        assert!(ui.get_alerts_open() && app.borrow().edit_mode == edit);
        let mut intents = Vec::new();
        app.borrow_mut().key(KeyCode::Escape, true, false, &mut intents);
        assert!(!ui.get_alerts_open() && intents.is_empty());
        app.borrow_mut().key(KeyCode::Escape, true, false, &mut intents);
        assert_eq!(intents.len(), 1, "then it is an ordinary key again");
        // A press outside closes it, and does what it does there: here, Edit.
        click_button(&app, &ui);
        let e = along(&ui).into_iter().find(|b| b.0 == 1).unwrap();
        click(&app, &ui, e.1 + 10.0, bar_middle(&ui));
        assert!(!ui.get_alerts_open() && app.borrow().edit_mode != edit, "the press was lost");
    }
}

#[test]
fn hot_keys_and_tiles_play_while_the_list_is_open() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    let file = dir.path().join("a.wav");
    wav(&file, 480_000);
    let tile = app.borrow().lock().assign_file(0, 0, 0, &file).unwrap();
    open_audio(&mut app.borrow_mut());
    let ready = |a: &App| a.core.snapshot().runtime[&tile].state == CartState::Ready;
    tick_until(&mut app.borrow_mut(), "ready to play", |a| !a.core.audio_opening() && ready(a));
    let key = BindingSource::Key { key: "Escape".into(), modifiers: Vec::new() };
    app.borrow().lock().set_binding(tile, key, Action::Play);
    app.borrow_mut().core.midi.errors = vec!["Pad: busy".into()];
    tick(&app);
    click_button(&app, &ui);
    assert!(!ui.global::<TextCommand>().get_typing());
    assert!(app.borrow().no_dialog_up() && app.borrow().key_gate.live.load(Relaxed), "hot keys are off");
    let playing = |a: &App| a.core.snapshot().runtime[&tile].state == CartState::Playing;
    // Escape is a trigger here: it plays, and the list stays.
    let mut intents = Vec::new();
    app.borrow_mut().key(KeyCode::Escape, true, false, &mut intents);
    app.borrow_mut().apply_intents(intents);
    tick_until(&mut app.borrow_mut(), "the hot key's tile", playing);
    assert!(ui.get_alerts_open());
    app.borrow_mut().apply_intents(vec![Intent::StopAll(true)]);
    tick_until(&mut app.borrow_mut(), "the stop", ready);
    // A press on the tile closes the list, and plays it.
    click(&app, &ui, ui.invoke_cell_x(0) + 5.0, ui.invoke_cell_y(0) + 5.0);
    assert!(!ui.get_alerts_open());
    tick_until(&mut app.borrow_mut(), "the pressed tile", playing);
}

/// Alerts of every kind, those that say why something waits included.
#[test]
fn only_its_button_opens_the_list() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    type Set = fn(&mut App, bool);
    let kinds: [(&str, Set); 6] = [
        ("closing", |a, on| a.core.closing_after_job = on.then(|| "Copying files…".into())),
        ("no audio", |a, on| a.core.audio_error = on.then(|| "x".into())),
        ("outputs", |a, on| a.core.output_errors = on.then(|| "x".into()).into_iter().collect()),
        ("MIDI", |a, on| a.core.midi.errors = on.then(|| "x".into()).into_iter().collect()),
        ("autosave", |a, on| a.core.autosave_problem = on.then(|| "x".into())),
        ("preferences", |a, on| a.core.prefs_problem = on.then(|| "x".into())),
    ];
    for (what, set) in kinds {
        set(&mut app.borrow_mut(), true);
        for _ in 0..3 {
            tick(&app);
            assert_eq!(texts(&ui).len(), 1, "{what}");
            assert!(!ui.get_alerts_open(), "{what}: it opened by itself");
        }
        click_button(&app, &ui);
        tick(&app);
        assert!(ui.get_alerts_open(), "{what}");
        set(&mut app.borrow_mut(), false);
        tick(&app);
        assert!(!ui.get_alerts_open(), "{what}: nothing is left to show");
        assert!(along(&ui).iter().all(|b| b.0 != ALERTS), "{what}");
    }

    // A session that waits to open: a tile plays, the file comes behind a question, and the
    // question is cancelled. From tile to tile it is one wait, and the button stays.
    let file = dir.path().join("a.wav");
    wav(&file, 48_000 * 30);
    let tile = app.borrow().lock().assign_file(0, 0, 0, &file).unwrap();
    open_audio(&mut app.borrow_mut());
    let is = |a: &App, state: CartState| a.core.snapshot().runtime[&tile].state == state;
    tick_until(&mut app.borrow_mut(), "ready", |a| {
        !a.core.audio_opening() && is(a, CartState::Ready)
    });
    // Each gap between two tiles is short, however long this computer takes over it: at
    // every frame a tile played just now.
    let short = |app: &Rc<RefCell<App>>| {
        app.borrow_mut().last_playing = Instant::now() + Duration::from_secs(3_600);
        tick(app);
    };
    let frames = |what: &str, state: CartState| {
        let until = Instant::now() + Duration::from_secs(20);
        while !is(&app.borrow(), state) {
            assert!(Instant::now() < until, "never: {what}");
            short(&app);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let play = || {
        app.borrow_mut().apply_intents(vec![Intent::EditPress(tile)]);
        frames("the tile", CartState::Playing);
    };
    play();
    {
        let mut a = app.borrow_mut();
        let (snap, mut i) = (a.core.snapshot(), Vec::new());
        a.core.request(PendingAction::Close, &snap, &mut i);
        a.core.open_any(dir.path().join("b.bubble"), &snap, &mut i);
        (a.core.prompts.confirm_change, a.core.prompts.confirm_discard) = (None, None);
        assert!(i.is_empty());
    }
    for _ in 0..3 {
        short(&app);
        assert_eq!(texts(&ui), ["\u{201c}b.bubble\u{201d} waits to open until nothing is playing"]);
        assert!(!ui.get_alerts_open(), "it opened by itself");
        app.borrow_mut().apply_intents(vec![Intent::StopAll(true)]);
        frames("the stop", CartState::Ready);
        short(&app);
        assert_eq!((texts(&ui).len(), ui.get_alert_level()), (1, 1), "gone between two tiles");
        assert!(!ui.get_alerts_open(), "it opened by itself");
        play();
    }
}

#[test]
fn a_page_name_being_typed_keeps_its_place_when_the_button_comes() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, _dir) = wired();
    for _ in 1..12 {
        app.borrow().lock().add_page("Page", 4, 4);
    }
    ui.window().set_size(LogicalSize::new(640.0, 420.0));
    app.borrow_mut().edit_mode = true;
    tick(&app);
    ui.invoke_start_rename(9);
    tick(&app);
    assert_eq!(ui.get_renaming(), 9);
    // The field is made when the window is next looked through; and what one `changed` sets,
    // the next hears of.
    let frame = || {
        let position = LogicalPosition::new(320.0, 200.0);
        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
        settle();
        settle();
    };
    frame();
    let tab = || along(&ui).into_iter().find(|b| b.0 == 109).unwrap();
    let field = || (ui.get_rename_x(), ui.get_rename_w());
    let near = |a: f32, b: f32| (a - b).abs() <= 1.0;
    let before = tab();
    let at = field();
    assert!(near(at.0, before.1) && near(at.1, before.2), "{at:?} is not {before:?}");
    alert(&mut app.borrow_mut());
    frame();
    let now = tab();
    assert!(before.1 - now.1 > before.2, "the tabs did not move: {before:?} {now:?}");
    let at = field();
    assert!(near(at.0, now.1) && near(at.1, now.2), "{at:?} is not {now:?}");
    // A press on it goes on with the name; one beside it, where it was, ends it.
    let y = ui.get_rename_y() + ui.get_rename_h() / 2.0;
    super::pressed_at(&ui, now.1 + now.2 / 2.0, y);
    tick(&app);
    assert_eq!(ui.get_renaming(), 9, "a press in the field ended the name");
    super::pressed_at(&ui, before.1 + before.2 / 2.0, y);
    tick(&app);
    assert_eq!(ui.get_renaming(), -1, "a press beside the field did not end it");
}

#[test]
fn files_dropped_on_the_list_go_nowhere() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    app.borrow_mut().core.midi.errors = vec!["Pad: busy".into(), "Keys: busy".into()];
    tick(&app);
    click_button(&app, &ui);
    let (l, t, r, b) = list(&ui);
    // On a tile hidden under it.
    let mut points = (0..100).map(|i| (l + (r - l) * i as f32 / 100.0, (t + b) / 2.0));
    let at = points.find(|p| ui.invoke_cell_at(p.0, p.1) >= 0).expect("no tile there");
    let sound = dir.path().join("a.wav");
    wav(&sound, 4_800);
    let session = dir.path().join("b.bubble");
    bubble_project::io::save(&mut bubble_control::Controller::new_project("B"), &session).unwrap();
    let drop = |file: &std::path::Path| {
        let mut a = app.borrow_mut();
        let mut intents = Vec::new();
        a.drops = vec![file.into()];
        a.finish_drop_at(Some(at), &mut intents);
        // A sound asks for a session to be made for it first.
        !intents.is_empty() || a.core.opening.is_some() || a.core.prompts.new_session.is_some()
    };
    assert_eq!(super::drop_cell(&ui, at), -1, "the hidden tile is marked");
    assert!(!drop(&sound) && !drop(&session), "taken by what is under the list");
    assert!(ui.get_alerts_open());
    // Closed, the same place takes them.
    click_button(&app, &ui);
    assert!(super::drop_cell(&ui, at) >= 0 && drop(&sound));
}

#[test]
fn an_x_dismisses_its_own_row_and_the_last_takes_the_button_away() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, _dir) = wired();
    let names = ["Pad", "Keys", "Wheel", "Faders", "Pedal"];
    app.borrow_mut().core.midi.errors = names.iter().map(|n| format!("{n}: busy")).collect();
    // The list hangs from its upper edge: with a row gone, those below it move up.
    app.borrow_mut().prefs.bar_top = true;
    tick(&app);
    click_button(&app, &ui);
    let (l, t, ..) = list(&ui);
    let before = texts(&ui);
    assert_eq!(before.len(), 5);
    // The second row's X is pressed, and the row above it goes while it is held: another row
    // is under the pointer when it is let go.
    let position = LogicalPosition::new(l + 28.0, t + 8.0 + 60.0 + menu_bar(&ui));
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    app.borrow_mut().core.midi.errors.retain(|e| !before[0].ends_with(e.as_str()));
    tick(&app);
    assert_eq!(texts(&ui), before[1..], "the rows below move up, and no more");
    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    tick(&app);
    assert_eq!(texts(&ui), before[2..], "not the row it was pressed on, and that only");
    // It stands on its lower edge: a row comes on top, and one below goes.
    app.borrow_mut().prefs.bar_top = false;
    tick(&app);
    for more in [true, false] {
        let (l, _, _, b) = list(&ui);
        let before = texts(&ui);
        let position = LogicalPosition::new(l + 28.0, b - 8.0 - 60.0 + menu_bar(&ui));
        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
        ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        let errors = |f: &dyn Fn(&mut Vec<String>)| f(&mut app.borrow_mut().core.midi.errors);
        let (pressed, last) = (before[before.len() - 2].clone(), before[before.len() - 1].clone());
        let mut left = before.clone();
        left.retain(|x| *x != pressed);
        if more {
            errors(&|e| e.push("Mixer: busy".into()));
            left.insert(0, "MIDI: Mixer: busy".into());
        } else {
            errors(&|e| e.retain(|e| !last.ends_with(e.as_str())));
            left.pop();
        }
        tick(&app);
        ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        tick(&app);
        assert_eq!(texts(&ui), left, "more: {more}");
    }
    while let [_, ..] = texts(&ui).as_slice() {
        let n = texts(&ui).len();
        let (l, t, ..) = list(&ui);
        click(&app, &ui, l + 28.0, t + 28.0);
        assert_eq!(texts(&ui).len(), n - 1);
    }
    assert!(!ui.get_alerts_open());
    assert!(along(&ui).iter().all(|b| b.0 != ALERTS), "the button is still there");
}

#[test]
fn more_rows_than_fit_scroll_inside_the_window() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, _dir) = wired();
    ui.window().set_size(LogicalSize::new(640.0, 420.0));
    app.borrow_mut().core.midi.errors = (0..12).map(|i| format!("Pad {i:02}: busy")).collect();
    tick(&app);
    click_button(&app, &ui);
    let (l, t, _, b) = list(&ui);
    assert!(t >= 8.0 && b == ui.get_wall_h(), "{t} {b}");
    // To the end: the last row's X is the one above the list's lower edge.
    let position = LogicalPosition::new(l + 200.0, t + 60.0 + menu_bar(&ui));
    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    let scrolled = WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -4000.0 };
    ui.window().dispatch_event(scrolled);
    let last = texts(&ui).pop().unwrap();
    click(&app, &ui, l + 28.0, b - 28.0);
    assert_eq!(texts(&ui).len(), 11);
    assert!(!texts(&ui).contains(&last), "another row went");
}

#[test]
fn the_button_acts_at_once_with_quick_edit_open() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    let file = dir.path().join("a.wav");
    wav(&file, 4_800);
    let tile = app.borrow().lock().assign_file(0, 0, 0, &file).unwrap();
    app.borrow_mut().edit_mode = true;
    alert(&mut app.borrow_mut());
    app.borrow_mut().open_quick_edit(tile, 0);
    tick(&app);
    assert!(app.borrow().quick_edit.is_some());
    click_button(&app, &ui);
    assert!(ui.get_alerts_open() && app.borrow().quick_edit.is_none());
}

/// A click on the button of the list's first row.
fn click_action(app: &Rc<RefCell<App>>, ui: &MainWindow) {
    let (_, t, r, _) = list(ui);
    click(app, ui, r - 60.0, t + 28.0);
}

#[test]
fn a_row_s_button_opens_what_puts_it_right() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    let file = dir.path().join("Goal horn.wav");
    wav(&file, 4_800);
    app.borrow().lock().assign_file(0, 0, 0, &file).unwrap();
    std::fs::remove_file(&file).unwrap();
    open_audio(&mut app.borrow_mut());
    tick_until(&mut app.borrow_mut(), "the missing file", |a| {
        !a.core.audio_opening() && !a.core.snapshot().missing.is_empty()
    });
    tick(&app);
    let row = ui.get_alert_rows().row_data(0).unwrap();
    assert_eq!((row.text.as_str(), row.action), ("Goal horn.wav missing", 2));
    assert_eq!((row.red, row.can_dismiss), (true, false));
    click_button(&app, &ui);
    click_action(&app, &ui);
    assert!(!ui.get_alerts_open());
    assert_eq!(SEEN.take(), ["1 audio file is missing."], "the question to locate it");
    app.borrow_mut().core.output_errors = vec!["Output B (USB) silent until it returns".into()];
    tick(&app);
    click_button(&app, &ui);
    assert_eq!(ui.get_alert_rows().row_data(0).unwrap().action, 1);
    assert!(app.borrow().settings.is_none());
    click_action(&app, &ui);
    assert!(!ui.get_alerts_open());
    let app = app.borrow();
    let settings = app.settings.as_ref().expect("Settings did not open");
    assert_eq!(settings.win.get_section(), 2, "not on its page of outputs");
}

#[test]
fn a_file_that_could_not_be_read_is_located_itself() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = running();
    let file = dir.path().join("long.wav");
    wav(&file, 4_800);
    app.lock().assign_file(0, 0, 0, &file).unwrap();
    open_audio(&mut app);
    let armed = |a: &App| a.lock().asset_at(&file).is_some();
    tick_until(&mut app, "the file", |a| !a.core.audio_opening() && armed(a));
    app.core.could_not_read(file.display().to_string());
    app.tick();
    let id = app.core.alerts().find(|a| a.kind == Kind::Unread).unwrap().id;
    assert!(!app.core.files.in_progress());
    app.alert_action(id);
    // (Not a frame more: it would open the system's panel.)
    assert!(app.core.files.in_progress() && !app.relink);
    app.core.dismiss_alert(id);
    app.alert_action(id);
}

/// Open, play, edit, save, stop, close, and open again: the page bar shows nothing of the alerts at any
/// moment of it.
#[test]
fn normal_use_shows_no_button_and_no_list() {
    if !own_process::is_here() {
        return;
    }
    let (app, ui, dir) = wired();
    let file = bubble_project::session::create_session_folder(dir.path(), "Show").unwrap();
    bubble_project::io::save(&mut bubble_control::Controller::new_project("Show"), &file).unwrap();
    let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    wav(&a, 48_000 * 30);
    wav(&b, 24_000);

    let frames = |what: &str, done: &dyn Fn(&App) -> bool| {
        let until = Instant::now() + Duration::from_secs(20);
        // And a little after it is done.
        let mut more = 20;
        while more > 0 {
            assert!(Instant::now() < until, "never: {what}");
            tick(&app);
            // Dropouts count too. The test device has no timing to miss: it could only have
            // one if its thread, or the one that reads the files, stood still for 2 s.
            assert_eq!(texts(&ui), [""; 0], "{what}");
            assert_eq!((ui.get_alert_level(), ui.get_alerts_open()), (0, false), "{what}");
            assert!(along(&ui).iter().all(|b| b.0 != ALERTS), "{what}: the button");
            if done(&app.borrow()) {
                more -= 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let give = |intents: Vec<Intent>| app.borrow_mut().apply_intents(intents);
    let idle = |a: &App| {
        !a.core.has_jobs() && !a.core.has_unapplied_work() && !a.core.session_loading()
            && a.core.opening.is_none() && !a.core.audio_opening() && a.core.snapshot().pending == 0
    };
    let playing = |a: &App| super::playing_count(&a.core.snapshot());
    let session = |a: &App| a.lock().path().is_some();

    open_audio(&mut app.borrow_mut());
    frames("the start", &idle);
    give(vec![Intent::Open(file.clone())]);
    frames("opening", &|a| idle(a) && session(a));
    give(vec![Intent::AssignFiles(0, 0, 0, vec![a, b])]);
    frames("adding files", &|a| idle(a) && a.lock().project().carts().count() == 2);
    let tiles: Vec<_> = app.borrow().lock().project().carts().map(|(_, c)| c.cart.id).collect();
    app.borrow_mut().edit_mode = false;
    tick(&app);
    click(&app, &ui, ui.invoke_cell_x(0) + 5.0, ui.invoke_cell_y(0) + 5.0);
    click(&app, &ui, ui.invoke_cell_x(1) + 5.0, ui.invoke_cell_y(1) + 5.0);
    frames("playing", &|a| playing(a) > 0);
    app.borrow_mut().edit_mode = true;
    app.borrow_mut().open_quick_edit(tiles[1], 1);
    frames("quick edit", &|a| a.quick_edit.is_some());
    app.borrow_mut().qe_edit(&mut Vec::new(), |c| c.label = "Sting".into());
    app.borrow().lock().edit_cart(tiles[0], |c| c.label = "Bed".into());
    app.borrow_mut().close_quick_edit();
    give(vec![Intent::AddPage]);
    frames("editing while playing", &|a| playing(a) > 0 && a.lock().is_dirty());
    give(vec![Intent::Save]);
    frames("saving", &|a| idle(a) && !a.lock().is_dirty());
    give(vec![Intent::StopAll(false)]);
    frames("stopping", &|a| playing(a) == 0);
    let close = |what: &str| {
        give(vec![Intent::CloseSession]);
        frames(what, &|a| idle(a) && !session(a));
    };
    close("closing");
    // Opened again, its files are looked for and read from the start.
    give(vec![Intent::Open(file.clone())]);
    frames("opening it again", &|a| idle(a) && session(a));
    let ready = |a: &App| {
        let snap = a.core.snapshot();
        let count = snap.runtime.values().filter(|r| r.state == CartState::Ready).count();
        count == 2 && snap.missing.is_empty()
    };
    frames("its tiles", &ready);
    app.borrow_mut().edit_mode = false;
    tick(&app);
    click(&app, &ui, ui.invoke_cell_x(0) + 5.0, ui.invoke_cell_y(0) + 5.0);
    frames("playing it again", &|a| playing(a) > 0);
    give(vec![Intent::StopAll(true)]);
    frames("stopping again", &|a| playing(a) == 0);
    close("closing again");
}

/// Slint's in-memory window, kept to draw it.
#[derive(Default)]
struct Drawn(Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>>);

impl Platform for Drawn {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.0.borrow_mut().get_or_insert_with(|| w.clone());
        Ok(w)
    }
}

/// The window as drawn: its width and its pixels.
fn draw(w: &MinimalSoftwareWindow) -> (usize, Vec<Rgb8Pixel>) {
    let size = w.size();
    let width = size.width as usize;
    let mut out = vec![Rgb8Pixel::default(); width * size.height as usize];
    w.request_redraw();
    assert!(w.draw_if_needed(|r| {
        r.render(&mut out, width);
    }));
    (width, out)
}

/// `BUBBLE_TEST_SHOTS=<folder>` keeps the pictures, to be looked at.
fn keep(name: &str, (width, pixels): &(usize, Vec<Rgb8Pixel>)) {
    let Some(dir) = std::env::var_os("BUBBLE_TEST_SHOTS") else { return };
    let file = std::fs::File::create(std::path::Path::new(&dir).join(name)).unwrap();
    let mut e = png::Encoder::new(file, *width as u32, (pixels.len() / width) as u32);
    e.set_color(png::ColorType::Rgb);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    e.write_header().unwrap().write_image_data(&bytes).unwrap();
}

#[test]
fn the_button_and_the_list_are_sharp_at_every_scale() {
    if !own_process::is_here() {
        return;
    }
    let drawn = Drawn::default();
    let window = drawn.0.clone();
    let (mut app, ui, dir) = app_on(Box::new(drawn));
    (app.started, app.start_answered, app.first_tick) = (true, true, false);
    let window = window.borrow().clone().unwrap();
    ui.show().unwrap();
    app.core.midi.errors = vec![
        "Launchpad: it is in use by another program".into(),
        "Keystation 49 MK3 (port 2): it could not be opened by the system just now".into(),
    ];
    let scales = [(1.0, 100), (1.5, 150), (2.0, 200)];
    for (red, (scale, percent)) in [false, true].into_iter().flat_map(|r| scales.map(|s| (r, s))) {
        if red && app.core.snapshot().missing.is_empty() {
            let file = dir.path().join("Goal horn.wav");
            wav(&file, 4_800);
            app.lock().assign_file(0, 0, 0, &file).unwrap();
            std::fs::remove_file(&file).unwrap();
            open_audio(&mut app);
            tick_until(&mut app, "the missing file", |a| !a.core.snapshot().missing.is_empty());
            app.core.output_errors = vec!["Output B (USB) silent until it returns".into()];
        }
        ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        ui.window().set_size(PhysicalSize::new((900.0 * scale) as u32, (560.0 * scale) as u32));
        for dark in [true, false] {
            app.prefs.appearance = if dark { Appearance::Dark } else { Appearance::Light };
            ui.global::<crate::Theme>().set_appearance(if dark { 2 } else { 1 });
            app.prefs.bar_top = red && percent == 150 && !dark;
            ui.set_alerts_open(false);
            app.tick();
            ui.set_alerts_open(true);
            app.tick();
            settle();
            // The fade in is over.
            std::thread::sleep(Duration::from_millis(200));
            settle();
            let shot = draw(&window);
            let look = if dark { "dark" } else { "light" };
            let colour = if red { "red" } else { "yellow" };
            keep(&format!("alerts-{look}-{colour}-{percent}.png"), &shot);

            // The button's line down its left edge: whole pixels of the one
            // colour, with nothing in between beside it.
            let theme = ui.global::<crate::Theme>();
            let line = if red { theme.get_alert_red() } else { theme.get_alert_yellow() };
            let line = line.to_argb_u8();
            let is = |p: Rgb8Pixel, c: slint::RgbaColor<u8>| (p.r, p.g, p.b) == (c.red, c.green, c.blue);
            let at = |x: f32, y: f32| shot.1[y as usize * shot.0 + x as usize];
            let button = along(&ui).into_iter().find(|b| b.0 == ALERTS).unwrap();
            // Within the half dp that was measured in.
            let near = (button.1 * scale).round();
            let middle = ((bar_middle(&ui) + menu_bar(&ui)) * scale).round();
            let strip = at(near - 4.0, middle);
            let left = (-2..3).map(|d| near + d as f32).find(|x| at(*x, middle) != strip).unwrap();
            for i in 0..(2.0 * scale) as i32 {
                let p = at(left + i as f32, middle);
                assert!(is(p, line), "{percent} {look} {colour}: {p:?} is not {line:?}");
            }
        }
    }
}
