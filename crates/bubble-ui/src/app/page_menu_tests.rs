//! The page tab's menu, "Delete the page?" and a page's name being typed while the pages change behind them, with the app itself on Slint's
//! in-memory window: nothing is shown.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use bubble_core::Intent;
use bubble_core::dialogs::Purpose;
use bubble_core::menu::Cmd;
use bubble_project::Project;
use slint::{ComponentHandle, Model};

use super::App;
use super::setup_tests::{app, wav};
use crate::alerts::{Alerts, Screen};
use crate::own_process;

const ITEMS: [&str; 6] = ["rename", "copy page", "paste page", "clear page", "delete page", "grid"];

/// Pages One, Two and Three, each with a tile of its own name.
fn pages(app: &mut App, dir: &Path) -> Project {
    app.edit_mode = true;
    app.apply_intents(vec![Intent::AddPage, Intent::AddPage]);
    for (i, name) in ["One", "Two", "Three"].into_iter().enumerate() {
        let file = dir.join(format!("{name}.wav"));
        wav(&file, 4800);
        app.lock().assign_file(i, 0, 0, &file).unwrap();
        let page = app.lock().project().pages[i].id;
        app.apply_intents(vec![Intent::RenamePage(page, name.into())]);
    }
    app.lock().project().clone()
}

/// The place in the menu that is open of `item`; for the grid, of another size.
fn row(app: &App, item: &str) -> usize {
    let ui = app.ui.upgrade().unwrap();
    let id = if item == "grid" {
        ui.get_popup_sub().iter().find(|r| r.enabled && !r.checked).map(|r| r.id)
    } else {
        let all = ui.get_popup_rows().iter().chain(ui.get_popup_tail().iter()).collect::<Vec<_>>();
        let mut on = all.into_iter().filter(|r| r.enabled);
        on.find(|r| r.text.to_lowercase().starts_with(item)).map(|r| r.id)
    };
    id.unwrap_or_else(|| panic!("no {item}")) as usize
}

/// The session as it was, the menu of page Two opened, `then` done, and `item` chosen. The
/// session just before the choice.
fn choose(app: &mut App, project: &Project, item: &str, then: impl Fn(&mut App)) -> Project {
    app.lock().replace_project(project.clone(), None);
    (app.renaming, app.delete_page) = (None, None);
    let three = app.lock().copy_page(2);
    app.page_clip = three;
    app.page_menu(1, 0.0, 0.0);
    let row = row(app, item);
    then(app);
    let before = app.lock().project().clone();
    let mut intents = Vec::new();
    app.popup_chosen(row, &mut intents);
    app.apply_intents(intents);
    before
}

#[test]
fn the_page_menu_acts_on_the_page_it_was_opened_on() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let project = pages(&mut app, dir.path());
    // Page One goes, and page Two is the first.
    let moved = |a: &mut App| a.apply_intents(vec![Intent::RemovePage(0)]);
    for item in ITEMS {
        let before = choose(&mut app, &project, item, moved);
        assert_eq!(before.pages[0].name, "Two");
        let c = app.lock();
        let now = &c.project().pages;
        assert!(now[1] == before.pages[1], "{item}: page Three changed");
        let labels: Vec<_> = now[0].cells.iter().map(|c| c.cart.label.as_str()).collect();
        match item {
            "rename" => assert_eq!(app.renaming.map(|(tab, _)| tab), Some(0)),
            "copy page" => assert_eq!(app.page_clip.as_ref().unwrap().name, "Two"),
            "paste page" => assert_eq!(labels, ["Three"]),
            "clear page" => assert!(labels.is_empty()),
            "delete page" => {
                let asked = app.delete_page.map(|at| at.id);
                assert_eq!(asked, Some(before.pages[0].id));
            }
            _ => {
                let size = |p: &bubble_project::Page| (p.rows, p.cols);
                assert_ne!(size(&now[0]), size(&before.pages[0]));
            }
        }
    }
}

