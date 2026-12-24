//! The Start box (B-132) with the app itself: nothing is shown, the alerts go to a pretend
//! screen. Each in a process of its own, with its own folder for what Bubble keeps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bubble_control::Controller;
use bubble_core::Intent;
use bubble_core::instance::{self, Role};
use bubble_core::menu::Cmd;

use super::App;
use super::setup_tests::{app, tick_until};
use crate::alerts::{Alerts, Screen};
use crate::own_process;

const BOX: &str = "Start with a session";

/// The app started with no session, and the Start box up.
fn with_box() -> (App, crate::MainWindow, tempfile::TempDir, Screen) {
    let (mut app, ui, dir) = app();
    let screen = Screen::default();
    app.alerts = Alerts::on(&screen);
    app.started = true;
    tick_until(&mut app, "the Start box", |_| screen.title().is_some());
    assert_eq!(screen.title().unwrap(), BOX);
    (app, ui, dir, screen)
}

fn session(dir: &Path, name: &str) -> PathBuf {
    let at = dir.join(format!("{name}.bubble"));
    bubble_project::io::save(&mut Controller::new_project(name), &at).unwrap();
    at
}

fn name(app: &App) -> String {
    app.lock().project().name.clone()
}

/// The box goes by itself with the session `name` open, and nothing comes in its place.
fn goes_for(app: &mut App, screen: &Screen, session: &str) {
    tick_until(app, "the box going", |_| screen.title().is_none());
    tick_until(app, "the session", |a| name(a) == session && !a.core.session_loading());
    let until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < until {
        app.tick();
        assert_eq!(screen.title(), None);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.alerts.is_open() && app.dialog.is_none(), "the tiles are still locked");
    // Nobody chose anything: no New Session, no Open panel, and Bubble does not quit.
    assert!(!app.start_answered, "it counts as answered");
    assert!(app.core.prompts.new_session.is_none() && !app.core.files.in_progress());
}

#[test]
fn the_start_box_goes_when_a_recent_session_is_opened() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    let mut intents = Vec::new();
    app.command(Cmd::OpenRecent(session(dir.path(), "Recent")), &mut intents);
    app.apply_intents(intents);
    goes_for(&mut app, &screen, "Recent");
}

#[test]
fn the_start_box_goes_when_work_is_restored() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    let kept = session(dir.path(), "Kept");
    app.core.recover(&kept, Some(dir.path().join("Show.bubble")));
    goes_for(&mut app, &screen, "Kept");
}

/// A file macOS hands over as Bubble starts, or one given to `BubbleWorks.exe`.
#[test]
fn the_start_box_goes_when_a_file_given_at_launch_comes_late() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    app.core.open_at_start = Some(session(dir.path(), "Given"));
    goes_for(&mut app, &screen, "Given");
}

/// The box comes back when the file turns out not to be a session. The system was slow to
/// take it down, and that is no answer (the last button quits).
#[test]
fn the_start_box_is_back_when_the_session_cannot_be_opened() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    let bad = dir.path().join("Bad.bubble");
    std::fs::write(&bad, b"not a session").unwrap();
    // Taken up within an update, as Bubble does it. From outside, a quick failure could come
    // before the update that takes the box down.
    app.core.open_at_start = Some(bad);
    tick_until(&mut app, "the failure", |a| a.core.prompts.error.is_some());
    assert_eq!(screen.title(), None, "the box was not taken down");
    tick_until(&mut app, "the error", |_| screen.title().is_some_and(|t| t != BOX));
    assert!(!app.start_answered && !app.exited, "it counts as answered");
    screen.answer(0);
    tick_until(&mut app, "the box again", |_| screen.title().is_some_and(|t| t == BOX));
}

/// A session asked for outside an update (a drop, Open Recent), whose reading has failed by
/// the next one (B-186): the box makes way for the error and is back after it, and nothing
/// else comes up in between.
#[test]
fn the_start_box_makes_way_for_an_error_that_is_there_at_once() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    let bad = dir.path().join("Bad.bubble");
    std::fs::write(&bad, b"not a session").unwrap();
    // What is on screen, each time it changes, until `last` has been there for a while.
    let shows = |app: &mut App, last: &str| {
        let mut seen = vec![screen.title()];
        let (until, mut since) = (Instant::now() + Duration::from_secs(20), Instant::now());
        loop {
            app.tick();
            let now = screen.title();
            if seen.last() != Some(&now) {
                seen.push(now);
                since = Instant::now();
            }
            let there = seen.last().unwrap().as_ref().is_some_and(|t| t.starts_with(last));
            if there && since.elapsed() > Duration::from_millis(300) {
                return seen.into_iter().flatten().collect::<Vec<_>>();
            }
            assert!(Instant::now() < until, "never: {last}; on screen: {seen:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    for way in ["dropped", "recent"] {
        let (read, done) = std::sync::mpsc::channel();
        app.core.repaint = std::sync::Arc::new(move || {
            let _ = read.send(());
        });
        // As `act` does it, but with the time between the two that a busy computer may take.
        let mut intents = Vec::new();
        if way == "dropped" {
            app.drops = vec![bad.clone()];
            app.finish_drop(&mut intents);
        } else {
            app.command(Cmd::OpenRecent(bad.clone()), &mut intents);
        }
        app.apply_intents(intents);
        done.recv_timeout(Duration::from_secs(20)).expect("it was never read");
        let seen = shows(&mut app, "Could not open");
        assert_eq!(seen.len(), 2, "{way}: {seen:?}");
        assert_eq!(seen[0], BOX, "{way}");
        assert!(!app.start_answered && !app.exited, "{way}: it counts as answered");
        screen.answer(0);
        assert_eq!(shows(&mut app, BOX), [BOX], "{way}");
        assert!(!app.start_answered && !app.exited, "{way}: it counts as answered");
        assert!(app.core.prompts.new_session.is_none() && !app.core.files.in_progress());
    }
}

const FILE: &str = "BUBBLE_TEST_LAUNCHED_WITH";

/// There is one running copy for each data folder. A real second
/// process hands its file over, as a second launch or a double click in Explorer does; then
/// macOS hands one to the running copy, as for a double click in the Finder.
#[test]
fn the_start_box_goes_for_a_second_launch_and_a_double_click() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir, screen) = with_box();
    assert!(matches!(instance::claim(None), Role::First));
    let second = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "app::start_tests::a_second_launch", "--nocapture"])
        .env(FILE, session(dir.path(), "Second"))
        .output()
        .unwrap();
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stdout));
    goes_for(&mut app, &screen, "Second");

    // Closed again, the box is back; and a double click on a Mac.
    app.apply_intents(vec![Intent::CloseSession]);
    tick_until(&mut app, "the box again", |_| screen.title().is_some_and(|t| t == BOX));
    assert!(instance::request_open(&session(dir.path(), "Clicked")));
    goes_for(&mut app, &screen, "Clicked");
}

/// Does nothing by itself: the other process of the test above.
#[test]
fn a_second_launch() {
    if let Some(file) = std::env::var_os(FILE) {
        assert!(matches!(instance::claim(Some(Path::new(&file))), Role::Handed));
    }
}
