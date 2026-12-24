//! Leaving a session with unsaved work and quitting, with the app itself on Slint's
//! in-memory window: nothing is shown.

use std::path::Path;
use std::time::{Duration, Instant};

use bubble_control::Controller;
use bubble_core::Intent;

use super::setup_tests::{SEEN, app, tick_until, wav};
use super::{App, Dialog, PendingAction, savepanel};
use crate::own_process;

/// A saved session with an edit.
fn edited(app: &mut App, dir: &Path) {
    let file = dir.join("Show.bubble");
    let mut project = Controller::new_project("Show");
    bubble_project::io::save(&mut project, &file).unwrap();
    app.lock().replace_project(project, Some(file));
    app.apply_intents(vec![Intent::AddPage]);
}

fn answer(app: &mut App, d: Dialog, button: usize) {
    let mut intents = Vec::new();
    app.alert_answer(d, button, &mut intents);
    app.apply_intents(intents);
}

#[test]
fn quitting_asks_again_about_an_edit_made_while_it_saves() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    app.ask_to_quit();
    assert!(app.confirm_close);
    answer(&mut app, Dialog::ConfirmClose, 0);
    // Before the frame that takes in the end of the save.
    app.apply_intents(vec![Intent::AddPage]);
    SEEN.take();
    tick_until(&mut app, "the question again", |a| {
        assert!(!a.allow_close, "quit without the edit");
        a.confirm_close
    });
    assert!(SEEN.take().iter().any(|t| t.contains("save")), "not on screen");
    // Saved with nothing more: it quits.
    app.alerts = crate::alerts::Alerts::unseen(|_| {});
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the quit", |a| a.allow_close);
}

/// An untitled session with a tile, and the question about it answered with Save.
fn untitled_save(app: &mut App, dir: &Path, d: Dialog) {
    let a = dir.join("a.wav");
    wav(&a, 4800);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
    app.core.settle(Duration::from_secs(10));
    if d == Dialog::ConfirmClose {
        app.ask_to_quit();
    } else {
        let mut intents = Vec::new();
        app.request_from_ui(PendingAction::Close, &mut intents);
        assert!(intents.is_empty() && app.core.prompts.confirm_discard.is_some());
    }
    answer(app, d, 0);
    tick_until(app, "the Save panel", |a| a.save_open);
    assert!(!app.allow_close);
    assert_eq!(app.lock().project().carts().count(), 1);
}

#[test]
fn an_untitled_session_is_closed_or_quit_once_it_is_saved() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    for d in [Dialog::ConfirmDiscard, Dialog::ConfirmClose] {
        untitled_save(&mut app, dir.path(), d);
        let path = dir.path().join(format!("{d:?}"));
        app.save_tx.send(Some(savepanel::Choice { path: path.clone(), convert: None })).unwrap();
        tick_until(&mut app, "what follows the save", |a| {
            a.allow_close || a.lock().path().is_none() && a.lock().project().carts().count() == 0
        });
        assert_eq!(app.allow_close, d == Dialog::ConfirmClose);
        let file = path.join(format!("{d:?}.bubble"));
        assert_eq!(bubble_project::io::load(&file).unwrap().carts().count(), 1);
    }
}

#[test]
fn a_cancelled_save_panel_does_not_close_an_untitled_session() {
    if !own_process::is_here() {
        return;
    }
    cancelled_panel(Dialog::ConfirmDiscard);
}

#[test]
fn a_cancelled_save_panel_does_not_quit() {
    if !own_process::is_here() {
        return;
    }
    cancelled_panel(Dialog::ConfirmClose);
}

fn cancelled_panel(d: Dialog) {
    let (mut app, _ui, dir) = app();
    untitled_save(&mut app, dir.path(), d);
    app.save_tx.send(None).unwrap();
    tick_until(&mut app, "the panel gone", |a| a.core.prompts.new_session.is_none());
    // Saved later, for itself: nothing more happens.
    let snap = app.core.snapshot();
    let mut intents = Vec::new();
    app.core.save_or_save_as(&snap, &mut intents);
    tick_until(&mut app, "the Save panel", |a| a.save_open);
    let path = dir.path().join("Later");
    app.save_tx.send(Some(savepanel::Choice { path, convert: None })).unwrap();
    tick_until(&mut app, "the save", |a| a.core.saved_at.is_some());
    for _ in 0..5 {
        app.tick();
    }
    assert!(!app.allow_close, "quit");
    assert_eq!(app.lock().project().carts().count(), 1, "closed");
}

