//! Quick edit while the session changes behind it, with the app itself on Slint's in-memory
//! window: nothing is shown.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bubble_core::Intent;
use bubble_core::prefs::OutputPref;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, SharedString};
use uuid::Uuid;

use super::App;
use super::setup_tests::{app, wav};
use crate::{TextCommand, own_process};

/// A session with the groups A, B, C and D, and Quick edit open on a tile without one.
fn opened(app: &mut App, dir: &std::path::Path) -> (Uuid, Vec<Uuid>) {
    let mut groups = app.lock().project().groups[..1].to_vec();
    let first = groups.pop().unwrap();
    for name in ["A", "B", "C", "D"] {
        let mut g = first.clone();
        (g.id, g.name) = (Uuid::new_v4(), name.into());
        groups.push(g);
    }
    let ids = groups.iter().map(|g| g.id).collect();
    app.lock().set_groups(groups);
    let file = dir.join("x.wav");
    wav(&file, 4800);
    let tile = app.lock().assign_file(0, 0, 0, &file).unwrap();
    app.edit_mode = true;
    app.open_quick_edit(tile, 0);
    app.tick();
    (tile, ids)
}

fn delete(app: &mut App, group: Uuid) {
    app.apply_intents(vec![Intent::RemoveGroup(group)]);
}

/// The rows of the list a drop-down of the panel opens.
fn list(app: &mut App, field: &str) -> Vec<String> {
    app.choice_menu(field, 0.0, 0.0);
    app.ui.upgrade().unwrap().get_popup_rows().iter().map(|r| r.text.into()).collect()
}

fn choose(app: &mut App, row: usize) {
    let mut intents = Vec::new();
    app.popup_chosen(row, &mut intents);
    app.apply_intents(intents);
    app.tick();
}

const ALL: [&str; 4] = ["Group 1: A", "Group 2: B", "Group 3: C", "Group 4: D"];

#[test]
fn choosing_a_group_sets_the_one_that_was_shown() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (tile, ids) = opened(&mut app, dir.path());
    let group = |app: &App| app.lock().project().cart(tile).unwrap().group;
    app.close_quick_edit();
    delete(&mut app, ids[2]);
    app.open_quick_edit(tile, 0);
    app.tick();
    // Back again, with Quick edit open.
    app.apply_intents(vec![Intent::Undo]);
    app.tick();
    let rows = list(&mut app, "group");
    let d = rows.iter().position(|r| r.ends_with(": D")).unwrap();
    choose(&mut app, d);
    assert_eq!(group(&app), Some(ids[3]), "another group than the one chosen");
    assert_eq!(rows[1..], ALL);
}

#[test]
fn a_choice_holds_though_the_session_changes_while_the_list_is_open() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    app.core.prefs.outputs = vec![OutputPref::system_default(); 3];
    let (tile, ids) = opened(&mut app, dir.path());
    let cart = |app: &App| app.lock().project().cart(tile).unwrap().clone();
    let settle = |app: &mut App, ms: u32| {
        app.lock().edit_settings(|s| s.default_fade_out_ms = ms);
        app.tick();
    };
    assert_eq!(list(&mut app, "group")[1..], ALL);
    delete(&mut app, ids[1]);
    app.tick();
    choose(&mut app, 4);
    assert_eq!(cart(&app).group, Some(ids[3]));
    // The one chosen has gone meanwhile: nothing changes, and there is nothing to undo.
    assert_eq!(list(&mut app, "group")[2], "Group 2: C");
    delete(&mut app, ids[2]);
    app.tick();
    let before = (app.lock().undo_mark(), app.qe_gen);
    choose(&mut app, 2);
    assert_eq!(cart(&app).group, Some(ids[3]));
    assert_eq!((app.lock().undo_mark(), app.qe_gen), before, "changed, or the panel came in again");
    // The panel's next edit is made from what the tile is.
    assert!(app.qe_cart == Some(cart(&app)), "the panel has a group the tile has not");
    // None can always be chosen.
    list(&mut app, "group");
    choose(&mut app, 0);
    assert_eq!(cart(&app).group, None);

    // A fade of a length of the tile's own is offered last, until it is undone.
    app.apply_intents(vec![{
        let was = cart(&app);
        let mut new = was.clone();
        new.fade_out = Some(bubble_project::FadeSpec::ms(1234));
        Intent::ReplaceCart(Box::new(was), Box::new(new))
    }]);
    app.tick();
    let rows = list(&mut app, "fade");
    app.apply_intents(vec![Intent::Undo]);
    settle(&mut app, 700);
    assert_eq!(cart(&app).fade_out, None);
    choose(&mut app, rows.len() - 1);
    assert_eq!(cart(&app).fade_out.map(|f| f.ms), Some(1234));

    // An output is its letter.
    let rows = list(&mut app, "output");
    assert!(rows[1].starts_with("Output B"), "{rows:?}");
    assert_eq!(cart(&app).output, "A");
    choose(&mut app, 1);
    assert_eq!(cart(&app).output, "B");
}