#[test]
fn the_page_menu_does_nothing_once_its_page_has_gone() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let project = pages(&mut app, dir.path());
    let deleted = |a: &mut App| a.apply_intents(vec![Intent::RemovePage(1)]);
    // A copy of the session: its pages are not those of the one the menu was opened in.
    let other = |a: &mut App| {
        let copy = a.lock().project().clone();
        a.lock().replace_project(copy, None);
    };
    for item in ITEMS {
        for (way, then) in [("deleted", &deleted as &dyn Fn(&mut App)), ("another session", &other)] {
            let before = choose(&mut app, &project, item, then);
            assert!(*app.lock().project() == before, "{item}, {way}: changed");
            assert!(app.renaming.is_none() && app.delete_page.is_none(), "{item}, {way}");
            assert_eq!(app.page_clip.as_ref().unwrap().name, "Three", "{item}, {way}");
        }
    }
}

#[test]
fn the_menu_of_an_empty_cell_acts_on_the_page_it_was_opened_on() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let project = pages(&mut app, dir.path());
    app.tick();
    // (No frame from here on: it would show the file panel that is asked for.)
    let moved = |a: &mut App| a.apply_intents(vec![Intent::RemovePage(0)]);
    let deleted = |a: &mut App| a.apply_intents(vec![Intent::RemovePage(1)]);
    let other = |a: &mut App| {
        let copy = a.lock().project().clone();
        a.lock().replace_project(copy, None);
    };
    type Change<'a> = &'a dyn Fn(&mut App);
    let ways: [(&str, Change); 3] =
        [("moved", &moved), ("deleted", &deleted), ("another session", &other)];
    for item in ["assign", "paste", "stop g", "stop page", "stop all"] {
        for (way, then) in ways {
            let what = format!("{item}, {way}");
            app.lock().replace_project(project.clone(), None);
            let one = app.lock().project().pages[0].cells[0].cart.id;
            let clip = app.lock().copy_cart(one);
            app.clipboard = clip;
            // The second cell of page Two.
            app.page_shown = 1;
            assert!(app.cart_at(1).is_none());
            app.empty_cell_menu(1);
            let ui = app.ui.upgrade().unwrap();
            let rows = ui.get_popup_rows();
            let mut rows = rows.iter().chain(ui.get_popup_sub().iter()).collect::<Vec<_>>().into_iter();
            let row = rows.find(|r| r.enabled && r.text.to_lowercase().starts_with(item));
            let row = row.unwrap_or_else(|| panic!("no {item}")).id as usize;
            then(&mut app);
            let before = app.lock().project().clone();
            app.files = bubble_core::dialogs::FileDialogs::new(std::sync::Arc::new(|| {}));
            let mut intents = Vec::new();
            app.popup_chosen(row, &mut intents);
            app.apply_intents(intents);
            let asked = match app.files.asked() {
                Some(Purpose::Assign { page, row, col, .. }) => Some((app.page_now(*page).unwrap(), *row, *col)),
                _ => None,
            };
            let c = app.lock();
            let now = c.project();
            let goes = way == "moved";
            assert_eq!(asked, (goes && item == "assign").then_some((0, 0, 1)), "{what}");
            if goes && item != "assign" {
                assert_eq!(now.pages[0].name, "Two");
                assert!(now.pages[0].cell(0, 1).is_some(), "{what}: not there");
                assert!(now.pages[1] == before.pages[1], "{what}: page Three changed");
            } else {
                assert!(*now == before, "{what}: changed");
            }
        }
    }
}

/// The ways to "Delete the page?" for page Two.
const WAYS: [&str; 3] = ["the tab's menu", "the Page menu", "Session Settings"];

/// The session as it was, and the question asked in one of those ways, without a frame yet.
fn ask(app: &Rc<RefCell<App>>, project: &Project, way: &str) {
    let mut a = app.borrow_mut();
    a.lock().replace_project(project.clone(), None);
    match way {
        "the tab's menu" => {
            a.page_menu(1, 0.0, 0.0);
            let row = row(&a, "delete page");
            a.popup_chosen(row, &mut Vec::new());
        }
        "the Page menu" => {
            a.apply_intents(vec![Intent::SetPage(1)]);
            a.command(Cmd::RemovePage, &mut Vec::new());
        }
        _ => {
            a.open_settings(Some(4));
            let win = a.settings.as_ref().expect("Settings").win.clone_strong();
            drop(a);
            win.invoke_s_action("delete-page".into(), 1);
        }
    }
}