#[test]
fn an_edit_made_behind_the_close_question_is_asked_about() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    let mut intents = vec![Intent::Save];
    app.apply_intents(std::mem::take(&mut intents));
    app.request_from_ui(PendingAction::Close, &mut intents);
    assert!(app.core.prompts.confirm_change.is_some());
    app.apply_intents(vec![Intent::AddPage]);
    answer(&mut app, Dialog::ConfirmChange, 0);
    assert!(app.lock().path().is_some(), "closed with an edit nobody agreed to lose");
    assert!(app.core.prompts.confirm_discard.is_some());
}

#[test]
fn new_session_in_the_start_box_asks_about_work_without_tiles() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, _dir) = app();
    // Nothing in it: straight to the panel.
    answer(&mut app, Dialog::Start, 0);
    assert!(app.core.prompts.new_session.is_some());
    app.core.new_session_cancelled();
    app.apply_intents(vec![Intent::AddPage]);
    answer(&mut app, Dialog::Start, 0);
    assert!(app.core.prompts.new_session.is_none(), "the page would be gone");
    assert!(app.core.prompts.confirm_discard.is_some());
}

/// A job on the open session that ends when told by the sender.
fn long_job(app: &mut App) -> std::sync::mpsc::Sender<()> {
    let (go, wait) = std::sync::mpsc::channel();
    app.core.start_job("Copying 1 file into the session…".into(), move |_| {
        let _ = wait.recv_timeout(Duration::from_secs(30));
        bubble_core::app::JobResult::Merged(Box::new(Controller::new_project("Added")))
    });
    go
}

#[test]
fn closing_the_window_once_waits_for_the_job_and_saves_what_it_brought() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    let pages = app.lock().project().pages.len();
    let go = long_job(&mut app);
    assert!(app.close_requested() && app.quit_after_job && !app.confirm_close);
    go.send(()).unwrap();
    // The window is asked to close again then (by a timer, which does not run here).
    tick_until(&mut app, "the end of the job", |a| !a.quit_after_job);
    assert!(app.close_requested() && app.confirm_close);
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the quit", |a| a.allow_close);
    let saved = bubble_project::io::load(&dir.path().join("Show.bubble")).unwrap();
    assert!(saved.pages.len() > pages);
}

#[test]
fn closing_the_window_twice_saves_and_quits_though_the_job_never_ends() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    let pages = app.lock().project().pages.len();
    let _go = long_job(&mut app);
    assert!(app.close_requested() && !app.confirm_close);
    assert!(app.close_requested() && app.confirm_close);
    // Cancelled, and closed again: the job that was told to stop is not waited for.
    answer(&mut app, Dialog::ConfirmClose, 1);
    assert!(app.close_requested() && app.confirm_close && !app.quit_after_job);
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the quit", |a| a.allow_close);
    let saved = bubble_project::io::load(&dir.path().join("Show.bubble")).unwrap();
    assert_eq!(saved.pages.len(), pages);
}

/// Windows wants to end the session while there is unsaved work.
fn shutdown(app: &mut App) {
    let hold = app.core.holder_for_session_end();
    assert!(hold(), "not held back");
    tick_until(app, "the question", |a| a.confirm_close);
    assert!(app.shutdown_held);
    // The question is answered next: its alert is no longer up.
    app.alerts = crate::alerts::Alerts::unseen(|_| {});
}

#[test]
fn a_shutdown_stays_held_until_the_session_is_saved() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    shutdown(&mut app);
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the quit", |a| {
        assert!(a.shutdown_held, "Windows no longer says why it waits");
        a.allow_close
    });
    app.tick();
    assert!(app.shutdown_held);
}

