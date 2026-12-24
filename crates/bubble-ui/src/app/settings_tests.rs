//! The session's pages of Settings, with the app itself on Slint's in-memory window: nothing
//! is shown. Each in a process of its own.

use bubble_core::Intent;
use bubble_project::{BindingSource, HAlign, StepScope, VAlign};

use super::setup_tests::app;
use super::{App, Dialog};
use crate::own_process;

/// The choices of a pop-up, and which is ticked.
fn list(app: &mut App, field: &str) -> (usize, Option<usize>) {
    let snap = app.core.snapshot();
    let s = app.session_settings.as_mut().unwrap();
    s.choices(field, 0, &snap);
    let rows: Vec<_> = slint::Model::iter(&s.win.get_popup_rows()).collect();
    (rows.len(), rows.iter().position(|r| r.checked))
}

#[test]
fn each_settings_edit_changes_only_what_it_changed() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, _dir) = app();
    app.open_settings(Some(6));
    let groups: Vec<_> = app.lock().project().groups.iter().map(|g| g.id).collect();
    assert!(groups.len() > 3);

    // All made of what is shown now, as while a file is still looked at: none of them is
    // shown before the last is made.
    let mut i = Vec::new();
    let snap = app.core.snapshot();
    let lists = ["audio-files", "fade", "retrigger", "duplicates", "scope", "typeface"];
    let chosen = lists.map(|field| {
        let (rows, ticked) = list(&mut app, field);
        let other = (ticked.unwrap() + 1) % rows;
        app.session_settings.as_mut().unwrap().chosen(other as i32, &snap, &mut i);
        other
    });
    let s = app.session_settings.as_mut().unwrap();
    s.slider("label-size", 1.5, &mut i);
    s.slider("small-size", 2.0, &mut i);
    s.chose("h-align", 2, &mut i);
    s.chose("v-align", 0, &mut i);
    s.action("step-on", 0, &snap, &mut i);
    s.action("step-loop", 0, &snap, &mut i);
    s.action("step-scope", 1, &snap, &mut i);
    s.edited("step-from", 0, "3", &snap, &mut i);
    s.edited("step-to", 0, "9", &snap, &mut i);
    s.edited("group", 0, "Beds", &snap, &mut i);
    s.edited("group", 1, "Stings", &snap, &mut i);
    s.action("remove-group", 2, &snap, &mut i);
    s.action("add-group", 0, &snap, &mut i);
    // The one with tiles, once its question is answered.
    app.delete_group = Some(groups[3]);
    app.dialog = Some(Dialog::DeleteGroup);
    app.dialog_button(0, &mut i);
    // Learned meanwhile, by a key.
    let key = BindingSource::Key { key: "KeyP".into(), modifiers: Default::default() };
    app.lock().edit_settings(|s| s.step_to_next.play = vec![key.clone()]);
    app.apply_intents(i);

    for (field, row) in lists.into_iter().zip(chosen) {
        assert_eq!(list(&mut app, field).1, Some(row), "{field}");
    }
    let c = app.lock();
    let st = &c.project().settings;
    let d = &st.display;
    assert_eq!((d.label_size, d.small_size), (1.5, 2.0));
    assert_eq!((d.h_align, d.v_align), (HAlign::Right, VAlign::Top));
    let step = &st.step_to_next;
    assert!(step.enabled && step.looping);
    assert_eq!((step.scope, step.from, step.to), (StepScope::Range, 3, 9));
    assert_eq!(step.play, [key]);
    let now = &c.project().groups;
    assert_eq!((now[0].name.as_str(), now[1].name.as_str()), ("Beds", "Stings"));
    assert!(!now.iter().any(|g| g.id == groups[2] || g.id == groups[3]));
    assert_eq!(now.len(), groups.len() - 1);
}

#[test]
fn a_page_is_renamed_and_resized_wherever_it_is_by_then() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, _dir) = app();
    app.apply_intents(vec![Intent::AddPage, Intent::AddPage]);
    app.open_settings(Some(4));
    let start = app.lock().project().clone();
    let ids: Vec<_> = start.pages.iter().map(|p| p.id).collect();
    // What is still waiting for a file to be looked at as the second page is edited.
    let changes = [
        ("nothing", vec![], Some(1)),
        ("deletion", vec![Intent::RemovePage(0)], Some(0)),
        ("move", vec![Intent::MovePage(1, 2)], Some(2)),
        ("its own deletion", vec![Intent::RemovePage(1)], None),
    ];
    for (what, before, place) in changes {
        app.lock().replace_project(start.clone(), None);
        let snap = app.core.snapshot();
        let mut i = before;
        let s = app.session_settings.as_mut().unwrap();
        s.edited("page", 1, "Mine", &snap, &mut i);
        s.action("rows-up", 1, &snap, &mut i);
        app.apply_intents(i);
        let c = app.lock();
        for (at, p) in c.project().pages.iter().enumerate() {
            let was = start.pages.iter().find(|w| w.id == p.id).unwrap();
            if Some(at) == place {
                assert_eq!(p.id, ids[1], "{what}");
                assert_eq!((p.name.as_str(), p.rows), ("Mine", was.rows + 1), "{what}");
            } else {
                assert_eq!((&p.name, p.rows), (&was.name, was.rows), "{what}");
            }
        }
        assert!(app.core.prompts.error.is_none(), "{what}");
    }
}

#[test]
fn rows_and_columns_added_while_others_wait_are_all_kept() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, _dir) = app();
    app.open_settings(Some(4));
    let start = app.lock().project().clone();
    let (rows, cols) = (start.pages[0].rows, start.pages[0].cols);
    let ways = [
        (["rows-up", "cols-up"], (rows + 1, cols + 1)),
        (["cols-down", "rows-up"], (rows + 1, cols - 1)),
        (["rows-down", "cols-down"], (rows - 1, cols - 1)),
    ];
    for (edits, size) in ways {
        app.lock().replace_project(start.clone(), None);
        // Both made of the size that is shown, as while a file is still looked at.
        let snap = app.core.snapshot();
        let mut i = Vec::new();
        for edit in edits {
            app.session_settings.as_mut().unwrap().action(edit, 0, &snap, &mut i);
        }
        app.apply_intents(i);
        let c = app.lock();
        let page = &c.project().pages[0];
        assert_eq!((page.rows, page.cols), size, "{edits:?}");
    }
}