fn names(app: &Rc<RefCell<App>>) -> Vec<String> {
    app.borrow().lock().project().pages.iter().map(|p| p.name.clone()).collect()
}

#[test]
fn the_page_named_in_the_question_is_the_one_deleted_or_none() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let project = pages(&mut app, dir.path());
    let screen = Screen::default();
    app.alerts = Alerts::on(&screen);
    let app = Rc::new(RefCell::new(app));
    app.borrow_mut().me = Rc::downgrade(&app);
    let tick = || app.borrow_mut().tick();
    let remove = |page| app.borrow_mut().apply_intents(vec![Intent::RemovePage(page)]);
    let other = || {
        let a = app.borrow();
        let copy = a.lock().project().clone();
        a.lock().replace_project(copy, None);
    };
    let question = Some("Delete the page \u{201c}Two\u{201d}?".to_string());
    for way in WAYS {
        // Page One goes before the question is up, or while it is.
        for up in [false, true] {
            ask(&app, &project, way);
            if up {
                tick();
            }
            remove(0);
            tick();
            assert_eq!(screen.title(), question, "{way}");
            screen.answer(0);
            tick();
            assert_eq!(names(&app), ["Three"], "{way}");
        }
        // Page Two goes, or its session for a copy of it: the question goes by itself, or
        // was never asked.
        for (what, gone) in [("deleted", &(|| remove(1)) as &dyn Fn()), ("another session", &other)] {
            for up in [false, true] {
                ask(&app, &project, way);
                if up {
                    tick();
                    assert_eq!(screen.title(), question, "{way}");
                }
                gone();
                let left = names(&app);
                tick();
                assert_eq!(screen.title(), None, "{way}, {what}");
                tick();
                assert_eq!(screen.title(), None, "{way}, {what}");
                assert_eq!(names(&app), left, "{way}, {what}");
            }
            // Answered before it could go.
            ask(&app, &project, way);
            tick();
            gone();
            let left = names(&app);
            screen.answer(0);
            tick();
            assert_eq!(names(&app), left, "{way}, {what}");
            assert_eq!(screen.title(), None, "{way}, {what}");
        }
        // As ever: Cancel keeps it.
        ask(&app, &project, way);
        tick();
        screen.answer(1);
        tick();
        assert_eq!(names(&app), ["One", "Two", "Three"], "{way}");
    }
}

#[test]
fn a_name_being_typed_goes_to_the_page_it_was_begun_on_or_none() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, ui, dir) = app();
    let project = pages(&mut app, dir.path());
    let app = Rc::new(RefCell::new(app));
    app.borrow_mut().me = Rc::downgrade(&app);
    super::wire(&ui, &app);
    let tick = || app.borrow_mut().tick();
    let begin = || {
        app.borrow().lock().replace_project(project.clone(), None);
        tick();
        app.borrow_mut().start_rename(1);
        tick();
        assert_eq!(ui.get_renaming(), 1);
    };
    let remove = |page| app.borrow_mut().apply_intents(vec![Intent::RemovePage(page)]);
    let other = || {
        let a = app.borrow();
        let copy = a.lock().project().clone();
        a.lock().replace_project(copy, None);
    };
    // As ever.
    begin();
    ui.invoke_renamed(1, "New".into());
    assert_eq!(names(&app), ["One", "New", "Three"]);
    // Page One goes just before Return.
    begin();
    remove(0);
    ui.invoke_renamed(1, "New".into());
    assert_eq!(names(&app), ["New", "Three"]);
    // The page goes, or its session for a copy of it.
    for gone in [&(|| remove(1)) as &dyn Fn(), &other] {
        begin();
        gone();
        let left = names(&app);
        ui.invoke_renamed(1, "New".into());
        assert_eq!(names(&app), left);
    }
    // Seen before Return: the field goes, and nothing is renamed.
    for change in [&(|| remove(0)) as &dyn Fn(), &|| remove(1), &other] {
        begin();
        change();
        let left = names(&app);
        tick();
        assert_eq!(ui.get_renaming(), -1, "the field stays");
        ui.invoke_renamed(1, "New".into());
        assert_eq!(names(&app), left);
    }
}