#[test]
fn a_shutdown_stays_held_while_an_untitled_session_is_named_and_saved() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    app.apply_intents(vec![Intent::AddPage]);
    shutdown(&mut app);
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the Save panel", |a| a.save_open);
    app.tick();
    assert!(app.shutdown_held, "Windows no longer says why it waits");
    // Cancelled: BubbleWorks stays, and no longer stands in the way.
    app.save_tx.send(None).unwrap();
    tick_until(&mut app, "the end of it", |a| !a.shutdown_held);
    assert!(!app.allow_close);
    // Again, and saved.
    shutdown(&mut app);
    answer(&mut app, Dialog::ConfirmClose, 0);
    tick_until(&mut app, "the Save panel", |a| a.save_open);
    let path = dir.path().join("Kept");
    app.save_tx.send(Some(savepanel::Choice { path, convert: None })).unwrap();
    tick_until(&mut app, "the quit", |a| {
        assert!(a.shutdown_held, "Windows no longer says why it waits");
        a.allow_close
    });
    assert!(dir.path().join("Kept").join("Kept.bubble").is_file());
}

#[test]
fn a_second_recovered_session_is_asked_about_before_a_third_is_offered() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    for name in ["First", "Second", "Third"] {
        let file = dir.path().join(format!("{name}.bubble"));
        bubble_project::io::save(&mut Controller::new_project(name), &file).unwrap();
        app.core.prompts.recover.push((file, None));
    }
    assert_eq!(app.current_dialog(true), Some(Dialog::Recover));
    answer(&mut app, Dialog::Recover, 0);
    assert_eq!(app.lock().project().name, "First");
    assert!(dir.path().join("First.bubble").exists(), "the only copy was deleted");
    answer(&mut app, Dialog::Recover, 0);
    assert_eq!(app.lock().project().name, "First", "replaced without a question");
    assert_eq!(app.current_dialog(true), Some(Dialog::ConfirmDiscard));
    // Don't save: the second comes, and only then is the third offered.
    answer(&mut app, Dialog::ConfirmDiscard, 2);
    assert_eq!(app.lock().project().name, "Second");
    assert_eq!(app.current_dialog(true), Some(Dialog::Recover));
    app.tick();
    app.core.finish_writes();
    assert!(!dir.path().join("First.bubble").exists(), "given up, and still offered");
    // Not in the middle of a session coming in either.
    app.core.loading_since = Some(std::time::Instant::now());
    assert_ne!(app.current_dialog(true), Some(Dialog::Recover));
}

#[test]
fn the_question_about_unsaved_work_says_when_it_was_written() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    let file = dir.path().join("Show.bubble");
    bubble_project::io::save(&mut Controller::new_project("Show"), &file).unwrap();
    app.lock().open(&file).unwrap();
    // Two, written on days long ago, by this computer's clock.
    let autos = [("autosave", 13, 14), ("autosave2", 14, 9)].map(|(end, day, hour)| {
        let auto = dir.path().join(format!("Show.bubble.{end}"));
        std::fs::copy(&file, &auto).unwrap();
        let at = jiff::civil::date(2025, 4, day).at(hour, 15, 0, 0);
        let time = at.to_zoned(jiff::tz::TimeZone::system()).unwrap().timestamp();
        let open = std::fs::File::options().write(true).open(&auto).unwrap();
        open.set_modified(time.into()).unwrap();
        auto
    });
    // Not asked before the times are known; the disk may be slow. (After a second it is
    // asked without: a test held up for that long looks again.)
    loop {
        let since = std::time::Instant::now();
        app.core.find_recoverable();
        app.core.prompts.recover.retain(|(f, _)| autos.contains(f));
        let asked = app.current_dialog(true);
        if since.elapsed() < std::time::Duration::from_secs(1) {
            assert_ne!(asked, Some(Dialog::Recover), "asked before the times are known");
            break;
        }
    }
    app.core.prompts.recover.sort();
    assert_eq!(app.core.prompts.recover.len(), 2);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.core.recover_time().is_none() {
        assert!(std::time::Instant::now() < until, "never known");
        app.core.poll_recover_times();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(app.current_dialog(true), Some(Dialog::Recover));
    let snap = app.core.snapshot();
    let info = |app: &App| app.native_alert(Dialog::Recover, &snap).info;
    assert_eq!(
        info(&app),
        "BubbleWorks closed before they were saved. They are from 14:15 Sun 13 Apr 2025. \
         Restoring doesn\u{2019}t change the session file until you save."
    );
    // The next one says its own time.
    app.dialog = Some(Dialog::Recover);
    answer(&mut app, Dialog::Recover, 1);
    assert_eq!(app.core.prompts.recover.len(), 1);
    assert_eq!(app.current_dialog(true), Some(Dialog::Recover));
    assert_eq!(
        info(&app),
        "BubbleWorks closed before they were saved. They are from 09:15 Mon 14 Apr 2025. \
         Restoring doesn\u{2019}t change the session file until you save."
    );
    // Not known: not said.
    app.core.prompts.recover[0].0 = dir.path().join("Gone.bubble");
    assert_eq!(
        info(&app),
        "BubbleWorks closed before they were saved. Restoring doesn\u{2019}t change the \
         session file until you save."
    );
}