/// The session still shows the tile as it was while a file is looked at: what the Speed Bar
/// puts back then is an edit all the same.
#[test]
fn a_speed_bar_puts_back_a_value_whose_change_still_waits() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let (tile, _) = opened(&mut app, dir.path());
    let speeds = |app: &App| {
        let c = app.lock().project().cart(tile).unwrap().clone();
        (c.speed, c.slowdown_ms, c.speedup_ms)
    };
    let mut b = crate::speedbar::SpeedBar::new(crate::SpeedBarWindow::new().unwrap(), tile);
    // The first of the times is not what they are.
    let was = speeds(&app);
    let shown = app.core.snapshot();
    let mut waiting = Vec::new();
    b.speed(1.5, &shown, &mut waiting);
    b.action("reset", &shown, &mut waiting);
    for pick in ["pick-x0", "pick-x1"] {
        for i in [0, 2] {
            b.action(pick, &shown, &mut waiting);
            b.time_chosen(i, &mut waiting);
        }
    }
    app.apply_intents(waiting);
    assert_eq!(was, (1.0, 2000, 2000), "the times chosen last are not those it had");
    assert_eq!(speeds(&app), was, "what was put back is lost");
    // And they are edits.
    let mut i = Vec::new();
    b.speed(1.5, &app.core.snapshot(), &mut i);
    app.apply_intents(i);
    assert_eq!(speeds(&app), (1.5, 2000, 2000));
}

#[test]
fn an_output_no_longer_set_up_is_marked_while_the_panel_is_open() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, ui, dir) = app();
    app.core.prefs.outputs = vec![OutputPref::system_default(); 3];
    opened(&mut app, dir.path());
    list(&mut app, "output");
    choose(&mut app, 1);
    assert_eq!((ui.get_qe().output_name.as_str(), ui.get_qe().output_warn), ("Output B", false));
    let panel = app.qe_gen;
    app.core.prefs.outputs[1] = OutputPref::not_set_up();
    app.tick();
    assert!(ui.get_qe().output_warn, "not marked");
    app.core.prefs.outputs[1] = OutputPref::system_default();
    app.tick();
    assert!(!ui.get_qe().output_warn, "still marked");
    assert_eq!(app.qe_gen, panel, "the panel came in again");
}

#[test]
fn the_panel_follows_the_session_without_a_break_in_the_typing() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, ui, dir) = app();
    let (tile, ids) = opened(&mut app, dir.path());
    let app = Rc::new(RefCell::new(app));
    super::wire(&ui, &app);
    ui.show().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1200, 900));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let press = |text: SharedString| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text });
    };
    // What is typed, without the name it was given ("x"): before or after that.
    let typed = || app.borrow().lock().project().cart(tile).unwrap().label.replace('x', "");
    let tick = || app.borrow_mut().tick();
    // The panel's tile in D, then to its label field.
    list(&mut app.borrow_mut(), "group");
    choose(&mut app.borrow_mut(), 4);
    assert_eq!(ui.get_qe().group_name, "Group 4: D");
    let generation = || ui.get_qe_gen().row_data(0);
    let shown = generation();
    assert!(shown.is_some());
    let until = Instant::now() + Duration::from_secs(20);
    while !ui.global::<TextCommand>().get_typing() {
        assert!(Instant::now() < until, "the label never has the keyboard");
        press(Key::Tab.into());
        tick();
    }
    for t in ["a", "b"] {
        press(t.into());
    }
    press(Key::LeftArrow.into());
    tick();
    assert_eq!(typed(), "ab");
    // The gain by its buttons, which show it themselves.
    ui.invoke_qe_gain(-3.0);
    tick();

    delete(&mut app.borrow_mut(), ids[0]);
    tick();
    assert_eq!(ui.get_qe().group_name, "Group 3: D");
    app.borrow().lock().edit_settings(|s| s.default_fade_out_ms = 700);
    tick();
    assert_eq!(ui.get_qe().fade_name, "Default (0.7 s)");
    // It still has the keyboard, and the next letter goes where the last one did.
    press("c".into());
    tick();
    assert_eq!(typed(), "acb");
    assert_eq!(ui.get_qe().gain, -3.0, "back to the gain it opened with");
    assert_eq!(generation(), shown, "the panel came in again");
}