#[test]
fn cancelling_a_job_that_hangs_brings_the_question_about_quitting() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    edited(&mut app, dir.path());
    let _go = long_job(&mut app);
    assert!(app.close_requested() && app.quit_after_job);
    app.core.cancel_job();
    // It never ends: the window is asked to close again all the same.
    tick_until(&mut app, "the end of the wait", |a| !a.quit_after_job);
    assert!(app.core.job.is_some());
    assert!(app.close_requested() && app.confirm_close);
}

/// A saved session that plays a file from outside its folder, being looked over as after it
/// was opened: the disk takes a moment.
fn looked_over(app: &mut App, dir: &Path) {
    let folder = dir.join("Show");
    std::fs::create_dir(&folder).unwrap();
    app.lock().save_as(&folder.join("Show.bubble")).unwrap();
    let out = dir.join("outside.wav");
    wav(&out, 4800);
    assert!(app.lock().assign_files(0, 0, 0, &[out]).iter().all(Result::is_ok));
    app.lock().save().unwrap();
    // SAFETY: this process runs one test, and nothing reads this yet.
    unsafe { std::env::set_var("BUBBLE_TEST_SLOW_COLLECT_MS", "50") };
    app.core.want_collect = true;
    app.tick();
    assert!(app.core.looking_outside() && !app.core.has_jobs());
}

/// Ticks for long enough that a copy would have started.
fn nothing_copied(app: &mut App, when: &str) {
    for _ in 0..60 {
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
        assert!(!app.core.has_jobs() && app.core.looking_outside(), "copying {when}");
    }
    assert!(!app.lock().is_dirty(), "changed {when}");
}

#[test]
fn audio_is_not_copied_in_while_quitting_is_asked_about_but_after_cancel() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    looked_over(&mut app, dir.path());
    assert!(app.close_requested() && app.confirm_quit);
    nothing_copied(&mut app, "under the quit question");
    answer(&mut app, Dialog::ConfirmQuit, 1);
    let folder = dir.path().join("Show");
    tick_until(&mut app, "the copy", |a| {
        a.core.asset_files().iter().all(|(_, p)| p.starts_with(&folder))
    });
    tick_until(&mut app, "the end of it", |a| !a.core.has_jobs());

    // The same with something unsaved.
    let out = dir.path().join("second.wav");
    wav(&out, 9600);
    assert!(app.lock().assign_files(0, 0, 1, &[out]).iter().all(Result::is_ok));
    app.core.want_collect = true;
    app.tick();
    assert!(app.close_requested() && app.confirm_close);
    for _ in 0..60 {
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
        assert!(!app.core.has_jobs(), "copying under the save question");
    }
    answer(&mut app, Dialog::ConfirmClose, 1);
    tick_until(&mut app, "the second copy", |a| {
        a.core.asset_files().iter().all(|(_, p)| p.starts_with(&folder))
    });
}

#[test]
fn quitting_as_agreed_leaves_no_change_of_bubbles_own_behind() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    looked_over(&mut app, dir.path());
    assert!(app.close_requested() && app.confirm_quit);
    answer(&mut app, Dialog::ConfirmQuit, 0);
    // The window is closed by a timer, which does not run here.
    assert!(app.allow_close);
    nothing_copied(&mut app, "after Quit");
    assert!(!app.close_requested());
    let file = dir.path().join("Show").join("Show.bubble");
    assert!(bubble_core::autosave::left_behind(&file).files.is_empty(), "offered next time");
}

#[test]
fn audio_is_not_copied_in_between_the_job_that_held_up_closing_and_the_question() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    looked_over(&mut app, dir.path());
    let (go, wait) = std::sync::mpsc::channel();
    app.core.start_job("Working…".into(), move |_| {
        let _ = wait.recv_timeout(Duration::from_secs(30));
        bubble_core::app::JobResult::Cancelled
    });
    assert!(app.close_requested() && app.quit_after_job);
    go.send(()).unwrap();
    tick_until(&mut app, "the end of the job", |a| !a.core.has_jobs());
    // Something played until just now: the question waits for two quiet seconds.
    app.last_playing = Instant::now();
    tick_until(&mut app, "the end of the wait", |a| {
        assert!(!a.core.has_jobs() && a.core.looking_outside(), "copying before the question");
        !a.quit_after_job
    });
    assert!(app.close_requested() && app.confirm_quit, "something is unsaved");
    nothing_copied(&mut app, "under the quit question");
    answer(&mut app, Dialog::ConfirmQuit, 1);
    let folder = dir.path().join("Show");
    tick_until(&mut app, "the copy", |a| {
        a.core.asset_files().iter().all(|(_, p)| p.starts_with(&folder))
    });
}

#[test]
fn audio_is_not_converted_on_the_way_out_but_after_cancel() {
    if !own_process::is_here() {
        return;
    }
    let (mut app, _ui, dir) = app();
    // A session that converts, with a file at another rate.
    let file = bubble_project::session::create_session_folder(dir.path(), "Show").unwrap();
    let mut project = Controller::new_project("Show");
    project.settings.convert_to_wav = true;
    bubble_project::io::save(&mut project, &file).unwrap();
    app.lock().open(&file).unwrap();
    let sound = file.with_file_name("Audio").join("slow.wav");
    wav(&sound, 4800);
    let mut bytes = std::fs::read(&sound).unwrap();
    bytes[24..28].copy_from_slice(&44_100u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&88_200u32.to_le_bytes());
    std::fs::write(&sound, bytes).unwrap();
    assert!(app.lock().assign_files(0, 0, 0, std::slice::from_ref(&sound)).iter().all(Result::is_ok));
    app.lock().save().unwrap();
    let still = |app: &mut App, when: &str| {
        for _ in 0..20 {
            app.tick();
            assert!(!app.core.has_jobs() && !app.lock().is_dirty(), "converting {when}");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let quiet = app.core.prompts.convert_offer.is_none() && !app.core.has_jobs();
    assert!(quiet, "it converts already");

    // Audio just added, closing waiting for its two quiet seconds; then the question.
    app.quit_after_job = true;
    app.last_playing = Instant::now();
    app.core.want_wav_check(false);
    app.tick();
    assert!(app.quit_after_job && !app.core.has_jobs(), "converting before the question");
    assert_eq!(app.core.wav_check, Some(false), "looked over on the way out");
    // Or its files looked over just before, and a conversion about to start.
    app.core.want_wav_check(true);
    let end = Instant::now() + Duration::from_secs(20);
    while app.core.prompts.convert_offer.is_none() {
        assert!(Instant::now() < end, "never looked over");
        app.core.wav_check_when_idle();
        std::thread::sleep(Duration::from_millis(2));
    }
    app.core.want_wav_check(false);
    assert!(app.close_requested() && app.confirm_quit);
    still(&mut app, "under the quit question");
    assert!(app.core.prompts.convert_offer.is_some());
    assert_eq!(app.core.wav_check, Some(false));
    answer(&mut app, Dialog::ConfirmQuit, 1);
    tick_until(&mut app, "the conversion", |a| {
        a.core.asset_files().iter().all(|(_, p)| *p != sound) && !a.core.has_jobs()
    });
    assert!(app.lock().is_dirty());
}
