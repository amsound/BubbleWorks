//! Leaving a session with unsaved work: nothing goes that the person has not agreed to
//! lose, and what follows a save waits until that save is known to have worked.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Sender, channel};

use super::*;

/// Every way to leave a session that asks about it first.
const WAYS: [&str; 6] = ["new", "open", "import", "close", "restore", "browse"];

/// The change `way` stands for, made in a session from `session_with_backups`.
fn action(way: &str, dir: &Path, backups: &[PathBuf]) -> PendingAction {
    match way {
        "new" => PendingAction::New,
        "open" => PendingAction::Open(dir.join("other.bubble")),
        "import" => PendingAction::Import(dir.join("a.dta")),
        "close" => PendingAction::Close,
        "restore" => {
            PendingAction::Restore(crate::backups::Chosen::new(backups[5].clone()).unwrap())
        }
        _ => PendingAction::Browse,
    }
}

const NOT_ADDED: &str = "Files not added: drop them again in a moment";

fn name_of(way: &str) -> &'static str {
    match way {
        "new" => "New Session",
        "open" => "Open",
        "import" => "Import",
        "close" => "Close Session",
        "restore" => "Restore from Backup",
        _ => "Open\u{2026}",
    }
}

/// Whether the change `way` stands for has been made, or its panel asked for.
fn followed(core: &Core, way: &str) -> bool {
    match way {
        "new" | "import" => core.prompts.new_session.is_some(),
        "open" => core.opening.is_some() || core.lock().project().name == "Other",
        "close" => {
            let c = core.lock();
            c.path().is_none() && c.project().carts().next().is_none()
        }
        "restore" => core.lock().project().name == "Version 5",
        _ => core.files.choosing_session(),
    }
}

/// The thread that writes sessions waits here until told to go on.
pub(super) fn hold_saves(core: &Core) -> Sender<()> {
    let (go, wait) = channel();
    core.writer.submit(WriteJob::StallSaves(wait));
    go
}

/// What the interface does each frame, until `done`.
pub(super) fn frames(core: &mut Core, quiet: bool, what: &str, mut done: impl FnMut(&Core) -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done(core) {
        assert!(Instant::now() < until, "never: {what}");
        frame(core, quiet);
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn frame(core: &mut Core, quiet: bool) {
    core.poll_open();
    core.poll_writes();
    core.poll_prepared();
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.raise_later(quiet, &snap, &mut intents);
    core.poll_outside();
    core.poll_job(&mut intents);
    core.file_results(&snap, &mut intents);
    core.apply(intents);
}

/// The writer has nothing left to do and its results are taken in.
fn all_written(core: &mut Core) {
    core.writer.finish();
    core.poll_writes();
}

fn other_session(dir: &Path) {
    let file = dir.join("other.bubble");
    bubble_project::io::save(&mut Controller::new_project("Other"), &file).unwrap();
}

/// A saved session with an edit, `way` chosen and the question answered with Save. The
/// save is not written until the sender says so.
fn saving_to_leave(way: &str) -> (Core, tempfile::TempDir, Sender<()>) {
    let (mut core, dir) = core();
    let backups = session_with_backups(&mut core, dir.path());
    other_session(dir.path());
    core.apply(vec![Intent::AddPage]);
    let what = if way == "quit" {
        AfterSave::Quit
    } else {
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(action(way, dir.path(), &backups), &snap, &mut intents);
        assert!(intents.is_empty(), "{way}: went ahead without asking");
        AfterSave::Perform(core.prompts.confirm_discard.take().expect("the save question"))
    };
    let go = hold_saves(&core);
    core.follow_save(what);
    core.apply(vec![Intent::Save]);
    (core, dir, go)
}

#[test]
fn what_follows_a_save_goes_ahead_when_nothing_was_edited_since() {
    for way in WAYS {
        let (mut core, _dir, go) = saving_to_leave(way);
        frame(&mut core, true);
        assert!(!followed(&core, way), "{way}: before the save was written");
        go.send(()).unwrap();
        frames(&mut core, true, way, |c| followed(c, way));
        assert!(core.prompts.confirm_discard.is_none(), "{way}: asked again");
    }
    let (mut core, _dir, go) = saving_to_leave("quit");
    go.send(()).unwrap();
    frames(&mut core, true, "the quit", |c| c.quit_after_save);
    assert!(!core.quit_again);
}

#[test]
fn an_edit_made_while_an_agreed_save_is_written_is_asked_about() {
    for way in WAYS {
        let (mut core, _dir, go) = saving_to_leave(way);
        core.apply(vec![Intent::AddPage]);
        let pages = core.lock().project().pages.len();
        go.send(()).unwrap();
        frames(&mut core, true, way, |c| {
            assert!(!followed(c, way), "{way}: the edit was lost without a question");
            c.prompts.confirm_discard.is_some()
        });
        let asked = core.prompts.confirm_discard.take().unwrap();
        assert_eq!(asked.name(), name_of(way));
        assert_eq!(core.lock().project().pages.len(), pages);
        assert!(core.lock().is_dirty());
        // Saved again with nothing more: now it follows.
        core.follow_save(AfterSave::Perform(asked));
        core.apply(vec![Intent::Save]);
        frames(&mut core, true, way, |c| followed(c, way));
    }
}

#[test]
fn an_edit_made_while_saving_to_quit_is_asked_about() {
    let (mut core, _dir, go) = saving_to_leave("quit");
    core.apply(vec![Intent::AddPage]);
    go.send(()).unwrap();
    frames(&mut core, true, "the question", |c| {
        assert!(!c.quit_after_save, "quit without the edit");
        c.quit_again
    });
    assert!(core.lock().is_dirty());
}

#[test]
fn asking_again_waits_until_nothing_plays_and_holds_nothing_up() {
    let (mut core, dir, go) = saving_to_leave("close");
    core.apply(vec![Intent::AddPage]);
    go.send(()).unwrap();
    all_written(&mut core);
    for _ in 0..3 {
        frame(&mut core, false);
    }
    assert!(core.prompts.confirm_discard.is_none(), "a question in the middle of a show");
    let mut snap = core.snapshot();
    let playing = bubble_control::CartRuntime {
        state: bubble_control::CartState::Playing,
        ..Default::default()
    };
    snap.runtime.insert(Uuid::new_v4(), playing);
    let note = "Edited meanwhile: BubbleWorks asks again when nothing is playing";
    assert!(core.problems(&snap).iter().any(|i| i.text == note));
    // Something else chosen meanwhile is asked about at once, and takes its place.
    let mut intents = Vec::new();
    core.open_any(dir.path().join("other.bubble"), &snap, &mut intents);
    assert!(matches!(core.prompts.confirm_discard.take(), Some(PendingAction::Open(_))));
    frame(&mut core, true);
    assert!(core.prompts.confirm_discard.is_none(), "asked about the first one too");
}

#[test]
fn what_follows_waits_for_the_latest_save() {
    for fails in [false, true] {
        let (mut core, dir, first) = saving_to_leave("close");
        // An edit, and saved by hand: that write is the one that has it.
        core.apply(vec![Intent::AddPage]);
        let second = hold_saves(&core);
        core.apply(vec![Intent::Save]);
        assert!(!core.lock().is_dirty());
        first.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while core.saves.len() > 1 {
            assert!(Instant::now() < until, "the first save never ended");
            frame(&mut core, true);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!followed(&core, "close"), "closed with the last save not written");
        if fails {
            // The folder goes, and a file stands in its place.
            std::fs::remove_dir_all(dir.path()).unwrap();
            std::fs::write(dir.path(), b"in the way").unwrap();
        }
        second.send(()).unwrap();
        all_written(&mut core);
        assert_eq!(followed(&core, "close"), !fails);
        assert_eq!(core.prompts.error.is_some(), fails);
        assert!(core.after_save.is_none());
        if fails {
            assert!(core.lock().is_dirty(), "the edits count as saved");
            std::fs::remove_file(dir.path()).unwrap();
        }
    }
}

#[test]
fn a_late_save_of_the_session_before_neither_starts_nor_stops_what_follows() {
    for fails in [false, true] {
        let (mut core, dir) = core();
        let old = dir.path().join("old");
        std::fs::create_dir(&old).unwrap();
        let mut project = Controller::new_project("Old");
        let file = old.join("old.bubble");
        bubble_project::io::save(&mut project, &file).unwrap();
        core.lock().replace_project(project, Some(file));
        core.apply(vec![Intent::AddPage]);
        let first = hold_saves(&core);
        core.apply(vec![Intent::Save]);
        // Another session, saved to be closed while the old one is still being written.
        session_with_backups(&mut core, dir.path());
        core.apply(vec![Intent::AddPage]);
        let second = hold_saves(&core);
        core.follow_save(AfterSave::Perform(PendingAction::Close));
        core.apply(vec![Intent::Save]);
        if fails {
            std::fs::remove_dir_all(&old).unwrap();
            std::fs::write(&old, b"in the way").unwrap();
        }
        first.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while core.saves.len() > 1 {
            assert!(Instant::now() < until, "the old save never ended");
            frame(&mut core, true);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(core.prompts.error.take().is_some(), fails);
        assert!(!followed(&core, "close"), "closed before its own save was written");
        assert!(core.after_save.is_some(), "the old save stopped it");
        second.send(()).unwrap();
        frames(&mut core, true, "the close", |c| followed(c, "close"));
    }
}

/// An untitled session with a tile and a backup, `way` chosen (or "quit") and
/// the question answered with Save: the Save panel is due, and nothing else happened.
fn saving_untitled_to_leave(way: &str) -> (Core, tempfile::TempDir) {
    let (mut core, dir) = core();
    other_session(dir.path());
    let audio = dir.path().join("a.wav");
    std::fs::write(&audio, b"x").unwrap();
    core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![audio])]);
    core.settle(Duration::from_secs(10));
    let project = core.lock().project_shared();
    let folder = crate::backups::folder(project.id).unwrap();
    let backups = vec![add_backup(&folder, &project, 5); 6];
    let snap = core.snapshot();
    let mut intents = Vec::new();
    let what = if way == "quit" {
        AfterSave::Quit
    } else {
        core.request(action(way, dir.path(), &backups), &snap, &mut intents);
        AfterSave::Perform(core.prompts.confirm_discard.take().expect("the save question"))
    };
    core.save_first(what, &snap, &mut intents);
    assert!(intents.is_empty(), "{way}: went ahead before the Save panel");
    let ns = core.prompts.new_session.as_ref().expect("the Save panel");
    assert!(matches!(ns.then, AfterCreate::SaveAs));
    (core, dir)
}

/// The Save panel answered: "Kept" in `at`.
pub(super) fn save_there(core: &mut Core, at: &Path) {
    let ns = core.prompts.new_session.as_mut().unwrap();
    ns.name = "Kept".into();
    ns.location = at.to_path_buf();
    let mut intents = Vec::new();
    core.create_session(&mut intents);
    core.apply(intents);
}

pub(super) fn kept(dir: &Path) -> PathBuf {
    dir.join("Kept").join("Kept.bubble")
}

#[test]
fn an_untitled_session_is_saved_before_it_is_left() {
    for way in WAYS.into_iter().chain(["quit"]) {
        let (mut core, dir) = saving_untitled_to_leave(way);
        // A file opened meanwhile waits, and has a question of its own later.
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.open_any(dir.path().join("late.bubble"), &snap, &mut intents);
        assert!(intents.is_empty() && core.prompts.confirm_discard.is_none());
        core.later = None;
        // Files dropped on a tile do not take the panel's place.
        core.assign_into_session(0, 0, 1, vec![dir.path().join("a.wav")]);
        let ns = core.prompts.new_session.as_ref().unwrap();
        assert!(matches!(ns.then, AfterCreate::SaveAs), "{way}: the panel was replaced");
        assert!(core.alerts().any(|a| a.text == NOT_ADDED), "not said");
        let go = hold_saves(&core);
        save_there(&mut core, dir.path());
        frames(&mut core, true, way, |c| {
            assert!(!followed(c, way), "{way}: before the save");
            !c.saves.is_empty()
        });
        frame(&mut core, true);
        assert!(!core.quit_after_save, "quit before the save was written");
        assert_eq!(core.lock().path(), Some(kept(dir.path()).as_path()), "{way}");
        assert!(core.prompts.new_session.is_none(), "{way}: before the save was written");
        go.send(()).unwrap();
        frames(&mut core, true, way, |c| {
            if way == "quit" { c.quit_after_save } else { followed(c, way) }
        });
        let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
        assert_eq!(saved.carts().count(), 1, "{way}: the work is not in the file");
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
    }
}

#[test]
fn an_untitled_session_that_could_not_be_saved_is_not_left() {
    for (i, fails) in ["panel", "name", "folder", "job", "copy", "write"].into_iter().enumerate() {
        // Quitting and closing in turn.
        let way = ["close", "quit"][i % 2];
        let (mut core, dir) = saving_untitled_to_leave(way);
        let mut snap = core.snapshot();
        let tiles = snap.project.carts().count();
        match fails {
            "panel" => core.new_session_cancelled(),
            "name" => {
                core.prompts.new_session.as_mut().unwrap().name = " ".into();
                let mut intents = Vec::new();
                core.create_session(&mut intents);
                assert!(intents.is_empty());
                core.new_session_cancelled();
            }
            "folder" => {
                let file = dir.path().join("file");
                std::fs::write(&file, b"x").unwrap();
                save_there(&mut core, &file);
                core.settle(Duration::from_secs(10));
                // Its panel comes back, for a Save As that is only that.
                assert!(core.prompts.new_session.take().is_some());
            }
            "job" | "copy" => {
                core.cleanup.gate.store(true, std::sync::atomic::Ordering::Release);
                save_there(&mut core, dir.path());
                frames(&mut core, true, "the copying", |c| c.job.is_some());
                if fails == "job" {
                    core.cancel_job();
                } else {
                    // A file stands where the copies would go.
                    let audio = dir.path().join("Kept").join("Audio");
                    std::fs::remove_dir(&audio).unwrap();
                    std::fs::write(&audio, b"in the way").unwrap();
                }
                core.cleanup.gate.store(false, std::sync::atomic::Ordering::Release);
                frames(&mut core, true, "its end", |c| c.job.is_none());
                assert_eq!(core.prompts.error.is_some(), fails == "copy");
            }
            _ => {
                let go = hold_saves(&core);
                save_there(&mut core, dir.path());
                frames(&mut core, true, "the save", |c| !c.saves.is_empty());
                let folder = dir.path().join("Kept");
                std::fs::remove_dir_all(&folder).unwrap();
                std::fs::write(&folder, b"in the way").unwrap();
                go.send(()).unwrap();
            }
        }
        all_written(&mut core);
        core.settle(Duration::from_secs(10));
        assert!(core.after_save.is_none(), "{fails}: a later save would {way}");
        for _ in 0..3 {
            frame(&mut core, true);
        }
        all_written(&mut core);
        assert!(!core.quit_after_save, "{fails}: quit");
        snap = core.snapshot();
        assert_eq!(snap.project.carts().count(), tiles, "{fails}: the work is gone");
        // With a file missing it was saved, and stays open so that can be seen to.
        assert_eq!(snap.dirty, fails != "copy", "{fails}");
        assert_eq!(snap.path.is_some(), matches!(fails, "copy" | "write"), "{fails}");
    }
}

/// `way` chosen in a saved session with nothing unsaved, and "Close …?" agreed.
pub(super) fn agree(core: &mut Core, a: PendingAction) {
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(a, &snap, &mut intents);
    let a = core.prompts.confirm_change.take().expect("the question");
    core.close_agreed(a, &snap, &mut intents);
    core.apply(intents);
}

/// A restore, or a new session, agreed and being looked at on a slow folder.
fn on_its_way(way: &str) -> (Core, tempfile::TempDir, Vec<PathBuf>, Sender<()>) {
    let (mut core, dir) = core();
    let backups = session_with_backups(&mut core, dir.path());
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    agree(&mut core, action(way, dir.path(), &backups));
    if way == "new" {
        core.prompts.new_session.as_mut().unwrap().name = "Fresh".into();
        core.prompts.new_session.as_mut().unwrap().location = dir.path().to_path_buf();
        let mut intents = Vec::new();
        core.create_session(&mut intents);
        core.apply(intents);
    }
    assert!(core.is_preparing());
    (core, dir, backups, go)
}

#[test]
fn nothing_is_asked_about_a_session_already_being_left() {
    for (way, comes) in [("restore", "Version 5"), ("new", "Fresh")] {
        let (mut core, dir, backups, go) = on_its_way(way);
        let snap = core.snapshot();
        let mut intents = Vec::new();
        for other in ["new", "close", "restore", "browse"] {
            core.request(action(other, dir.path(), &backups), &snap, &mut intents);
        }
        core.open_any(dir.path().join("a.dta"), &snap, &mut intents);
        assert!(core.prompts.import_choice.is_none(), "{way}: an import was asked about");
        // A second launch with a file: it waits.
        core.open_any(dir.path().join("other.bubble"), &snap, &mut intents);
        assert!(intents.is_empty(), "{way}: another change went ahead");
        let p = &core.prompts;
        assert!(p.confirm_discard.is_none() && p.confirm_change.is_none(), "{way}: asked");
        go.send(()).unwrap();
        frames(&mut core, true, comes, |c| c.lock().project().name == comes);
        core.loading_since = None;
        frames(&mut core, true, "the question about the file", |c| {
            c.prompts.confirm_discard.is_some() || c.prompts.confirm_change.is_some()
        });
        assert_eq!(core.lock().project().name, comes);
    }
}

#[test]
fn a_new_session_being_made_from_nothing_comes_before_a_file_opened_since() {
    let (mut core, dir) = core();
    other_session(dir.path());
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    let then = AfterCreate::Empty;
    core.apply(vec![Intent::CreateSession(dir.path().into(), "Fresh".into(), false, then)]);
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.open_any(dir.path().join("other.bubble"), &snap, &mut intents);
    core.apply(intents);
    go.send(()).unwrap();
    frames(&mut core, true, "the question about the file", |c| {
        assert!(c.prompts.held.is_none(), "the file was dropped");
        c.prompts.confirm_change.is_some()
    });
    assert_eq!(core.lock().project().name, "Fresh");
}

#[test]
fn quitting_with_save_never_writes_a_restored_version_over_the_session() {
    let (mut core, dir, _backups, go) = on_its_way("restore");
    let file = dir.path().join("show.bubble");
    let before = std::fs::read(&file).unwrap();
    // The interface asks before quitting, as something is still on its way in.
    assert!(core.has_unapplied_work());
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.save_first(AfterSave::Quit, &snap, &mut intents);
    core.apply(intents);
    go.send(()).unwrap();
    frames(&mut core, false, "the restore", |c| c.lock().project().name == "Version 5");
    core.loading_since = None;
    frames(&mut core, false, "the end of it", |c| c.after_save.is_none());
    all_written(&mut core);
    assert!(!core.quit_after_save);
    assert_eq!(std::fs::read(&file).unwrap(), before, "the restored version was saved");
    assert_eq!(core.prompts.held.as_ref().unwrap().1, "The session changed; it was not saved.");
}

#[test]
fn a_change_refused_behind_a_restore_does_not_follow_when_the_restore_is_cancelled() {
    let (mut core, dir, backups, go) = on_its_way("restore");
    let snap = core.snapshot();
    let mut intents = Vec::new();
    for other in ["new", "close", "restore"] {
        core.request(action(other, dir.path(), &backups), &snap, &mut intents);
    }
    core.apply(intents);
    go.send(()).unwrap();
    frames(&mut core, true, "the restore", |c| c.lock().project().name == "Version 5");
    core.cancel_load();
    // What the interface does once the old session's audio is back in.
    core.loading_since = None;
    core.reverting = false;
    for _ in 0..5 {
        frame(&mut core, true);
    }
    assert!(!core.has_unapplied_work() && !core.session_loading());
    assert!(core.prompts.new_session.is_none());
    let c = core.lock();
    assert_eq!(c.project().name, "Show");
    assert_eq!(c.path(), Some(dir.path().join("show.bubble").as_path()));
}

/// Files just dropped on a tile of a saved session: still being checked, or copied.
fn dropping(copied: bool) -> (Core, tempfile::TempDir, Vec<PathBuf>, impl Fn(&Core)) {
    let (mut core, dir) = core();
    let backups = session_with_backups(&mut core, dir.path());
    other_session(dir.path());
    let audio = dir.path().join("a.wav");
    std::fs::write(&audio, b"x").unwrap();
    let (go, wait) = channel();
    if copied {
        // As `assign_into_session`, which refuses a file that is not audio.
        let file = audio.clone();
        core.start_job("Copying 1 file into the session…".into(), move |_| {
            let _ = wait.recv_timeout(Duration::from_secs(20));
            JobResult::Assign(0, 0, 0, vec![file], Vec::new())
        });
    } else {
        core.prepare_gate = Some((wait, channel().0));
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![audio])]);
    }
    assert!(!core.lock().is_dirty());
    (core, dir, backups, move |_: &Core| go.send(()).unwrap())
}

#[test]
fn files_still_on_their_way_in_are_saved_before_the_session_is_left() {
    for copied in [false, true] {
        for way in WAYS {
            let (mut core, dir, backups, go) = dropping(copied);
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.request(action(way, dir.path(), &backups), &snap, &mut intents);
            assert!(intents.is_empty() && core.prompts.confirm_change.is_none());
            let a = core.prompts.confirm_discard.take().expect("the save question");
            core.save_first(AfterSave::Perform(a), &snap, &mut intents);
            core.apply(intents);
            for _ in 0..3 {
                frame(&mut core, true);
            }
            assert!(!followed(&core, way), "{way}: left without the files");
            // Playing never waits for it.
            let held = core.waiting.len();
            core.apply(vec![Intent::Trigger(Uuid::new_v4())]);
            assert_eq!(core.waiting.len(), held, "a trigger waits");
            go(&core);
            frames(&mut core, true, way, |c| followed(c, way));
            let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
            assert_eq!(saved.carts().count(), 1, "{way}: the files are not in the session");
            assert!(core.prompts.held.is_none(), "{:?}", core.prompts.held);
        }
    }
}

#[test]
fn a_session_whose_files_never_came_is_saved_and_not_left() {
    // A folder that does not answer; a copy that fails, is cancelled, or is cancelled and
    // never ends.
    for way in ["silent", "failed", "cancelled", "hung"] {
        for quit in [false, true] {
            let (mut core, dir) = core();
            let backups = session_with_backups(&mut core, dir.path());
            // Unsaved work of its own, which Save was answered for.
            core.apply(vec![Intent::AddPage]);
            let pages = core.lock().project().pages.len();
            let (go, wait) = channel::<()>();
            if way == "silent" {
                let audio = dir.path().join("a.wav");
                std::fs::write(&audio, b"x").unwrap();
                core.prepare_gate = Some((wait, channel().0));
                core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![audio])]);
            } else {
                core.start_job("Copying 1 file into the session…".into(), move |ctl| {
                    let _ = wait.recv_timeout(Duration::from_secs(30));
                    if ctl.cancelled() {
                        JobResult::Cancelled
                    } else {
                        JobResult::Failed("Could not copy it".into())
                    }
                });
            }
            let snap = core.snapshot();
            let mut intents = Vec::new();
            let what = if quit {
                AfterSave::Quit
            } else {
                core.request(action("close", dir.path(), &backups), &snap, &mut intents);
                AfterSave::Perform(core.prompts.confirm_discard.take().unwrap())
            };
            core.save_first(what, &snap, &mut intents);
            core.apply(intents);
            assert!(core.saves.is_empty(), "{way}: saved without waiting");
            match way {
                "silent" => core.prepare_give_up = Duration::from_millis(20),
                "failed" => go.send(()).unwrap(),
                _ => core.cancel_job(),
            }
            if way == "cancelled" {
                go.send(()).unwrap();
            }
            frames(&mut core, true, way, |c| c.after_save.is_none());
            let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
            assert_eq!(saved.pages.len(), pages, "{way}: Save was answered, and not done");
            assert!(core.lock().path().is_some() && !core.quit_after_save, "{way}: left");
            let said = "The session was saved and stays open: some files did not come in";
            assert_eq!(core.prompts.held.as_ref().unwrap().0, said);
        }
    }
}

#[test]
fn quitting_does_not_wait_for_ever_or_for_a_job_told_to_stop() {
    for told in [true, false] {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        core.apply(vec![Intent::AddPage]);
        // A share that is gone: the job never ends.
        let (_go, wait) = channel::<()>();
        core.start_job("Copying 1 file into the session…".into(), move |_| {
            let _ = wait.recv_timeout(Duration::from_secs(30));
            JobResult::Cancelled
        });
        if told {
            core.cancel_job();
        } else {
            core.prepare_give_up = Duration::from_millis(50);
        }
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.save_first(AfterSave::Quit, &snap, &mut intents);
        core.apply(intents);
        frames(&mut core, true, "the save", |c| c.after_save.is_none());
        assert!(!core.lock().is_dirty(), "not saved");
        // Without the files it was not said to do without, it stays open.
        assert_eq!(core.quit_after_save, told);
        assert_eq!(core.prompts.held.is_some(), !told);
    }
}

#[test]
fn a_save_that_waits_for_files_waits_for_a_load_that_may_be_cancelled() {
    for cancelled in [true, false] {
        let (mut core, dir, backups, go) = dropping(false);
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(action("close", dir.path(), &backups), &snap, &mut intents);
        let a = core.prompts.confirm_discard.take().unwrap();
        core.save_first(AfterSave::Perform(a), &snap, &mut intents);
        let before = std::fs::read(dir.path().join("show.bubble")).unwrap();
        start_loading_another(&mut core, dir.path());
        go(&core);
        for _ in 0..5 {
            frame(&mut core, true);
        }
        assert!(core.after_save.is_some(), "forgotten while its session could come back");
        if cancelled {
            core.cancel_load();
            core.loading_since = None;
            core.reverting = false;
            frames(&mut core, true, "the close", |c| followed(c, "close"));
            let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
            assert_eq!(saved.carts().count(), 1);
        } else {
            loaded(&mut core);
            frames(&mut core, true, "the end of it", |c| c.after_save.is_none());
            all_written(&mut core);
            assert_eq!(std::fs::read(dir.path().join("show.bubble")).unwrap(), before);
            assert_eq!(core.lock().project().name, "Other");
        }
    }
}

#[test]
fn an_import_into_a_new_session_counts_as_opening_one() {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    let hold = core.cleanup.gate.clone();
    hold.store(true, std::sync::atomic::Ordering::Release);
    agree(&mut core, PendingAction::Import(dir.path().join("a.dta")));
    let intents = create_there(&mut core, dir.path());
    core.apply(intents);
    frames(&mut core, true, "the import", |c| c.job.is_some());
    assert!(core.change_coming() && !core.work_coming());
    core.cancel_job();
    hold.store(false, std::sync::atomic::Ordering::Release);
}

#[test]
fn an_agreement_does_not_cover_files_dropped_since() {
    with_watchdog("agreements", Duration::from_secs(60), || {
        agreement_and_files(false);
        agreement_and_files(true);
    });
}

fn agreement_and_files(copied: bool) {
    let (mut core, dir, _backups, _go) = dropping(copied);
    let coming = core.agreement();
    // They were on their way when it was agreed: agreed to.
    assert!(core.still_agreed(Some(coming.clone())));
    let before = Agreement { coming: false, ..coming };
    assert!(!core.still_agreed(Some(before.clone())));
    let snap = core.snapshot();
    let mut intents = Vec::new();
    let choice = ImportChoice { file: dir.path().join("a.dta"), agreed: Some(before) };
    core.import_as_new(choice, &snap, &mut intents);
    assert!(core.prompts.confirm_discard.is_some(), "the files were lost without a question");
}

#[test]
fn an_edit_made_while_closing_is_asked_about_is_not_lost() {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(PendingAction::Close, &snap, &mut intents);
    core.apply(vec![Intent::AddPage]);
    let a = core.prompts.confirm_change.take().unwrap();
    let snap = core.snapshot();
    core.close_agreed(a, &snap, &mut intents);
    assert!(intents.is_empty(), "closed with an edit nobody agreed to lose");
    assert!(matches!(core.prompts.confirm_discard, Some(PendingAction::Close)));
}

#[test]
fn an_edit_made_while_a_new_session_is_imported_is_asked_about() {
    for edited in [false, true] {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        other_session(dir.path());
        let (go, wait) = channel();
        let made = dir.path().join("other.bubble");
        core.start_job("Importing a.dta…".into(), move |_| {
            let _ = wait.recv_timeout(Duration::from_secs(20));
            JobResult::Imported(made, None)
        });
        core.job.as_mut().unwrap().opens = true;
        // Nothing else is asked meanwhile.
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(PendingAction::Close, &snap, &mut intents);
        assert!(intents.is_empty() && core.prompts.confirm_change.is_none());
        if edited {
            core.apply(vec![Intent::AddPage]);
        }
        go.send(()).unwrap();
        frames(&mut core, true, "the import", |c| {
            c.prompts.confirm_discard.is_some() || c.lock().project().name == "Other"
        });
        assert_eq!(core.prompts.confirm_discard.is_some(), edited);
    }
}

/// The panel of a New Session or an import answered, in `dir`.
pub(super) fn create_there(core: &mut Core, dir: &Path) -> Vec<Intent> {
    let ns = core.prompts.new_session.as_mut().expect("the panel");
    ns.name = "Fresh".into();
    ns.location = dir.to_path_buf();
    let mut intents = Vec::new();
    core.create_session(&mut intents);
    intents
}

#[test]
fn an_edit_made_while_a_new_session_is_named_is_asked_about() {
    for way in ["new", "import"] {
        for edited in [false, true] {
            let (mut core, dir) = core();
            let backups = session_with_backups(&mut core, dir.path());
            agree(&mut core, action(way, dir.path(), &backups));
            if edited {
                core.apply(vec![Intent::AddPage]);
            }
            let intents = create_there(&mut core, dir.path());
            assert_eq!(intents.is_empty(), edited, "{way}: made without asking");
            let asked = core.prompts.confirm_discard.take();
            assert_eq!(asked.is_some(), edited);
            // Answered with Save: saved, and then made as it was named.
            let Some(a) = asked else { continue };
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.save_first(AfterSave::Perform(a), &snap, &mut intents);
            core.apply(intents);
            let folder = dir.path().join("Fresh");
            frames(&mut core, true, way, |c| folder.is_dir() && !c.is_preparing());
            let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
            assert_eq!(saved.pages.len(), snap.project.pages.len(), "{way}: the edit is gone");
            assert!(core.prompts.new_session.is_none(), "{way}: named again");
            if way == "new" {
                assert_eq!(core.lock().project().name, "Fresh");
            }
        }
    }
}

#[test]
fn changes_given_up_before_the_panel_are_not_asked_about_again() {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    core.apply(vec![Intent::AddPage]);
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(PendingAction::New, &snap, &mut intents);
    // Don't save.
    let a = core.prompts.confirm_discard.take().unwrap();
    core.perform(a, &mut intents);
    // The folder cannot be made: the panel comes back, and the same holds.
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    let intents = create_there(&mut core, &file);
    core.apply(intents);
    core.settle(Duration::from_secs(10));
    assert!(core.prompts.error.take().is_some());
    let panel = core.prompts.new_session.clone();
    assert_eq!(create_there(&mut core, dir.path()).len(), 1);
    assert!(core.prompts.confirm_discard.is_none());
    // But an edit made since is.
    core.prompts.new_session = panel;
    core.apply(vec![Intent::AddPage]);
    assert!(create_there(&mut core, dir.path()).is_empty());
    assert!(core.prompts.confirm_discard.is_some());
}

#[test]
fn a_file_that_waits_for_the_tiles_goes_once_something_is_chosen_by_hand() {
    // The same file and refused; the same to import; another session.
    for (waits, chosen) in [("b.bubble", "b.bubble"), ("b.dta", "b.dta"), ("b.bubble", "c.bubble")] {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        core.later = Some(dir.path().join(waits));
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.open_any(dir.path().join(chosen), &snap, &mut intents);
        let p = &mut core.prompts;
        assert!(p.confirm_change.take().is_some() || p.import_choice.take().is_some());
        // Cancelled; then nothing plays any more.
        core.raise_later(true, &snap, &mut intents);
        let p = &core.prompts;
        assert!(p.confirm_change.is_none() && p.import_choice.is_none(), "{chosen}: asked again");
    }
}

#[test]
fn a_file_asked_about_already_does_not_wait_too() {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.open_any(dir.path().join("b.bubble"), &snap, &mut intents);
    core.open_any(dir.path().join("b.bubble"), &snap, &mut intents);
    assert!(core.later.is_none());
    // Explorer may give capitals otherwise: one file on Windows, which the disk is not
    // asked about anywhere else.
    core.open_any(dir.path().join("B.bubble"), &snap, &mut intents);
    assert_eq!(core.later.is_none(), cfg!(windows));
}

/// An untitled session with a tile, and a real audio file to drop.
fn untitled_with_a_tile() -> (Core, tempfile::TempDir, PathBuf) {
    let (mut core, dir) = core();
    let a = dir.path().join("a.wav");
    std::fs::write(&a, b"x").unwrap();
    core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
    core.settle(Duration::from_secs(10));
    let b = dir.path().join("b.wav");
    std::fs::write(&b, silence()).unwrap();
    (core, dir, b)
}

/// A tenth of a second of silence: 16-bit, one channel, 48 kHz.
pub(super) fn silence() -> Vec<u8> {
    let mut b = b"RIFF".to_vec();
    b.extend(9636u32.to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend([1, 0, 1, 0]);
    b.extend(48_000u32.to_le_bytes());
    b.extend(96_000u32.to_le_bytes());
    b.extend([2, 0, 16, 0]);
    b.extend(b"data");
    b.extend(9600u32.to_le_bytes());
    b.resize(9644, 0);
    b
}

#[test]
fn a_file_dropped_on_an_untitled_session_with_tiles_is_added_to_it() {
    // Also with an edit made while it is being saved: nothing is asked for that.
    for edited in [false, true] {
        let (mut core, dir, b) = untitled_with_a_tile();
        let first = core.lock().project().pages[0].cell(0, 0).unwrap().cart.id;
        core.assign_into_session(0, 1, 1, vec![b]);
        let ns = core.prompts.new_session.as_ref().expect("the panel");
        assert!(matches!(ns.then, AfterCreate::SaveAs), "a new session would replace the tiles");
        let go = hold_saves(&core);
        save_there(&mut core, dir.path());
        frames(&mut core, true, "the save", |c| !c.saves.is_empty());
        if edited {
            core.apply(vec![Intent::AddPage]);
        }
        go.send(()).unwrap();
        frames(&mut core, true, "the file on its tile", |c| {
            let c = c.lock();
            c.project().pages[0].cell(1, 1).is_some()
        });
        let c = core.lock();
        assert_eq!(c.path(), Some(kept(dir.path()).as_path()));
        assert_eq!(c.project().pages[0].cell(0, 0).unwrap().cart.id, first);
        drop(c);
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        assert!(core.prompts.confirm_discard.is_none());
        // Saved with the tile before the file came.
        let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
        assert_eq!(saved.carts().count(), 1);
        assert!(dir.path().join("Kept").join("Audio").join("b.wav").is_file());
    }
}

#[test]
fn an_untitled_session_keeps_its_tiles_when_the_panel_for_a_file_comes_to_nothing() {
    for folder_fails in [false, true] {
        let (mut core, dir, b) = untitled_with_a_tile();
        core.assign_into_session(0, 1, 1, vec![b]);
        if folder_fails {
            let file = dir.path().join("file");
            std::fs::write(&file, b"x").unwrap();
            save_there(&mut core, &file);
            core.settle(Duration::from_secs(10));
            assert!(core.prompts.error.is_some());
            assert!(core.prompts.new_session.is_some(), "the panel did not come back");
            assert!(core.after_save.is_some(), "the file would not be added after all");
        }
        core.new_session_cancelled();
        for _ in 0..3 {
            frame(&mut core, true);
        }
        assert!(core.after_save.is_none(), "a later save would add the file");
        assert!(!not_added_is_said(&core), "said of a panel cancelled by hand");
        let c = core.lock();
        assert!(c.path().is_none() && c.is_dirty());
        assert_eq!(c.project().carts().count(), 1);
    }
}

#[test]
fn work_without_tiles_counts_and_an_empty_session_goes_on_as_before() {
    let (mut core, dir) = core();
    let b = dir.path().join("b.wav");
    std::fs::write(&b, silence()).unwrap();
    core.assign_into_session(0, 1, 1, vec![b.clone()]);
    let ns = core.prompts.new_session.as_ref().unwrap();
    assert!(matches!(ns.then, AfterCreate::Assign(0, 1, 1, _)));
    // An edit behind that panel is asked about.
    core.apply(vec![Intent::AddPage]);
    assert!(create_there(&mut core, dir.path()).is_empty(), "the page would be gone");
    assert!(core.prompts.confirm_discard.take().is_some());
    // And with a page of its own, the session is the one that is saved.
    core.assign_into_session(0, 1, 1, vec![b]);
    let ns = core.prompts.new_session.as_ref().unwrap();
    assert!(matches!(ns.then, AfterCreate::SaveAs));
}

#[test]
fn a_file_dropped_while_an_untitled_session_is_left_does_not_take_its_place() {
    let (mut core, dir, b) = untitled_with_a_tile();
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(PendingAction::New, &snap, &mut intents);
    core.assign_into_session(0, 1, 1, vec![b]);
    assert!(core.after_save.is_none() && core.prompts.new_session.is_none());
    assert!(core.prompts.confirm_discard.is_some());
    assert!(core.alerts().any(|a| a.text == NOT_ADDED), "not said");
    drop(dir);
}

#[test]
fn an_edit_made_while_the_next_session_is_read_is_asked_about() {
    for (way, comes) in [("restore", "Version 5"), ("new", "Fresh")] {
        // Waiting in line behind the check, or made at once (a trigger being set, say).
        for in_line in [true, false] {
            let (mut core, _dir, _backups, go) = on_its_way(way);
            let pages = core.lock().project().pages.len();
            if in_line {
                core.apply(vec![Intent::AddPage]);
                assert_eq!(core.waiting.len(), 1);
            } else {
                core.lock().add_page("Two", 4, 4);
            }
            go.send(()).unwrap();
            frames(&mut core, true, way, |c| {
                assert_eq!(c.lock().project().name, "Show", "{way}: the edit was lost");
                c.prompts.confirm_discard.is_some()
            });
            assert_eq!(core.lock().project().pages.len(), pages + 1);
            assert!(core.prompts.held.is_none());
            // Not to be kept: the change is made as it was chosen.
            let a = core.prompts.confirm_discard.take().unwrap();
            let mut intents = Vec::new();
            core.perform(a, &mut intents);
            core.apply(intents);
            frames(&mut core, true, comes, |c| c.lock().project().name == comes);
        }
    }
}

/// Unsaved work left by a crash: an untitled session called `name`, with a page more than
/// a new one. Its file, which is in the recovery folder.
fn left_behind(name: &str) -> (PathBuf, Cleanup) {
    let mut p = Controller::new_project(name);
    let page = p.pages[0].clone();
    p.pages.push(bubble_project::Page { id: Uuid::new_v4(), ..page });
    let folder = recovery_dir().unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("Untitled-{}.bubble", Uuid::new_v4()));
    std::fs::write(&file, bubble_project::io::to_json_string(&p)).unwrap();
    (file.clone(), Cleanup(file))
}

/// "Restore unsaved changes?" answered for the first one offered.
fn recover_first(core: &mut Core, restore: bool) {
    let snap = core.snapshot();
    core.answer_recover(0, restore, &snap);
}

fn name(core: &Core) -> String {
    core.lock().project().name.clone()
}

fn loads(file: &Path) -> String {
    bubble_project::io::load(file).map(|p| p.name).unwrap_or_else(|e| e.to_string())
}

#[test]
fn restoring_a_second_untitled_session_asks_about_the_first() {
    for answer in ["save", "cancel", "don't save"] {
        let (mut core, dir) = core();
        own_session_id(&mut core);
        let ((a, _a), (b, _b)) = (left_behind("First"), left_behind("Second"));
        core.prompts.recover = vec![(a.clone(), None), (b.clone(), None)];
        recover_first(&mut core, true);
        assert_eq!(name(&core), "First");
        // A crash now, or a power cut, loses nothing: the next start offers it.
        all_written(&mut core);
        assert_eq!(loads(&a), "First", "its file went with nothing saved");

        recover_first(&mut core, true);
        assert_eq!(name(&core), "First", "replaced without a question");
        let asked = core.prompts.confirm_discard.take().expect("the save question");
        match answer {
            "save" => {
                let snap = core.snapshot();
                let mut intents = Vec::new();
                core.save_first(AfterSave::Perform(asked), &snap, &mut intents);
                save_there(&mut core, dir.path());
                frames(&mut core, true, "the second", |c| name(c) == "Second");
                all_written(&mut core);
                core.finish_writes();
                let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
                assert_eq!(saved.pages.len(), 2);
                assert!(!a.exists(), "saved, and still offered at the next start");
            }
            "cancel" => {
                frame(&mut core, true);
                all_written(&mut core);
                assert_eq!(name(&core), "First");
                assert_eq!(loads(&a), "First");
            }
            _ => {
                let mut intents = Vec::new();
                core.leave_unsaved(asked, &mut intents);
                assert_eq!(name(&core), "Second");
                frame(&mut core, true);
                all_written(&mut core);
                core.finish_writes();
                assert!(!a.exists(), "given up, and still offered at the next start");
            }
        }
        assert_eq!(loads(&b), "Second", "{answer}: the second's only copy went");
    }
}

#[test]
fn a_recovered_session_is_autosaved_in_its_own_file() {
    let (mut core, _dir) = core();
    own_session_id(&mut core);
    let (a, _a) = left_behind("First");
    core.recover(&a, None);
    core.apply(vec![Intent::AddPage]);
    autosave_once_quiet(&mut core);
    write_out(&mut core);
    assert_eq!(bubble_project::io::load(&a).unwrap().pages.len(), 3, "the edit is not kept");
    assert!(!untitled_file(&core).exists(), "two of it would be offered at the next start");
    // As it is kept in a crash.
    core.apply(vec![Intent::AddPage]);
    crate::crash::autosave_now(&core.ctrl, core.session_id);
    assert_eq!(bubble_project::io::load(&a).unwrap().pages.len(), 4);
    assert!(!untitled_file(&core).exists());
    // In use here: opening something does not offer it again.
    core.find_recoverable();
    assert!(!core.prompts.recover.iter().any(|(p, _)| *p == a), "offered while it is open");
    // Quitting with Don't save gives it up.
    core.remove_autosave();
    core.finish_writes();
    assert!(!a.exists());
}

#[test]
fn a_recovery_file_stays_when_the_session_could_not_be_saved() {
    let (mut core, dir) = core();
    own_session_id(&mut core);
    let (a, _a) = left_behind("First");
    core.recover(&a, None);
    let go = hold_saves(&core);
    core.begin_new_session(String::new(), AfterCreate::SaveAs);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the save", |c| !c.saves.is_empty());
    let folder = dir.path().join("Kept");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, b"in the way").unwrap();
    go.send(()).unwrap();
    all_written(&mut core);
    core.finish_writes();
    assert!(core.prompts.error.is_some());
    assert_eq!(loads(&a), "First", "gone, and not saved");
}

#[test]
fn a_recovered_named_session_keeps_its_autosave_until_it_is_saved() {
    for save in [true, false] {
        let (mut core, dir) = core();
        own_session_id(&mut core);
        let file = edited_session(&core, dir.path());
        let auto = autosave_path(&file);
        let mut p = core.lock().project().clone();
        p.name = "Unsaved".into();
        std::fs::write(&auto, bubble_project::io::to_json_string(&p)).unwrap();
        // As opened at start-up: saved, with the autosave beside it.
        let on_disk = bubble_project::io::load(&file).unwrap();
        core.lock().replace_project(on_disk, Some(file.clone()));
        let (b, _b) = left_behind("Second");
        core.prompts.recover = vec![(auto.clone(), Some(file.clone())), (b, None)];
        recover_first(&mut core, true);
        assert_eq!(name(&core), "Unsaved");
        all_written(&mut core);
        assert_eq!(loads(&auto), "Unsaved", "a crash now would lose it");
        recover_first(&mut core, true);
        assert_eq!(name(&core), "Unsaved", "replaced without a question");
        let asked = core.prompts.confirm_discard.take().expect("the save question");
        let mut intents = Vec::new();
        if save {
            let snap = core.snapshot();
            core.save_first(AfterSave::Perform(asked), &snap, &mut intents);
            core.apply(intents);
        } else {
            core.leave_unsaved(asked, &mut intents);
        }
        frames(&mut core, true, "the second", |c| name(c) == "Second");
        frame(&mut core, true);
        all_written(&mut core);
        core.finish_writes();
        assert!(!auto.exists());
        assert_eq!(loads(&file) == "Unsaved", save);
    }
}

#[test]
fn discarding_one_recovered_session_leaves_the_others() {
    let (mut core, _dir) = core();
    own_session_id(&mut core);
    let ((a, _a), (b, _b), (c, _c)) =
        (left_behind("First"), left_behind("Second"), left_behind("Third"));
    core.prompts.recover = vec![(a.clone(), None), (b.clone(), None), (c.clone(), None)];
    recover_first(&mut core, true);
    recover_first(&mut core, false);
    // Not waited for: not offered again even before the file has gone.
    core.find_recoverable();
    let offered: Vec<_> = core.prompts.recover.iter().map(|(p, _)| p.clone()).collect();
    assert!(!offered.contains(&a) && !offered.contains(&b) && offered.contains(&c));
    core.finish_writes();
    assert!(!b.exists(), "discarded, and still there");
    assert_eq!((loads(&a), loads(&c)), ("First".into(), "Third".into()));
    assert_eq!(name(&core), "First");
}

#[test]
fn given_up_work_stays_while_its_session_can_come_back() {
    let (mut core, dir) = core();
    own_session_id(&mut core);
    let (a, _a) = left_behind("First");
    core.recover(&a, None);
    other_session(dir.path());
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(action("open", dir.path(), &[]), &snap, &mut intents);
    let asked = core.prompts.confirm_discard.take().unwrap();
    core.leave_unsaved(asked, &mut intents);
    core.apply(intents);
    frames(&mut core, false, "the other", |c| name(c) == "Other");
    for _ in 0..3 {
        frame(&mut core, false);
    }
    core.finish_writes();
    assert_eq!(loads(&a), "First", "gone while Cancel would bring it back");
    core.cancel_load();
    core.loading_since = None;
    core.reverting = false;
    assert_eq!(name(&core), "First");
    // Back, it is autosaved where it was.
    core.apply(vec![Intent::AddPage]);
    core.write_autosave();
    core.finish_writes();
    assert_eq!(bubble_project::io::load(&a).unwrap().pages.len(), 3);
}

#[test]
fn a_recovery_file_that_cannot_be_read_is_kept() {
    let (mut core, _dir) = core();
    let (a, _a) = left_behind("First");
    std::fs::write(&a, b"not a session").unwrap();
    core.prompts.recover = vec![(a.clone(), None)];
    recover_first(&mut core, true);
    core.finish_writes();
    assert!(core.prompts.error.is_some() && a.exists());
}

#[test]
fn an_untitled_session_given_up_for_another_is_not_offered_again() {
    let (mut core, dir) = core();
    own_session_id(&mut core);
    let own = untitled_file(&core);
    let _clean = Cleanup(own.clone());
    core.apply(vec![Intent::AddPage]);
    core.write_autosave();
    core.finish_writes();
    assert!(own.is_file());
    other_session(dir.path());
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(action("open", dir.path(), &[]), &snap, &mut intents);
    let asked = core.prompts.confirm_discard.take().unwrap();
    core.leave_unsaved(asked, &mut intents);
    core.apply(intents);
    frames(&mut core, true, "the other", |c| name(c) == "Other");
    assert!(!core.prompts.recover.iter().any(|(p, _)| *p == own), "offered after Don't save");
    // Its audio is ready: Cancel would not bring the first one back.
    core.loading_since = None;
    for _ in 0..3 {
        frame(&mut core, true);
    }
    core.finish_writes();
    assert!(!own.exists(), "given up, and offered at the next start");
}

/// A saved session, and audio files "one", "two" and "three" elsewhere to drop on it. No
/// job gets to the disk until the flag is let go.
fn to_drop() -> (Core, tempfile::TempDir, [PathBuf; 3], Arc<std::sync::atomic::AtomicBool>) {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    let from = dir.path().join("elsewhere");
    std::fs::create_dir(&from).unwrap();
    let files = ["one", "two", "three"].map(|n| from.join(format!("{n}.wav")));
    for f in &files {
        std::fs::write(f, silence()).unwrap();
    }
    let hold = core.cleanup.gate.clone();
    hold.store(true, Relaxed);
    (core, dir, files, hold)
}

pub(super) fn on_tile(core: &Core, row: u16, col: u16) -> String {
    on_page(core, 0, row, col)
}

pub(super) fn on_page(core: &Core, page: usize, row: u16, col: u16) -> String {
    let asset = {
        let c = core.lock();
        c.project().pages[page].cell(row, col).and_then(|t| t.cart.asset)
    };
    let files = core.asset_files();
    let file = files.iter().find(|(id, _)| Some(*id) == asset).map(|(_, p)| p);
    file.and_then(|p| p.file_stem()).unwrap_or_default().to_string_lossy().into_owned()
}

pub(super) fn idle(core: &Core) -> bool {
    !core.has_jobs() && !core.has_unapplied_work() && !core.looking_outside()
}

#[test]
fn files_dropped_while_others_are_copied_all_get_their_tiles() {
    for save in [false, true] {
        let (mut core, dir, [one, two, three], hold) = to_drop();
        core.assign_into_session(0, 0, 0, vec![one]);
        core.assign_into_session(0, 0, 2, vec![two]);
        // On the tile the first is on its way to, still empty to look at: the next free one.
        core.assign_into_session(0, 0, 0, vec![three]);
        assert!(core.work_coming());
        if save {
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.save_first(AfterSave::Quit, &snap, &mut intents);
            core.apply(intents);
        }
        hold.store(false, Relaxed);
        if save {
            frames(&mut core, true, "the save", |c| c.quit_after_save);
            let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
            assert_eq!(saved.carts().count(), 3, "saved without some of them");
        } else {
            frames(&mut core, true, "the files", idle);
        }
        assert_eq!([0, 1, 2].map(|c| on_tile(&core, 0, c)), ["one", "three", "two"]);
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
    }
}

#[test]
fn a_file_dropped_while_a_session_is_saved_elsewhere_goes_where_it_went() {
    let (mut core, dir, [one, two, _], hold) = to_drop();
    hold.store(false, Relaxed);
    core.assign_into_session(0, 0, 0, vec![one]);
    frames(&mut core, true, "the first", idle);
    hold.store(true, Relaxed);
    core.begin_new_session(String::new(), AfterCreate::SaveAs);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the copy", |c| c.job.is_some());
    core.assign_into_session(0, 0, 1, vec![two]);
    // It takes a moment after the copy until the session is the other one.
    core.prepare_delay = Duration::from_millis(100);
    hold.store(false, Relaxed);
    frames(&mut core, true, "both", idle);
    core.finish_writes();
    assert!(kept(dir.path()).is_file(), "the Save As was lost");
    assert_eq!(core.lock().path(), Some(kept(dir.path()).as_path()));
    assert_eq!(on_tile(&core, 0, 1), "two");
    assert!(dir.path().join("Kept").join("Audio").join("two.wav").is_file());
}

#[test]
fn a_save_as_asked_for_while_a_file_is_copied_has_that_file() {
    let (mut core, dir, [one, ..], hold) = to_drop();
    core.assign_into_session(0, 0, 0, vec![one]);
    core.begin_new_session(String::new(), AfterCreate::SaveAs);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the Save As in line", |c| !c.queued.is_empty());
    hold.store(false, Relaxed);
    frames(&mut core, true, "both", idle);
    core.finish_writes();
    let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
    assert_eq!(saved.carts().count(), 1);
    assert!(dir.path().join("Kept").join("Audio").join("one.wav").is_file());
}

#[test]
fn a_job_that_does_not_stop_holds_up_no_other() {
    // Cancelled, and still hanging on a share that is gone; or its session has gone.
    for gone in [false, true] {
        let (mut core, _dir, [one, ..], hold) = to_drop();
        hold.store(false, Relaxed);
        core.prepare_give_up = Duration::from_millis(50);
        let (_go, wait) = channel::<()>();
        core.start_job("Copying 1 file into the session…".into(), move |_| {
            let _ = wait.recv_timeout(Duration::from_secs(30));
            JobResult::Cancelled
        });
        if gone {
            let (p, path) = {
                let c = core.lock();
                (c.project().clone(), c.path().map(Path::to_path_buf))
            };
            core.lock().replace_project(p, path);
        } else {
            core.cancel_job();
        }
        core.assign_into_session(0, 0, 0, vec![one]);
        core.prepare_give_up = Duration::from_millis(50);
        frames(&mut core, true, "the file", |c| on_tile(c, 0, 0) == "one");
        let said = core.prompts.held.as_ref().map(|(short, _)| short.clone());
        let lost = "The session changed; \u{201c}Copying 1 file into the session\u{201d} was not finished";
        assert_eq!(said.as_deref(), gone.then_some(lost));
    }
}

#[test]
fn a_file_waiting_for_a_session_that_goes_is_said() {
    let (mut core, _dir, [one, two, three], hold) = to_drop();
    core.assign_into_session(0, 0, 0, vec![one]);
    core.assign_into_session(0, 0, 1, vec![two, three]);
    core.lock().replace_project(Controller::new_project("Other"), None);
    hold.store(false, Relaxed);
    frames(&mut core, true, "the end of both", idle);
    assert_eq!(core.lock().project().carts().count(), 0, "in the wrong session");
    let (_, said) = core.prompts.held.as_ref().expect("nothing said");
    assert!(said.contains("Copying 1 file ") && said.contains("Copying 2 files "), "{said}");
}

#[test]
fn a_second_file_dropped_on_an_empty_untitled_session_does_not_replace_the_first() {
    let (mut core, dir) = core();
    let b = dir.path().join("b.wav");
    std::fs::write(&b, silence()).unwrap();
    core.assign_into_session(0, 1, 1, vec![b.clone()]);
    core.assign_into_session(0, 2, 2, vec![b]);
    let ns = core.prompts.new_session.as_ref().unwrap();
    assert!(matches!(ns.then, AfterCreate::Assign(0, 1, 1, _)), "the first was forgotten");
    assert!(core.alerts().any(|a| a.text == NOT_ADDED), "not said");
}

#[test]
fn closing_now_forgets_the_jobs_in_line() {
    let (mut core, _dir, [one, two, _], hold) = to_drop();
    core.assign_into_session(0, 0, 0, vec![one]);
    core.assign_into_session(0, 0, 1, vec![two]);
    assert!(core.waited_job().is_some());
    core.cancel_job();
    assert!(core.waited_job().is_some(), "the second is not waited for");
    assert!(core.work_coming(), "the second is not counted");
    core.cancel_jobs();
    assert!(core.waited_job().is_none() && !core.work_coming());
    hold.store(false, Relaxed);
}

#[test]
fn only_files_forgotten_in_line_are_said_to_be_not_added() {
    for what in ["files", "files for a new session", "import as a session", "import into this", "save as"] {
        let (mut core, dir, [one, two, _], hold) = to_drop();
        core.assign_into_session(0, 0, 0, vec![one]);
        let to = dir.path().join("New").join("New.bubble");
        let src = dir.path().join("Old");
        let then = |core: &mut Core, then| core.start_after_create(then, to, "New".into(), false);
        match what {
            "files" => core.assign_into_session(0, 0, 1, vec![two]),
            "files for a new session" => {
                then(&mut core, AfterCreate::Assign(0, 0, 1, Incoming::Files(vec![two])));
            }
            "import as a session" => then(&mut core, AfterCreate::Import(src)),
            "import into this" => core.import_into_current(src),
            _ => then(&mut core, AfterCreate::SaveAs),
        }
        assert_eq!(core.queued.len(), 1, "{what}");
        core.cancel_jobs();
        let said = core.alerts().any(|a| a.text == NOT_ADDED);
        assert_eq!(said, what.starts_with("files"), "{what}");
        assert!(core.prompts.error.is_none() && core.prompts.held.is_none(), "{what}");
        hold.store(false, Relaxed);
    }
}

#[test]
fn a_file_dropped_while_the_next_session_is_read_is_asked_about() {
    for (way, comes) in [("restore", "Version 5"), ("new", "Fresh")] {
        for before in [false, true] {
            let (mut core, dir) = core();
            let backups = session_with_backups(&mut core, dir.path());
            let audio = dir.path().join("one.wav");
            std::fs::write(&audio, silence()).unwrap();
            let hold = core.cleanup.gate.clone();
            hold.store(true, Relaxed);
            if before {
                core.assign_into_session(0, 0, 0, vec![audio.clone()]);
            }
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.request(action(way, dir.path(), &backups), &snap, &mut intents);
            let p = &mut core.prompts;
            let a = p.confirm_change.take().or(p.confirm_discard.take()).expect("the question");
            let (go, wait) = channel();
            core.prepare_gate = Some((wait, channel().0));
            core.perform(a, &mut intents);
            if way == "new" {
                intents = create_there(&mut core, dir.path());
            }
            core.apply(intents);
            assert!(core.is_preparing());
            if !before {
                core.assign_into_session(0, 0, 0, vec![audio]);
            }
            go.send(()).unwrap();
            frames(&mut core, true, way, |c| {
                c.prompts.confirm_discard.is_some() || c.lock().project().name == comes
            });
            // One already being copied was asked about then.
            assert_eq!(core.prompts.confirm_discard.is_none(), before, "{way}");
            hold.store(false, Relaxed);
        }
    }
}

#[test]
fn quitting_waits_for_files_that_keep_coming_in() {
    let (mut core, dir) = core();
    session_with_backups(&mut core, dir.path());
    core.apply(vec![Intent::AddPage]);
    // Longer in all than a job that stands still is waited for.
    core.prepare_give_up = Duration::from_millis(500);
    core.start_job("Copying 15 files into the session…".into(), |ctl| {
        ctl.set_total(15);
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(100));
            ctl.step();
        }
        JobResult::Merged(Box::new(Controller::new_project("Added")))
    });
    let pages = core.lock().project().pages.len();
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.save_first(AfterSave::Quit, &snap, &mut intents);
    core.apply(intents);
    frames(&mut core, true, "the save", |c| c.after_save.is_none());
    assert!(core.quit_after_save && core.prompts.held.is_none(), "given up on");
    let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
    assert_eq!(saved.pages.len(), pages + 1);
}

#[test]
fn an_edit_made_while_the_folder_of_an_import_is_made_is_asked_about() {
    for edited in [false, true] {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        other_session(dir.path());
        let hold = core.cleanup.gate.clone();
        hold.store(true, Relaxed);
        agree(&mut core, PendingAction::Import(dir.path().join("a.dta")));
        let (go, wait) = channel();
        core.prepare_gate = Some((wait, channel().0));
        let intents = create_there(&mut core, dir.path());
        core.apply(intents);
        assert!(core.is_preparing());
        if edited {
            core.lock().add_page("Two", 4, 4);
        }
        go.send(()).unwrap();
        frames(&mut core, true, "the import", |c| c.job.is_some());
        // Its result, as if there had been a file to import.
        let (tx, rx) = channel();
        tx.send(JobResult::Imported(dir.path().join("other.bubble"), None)).unwrap();
        core.job.as_mut().unwrap().rx = rx;
        frames(&mut core, true, "the session", |c| {
            c.prompts.confirm_discard.is_some() || c.lock().project().name == "Other"
        });
        assert_eq!(core.prompts.confirm_discard.is_some(), edited);
        hold.store(false, Relaxed);
    }
}

/// A saved session opened with the autosave of a crash beside it ("Unsaved"), and changed
/// since by Bubble itself: a file from outside it was collected.
fn opened_after_a_crash() -> (Core, tempfile::TempDir, PathBuf, PathBuf) {
    let (mut core, dir) = core();
    own_session_id(&mut core);
    let folder = dir.path().join("Show");
    std::fs::create_dir(&folder).unwrap();
    let sound = dir.path().join("outside.wav");
    std::fs::write(&sound, silence()).unwrap();
    let file = folder.join("show.bubble");
    let auto = autosave_path(&file);
    core.lock().save_as(&file).unwrap();
    assert!(core.lock().assign_files(0, 0, 0, &[sound]).iter().all(Result::is_ok));
    let mut p = core.lock().project().clone();
    bubble_project::io::save(&mut p, &file).unwrap();
    p.name = "Unsaved".into();
    std::fs::write(&auto, bubble_project::io::to_json_string(&p)).unwrap();
    open_again(&mut core, &file);
    assert!(core.lock().is_dirty(), "nothing was collected");
    assert_eq!(offered(&core), std::slice::from_ref(&auto));
    (core, dir, file, auto)
}

/// Opens `file` and lets Bubble do what it does by itself then.
fn open_again(core: &mut Core, file: &Path) {
    core.start_open(file.to_path_buf(), false);
    frames(core, true, "the session", |c| c.opening.is_none());
    loaded(core);
    core.collect_when_idle();
    frames(core, true, "the files collected", idle);
}

/// The autosaves offered of a session with a file.
fn offered(core: &Core) -> Vec<PathBuf> {
    let all = core.prompts.recover.iter();
    all.filter(|(_, s)| s.is_some()).map(|(f, _)| f.clone()).collect()
}

fn pages(file: &Path) -> usize {
    bubble_project::io::load(file).unwrap().pages.len()
}

#[test]
fn an_autosave_is_restored_over_bubbles_own_changes_without_a_question() {
    let (mut core, _dir, file, auto) = opened_after_a_crash();
    autosave_once_quiet(&mut core);
    core.finish_writes();
    assert_eq!(loads(&auto), "Unsaved", "written over before it was restored");
    crate::crash::autosave_now(&core.ctrl, core.session_id);
    assert_eq!(loads(&auto), "Unsaved", "written over in a crash");
    assert_eq!(crate::autosave::left_behind(&file).files.len(), 1, "a second one to ask about");

    recover_first(&mut core, true);
    assert!(core.prompts.confirm_discard.is_none(), "asked about Bubble's own changes");
    assert_eq!(name(&core), "Unsaved");
    // What Bubble does as a session opens is done for this one too.
    core.collect_when_idle();
    frames(&mut core, true, "the files collected", idle);
    let folder = core.lock().project_dir().unwrap();
    let collected = |core: &Core| core.asset_files().iter().all(|(_, p)| p.starts_with(&folder));
    assert!(collected(&core));
    // Edited, it goes on in the same file; saved, nothing is left.
    core.apply(vec![Intent::AddPage]);
    core.write_autosave();
    core.finish_writes();
    assert_eq!((loads(&auto), pages(&auto)), ("Unsaved".into(), 2));
    core.apply(vec![Intent::Save]);
    poll_until(&mut core, "the save", |c| c.saves.is_empty());
    core.finish_writes();
    assert_eq!((loads(&file), pages(&file)), ("Unsaved".into(), 2));
    assert!(crate::autosave::left_behind(&file).files.is_empty());
}

#[test]
fn an_autosave_still_to_be_restored_outlives_whatever_is_done_first() {
    let ways = [
        "wait", "crash", "save", "save as", "save then restore", "don't save then restore",
        "cancel", "open another", "close", "quit with don't save", "restore a backup",
    ];
    for way in ways {
        let (mut core, dir, file, auto) = opened_after_a_crash();
        // An edit of the person's own.
        core.apply(vec![Intent::AddPage]);
        autosave_once_quiet(&mut core);
        core.finish_writes();
        assert_eq!(loads(&auto), "Unsaved", "written over by an ordinary autosave");
        let theirs = crate::autosave::left_behind(&file).files;
        assert_eq!(theirs.len(), 2, "{way}: the edit is not kept anywhere");
        let mut intents = Vec::new();
        let ask = |core: &mut Core| {
            recover_first(core, true);
            assert_ne!(name(core), "Unsaved", "{way}: the edit was replaced without a question");
            core.prompts.confirm_discard.take().expect("the save question")
        };
        match way {
            "crash" => {
                core.apply(vec![Intent::AddPage]);
                crate::crash::autosave_now(&core.ctrl, core.session_id);
                assert_eq!(pages(&theirs[1]), 3);
            }
            "save" => intents.push(Intent::Save),
            "save as" => {
                core.begin_new_session(String::new(), AfterCreate::SaveAs);
                save_there(&mut core, dir.path());
            }
            "save then restore" => {
                let asked = ask(&mut core);
                let snap = core.snapshot();
                core.save_first(AfterSave::Perform(asked), &snap, &mut intents);
            }
            "don't save then restore" => {
                let asked = ask(&mut core);
                core.leave_unsaved(asked, &mut intents);
            }
            "cancel" => drop(ask(&mut core)),
            "open another" => {
                other_session(dir.path());
                let snap = core.snapshot();
                core.request(action("open", dir.path(), &[]), &snap, &mut intents);
                let asked = core.prompts.confirm_discard.take().unwrap();
                core.leave_unsaved(asked, &mut intents);
            }
            "close" => intents.push(Intent::CloseSession),
            "quit with don't save" => core.remove_autosave(),
            "restore a backup" => {
                let p = core.lock().project().clone();
                core.lock().replace_project(p, Some(file.clone()));
                core.apply(vec![Intent::AddPage]);
                core.write_autosave();
            }
            _ => {}
        }
        core.apply(intents);
        frames(&mut core, true, way, |c| idle(c) && c.opening.is_none() && c.saves.is_empty());
        if way == "open another" {
            loaded(&mut core);
            frame(&mut core, true);
        }
        if way.ends_with("then restore") {
            frames(&mut core, true, way, |c| name(c) == "Unsaved");
            frame(&mut core, true);
        }
        core.finish_writes();
        core.poll_writes();
        core.finish_writes();
        assert_eq!(loads(&auto), "Unsaved", "{way}: gone before it was restored");
        if way.starts_with("save") && way != "save as" {
            assert_eq!(pages(&file), 2, "{way}: the edit was not saved");
        }
        // The next start: it is offered, and the edit too unless it was dealt with.
        let (mut next, _dir) = self::core();
        next.start_open(file.clone(), true);
        frames(&mut next, true, "the next start", |c| c.opening.is_none());
        let kept = ["wait", "crash", "cancel", "restore a backup"].contains(&way);
        assert_eq!(offered(&next).len(), 1 + usize::from(kept), "{way}");
        assert_eq!(offered(&next)[0], auto);
    }
}

#[test]
fn of_two_autosaves_of_a_session_neither_is_written_over() {
    for first in [0, 1] {
        let (mut core, _dir, file, auto) = opened_after_a_crash();
        core.apply(vec![Intent::AddPage]);
        crate::crash::autosave_now(&core.ctrl, core.session_id);
        let (mut next, _dir2) = self::core();
        own_session_id(&mut next);
        open_again(&mut next, &file);
        let both = offered(&next);
        assert_eq!((both.len(), &both[0]), (2, &auto));
        let before: Vec<_> = both.iter().map(|f| std::fs::read(f).unwrap()).collect();
        let snap = next.snapshot();
        next.answer_recover(first, true, &snap);
        next.apply(vec![Intent::AddPage]);
        next.write_autosave();
        next.finish_writes();
        let other = 1 - first;
        assert_eq!(std::fs::read(&both[other]).unwrap(), before[other], "{first}");
        assert_eq!(crate::autosave::left_behind(&file).files, both);
        // The other one takes the place of work that is not saved: asked.
        recover_first(&mut next, true);
        assert!(next.prompts.confirm_discard.is_some());
    }
}

#[test]
fn an_autosave_is_offered_again_when_opening_another_session_is_cancelled() {
    let (mut core, dir, _file, auto) = opened_after_a_crash();
    start_loading_another(&mut core, dir.path());
    assert!(offered(&core).is_empty());
    core.cancel_load();
    assert_eq!(offered(&core), std::slice::from_ref(&auto));
    core.apply(vec![Intent::AddPage]);
    core.write_autosave();
    core.finish_writes();
    assert_eq!(loads(&auto), "Unsaved");
}

#[test]
fn work_given_up_is_not_offered_when_the_same_session_opens_again() {
    let (mut core, dir) = core();
    own_session_id(&mut core);
    let file = edited_session(&core, dir.path());
    core.write_autosave();
    core.finish_writes();
    let mut intents = Vec::new();
    core.leave_unsaved(PendingAction::Open(file.clone()), &mut intents);
    core.apply(intents);
    frames(&mut core, true, "the session", |c| c.opening.is_none());
    assert!(offered(&core).is_empty());
    loaded(&mut core);
    frame(&mut core, true);
    core.finish_writes();
    assert!(crate::autosave::left_behind(&file).files.is_empty());
}

#[test]
fn the_same_session_opened_again_offers_the_autosave_of_the_crash_and_not_what_was_given_up() {
    let (mut core, _dir, file, auto) = opened_after_a_crash();
    core.apply(vec![Intent::AddPage]);
    core.write_autosave();
    core.finish_writes();
    let mut intents = Vec::new();
    core.leave_unsaved(PendingAction::Open(file.clone()), &mut intents);
    core.apply(intents);
    frames(&mut core, true, "the session", |c| c.opening.is_none());
    assert_eq!(offered(&core), std::slice::from_ref(&auto));
    loaded(&mut core);
    frame(&mut core, true);
    core.finish_writes();
    assert_eq!(crate::autosave::left_behind(&file).files, [auto]);
}

#[test]
fn a_file_on_its_way_in_is_asked_about_before_an_autosave_is_restored() {
    // Being copied, or being looked at.
    for copied in [true, false] {
        let (mut core, dir, ..) = opened_after_a_crash();
        let sound = dir.path().join("outside.wav");
        let hold = core.cleanup.gate.clone();
        hold.store(true, Relaxed);
        let (go, wait) = channel();
        if copied {
            core.assign_into_session(0, 1, 1, vec![sound]);
        } else {
            core.prepare_gate = Some((wait, channel().0));
            core.apply(vec![Intent::AssignFiles(0, 1, 1, vec![sound])]);
        }
        recover_first(&mut core, true);
        assert!(core.prompts.confirm_discard.is_some(), "{copied}: the file was lost");
        hold.store(false, Relaxed);
        drop(go);
    }
}

#[test]
fn a_file_converted_as_the_session_opened_is_no_change_of_the_persons() {
    let (mut core, dir, ..) = opened_after_a_crash();
    let edits = core.lock().edit_count();
    let asset = core.asset_files()[0].0;
    let made = dir.path().join("Show").join("Audio").join("made.wav");
    std::fs::write(&made, silence()).unwrap();
    let done = bubble_control::Conversion {
        asset,
        file: made,
        from_rate: 44_100,
        to_rate: 48_000,
    };
    let of = now(&core);
    core.apply(vec![Intent::Converted(vec![done], of)]);
    frames(&mut core, true, "the change", idle);
    assert_ne!(core.lock().edit_count(), edits);
    assert!(!core.lock().changed_by_hand());
    recover_first(&mut core, true);
    assert_eq!(name(&core), "Unsaved");
}

#[test]
fn dropped_files_follow_their_page_and_tile() {
    // Moved while they wait in line, or while they are copied.
    for waiting in [true, false] {
        for change in ["page moved", "page gone", "tile moved", "tile taken"] {
            let (mut core, _dir, [one, two, three], hold) = to_drop();
            core.lock().add_page("Two", 4, 4);
            // A cart of its own on the second page, to be replaced.
            assert!(core.lock().assign_files(1, 1, 1, std::slice::from_ref(&three)).iter().all(Result::is_ok));
            if waiting {
                core.assign_into_session(0, 0, 0, vec![one]);
            }
            let at = if change == "tile moved" { (1, 1, 1) } else { (1, 0, 0) };
            core.assign_into_session(at.0, at.1, at.2, vec![two]);
            let second = core.lock().project().pages[1].id;
            match change {
                "page moved" => core.lock().move_page(1, 0),
                "page gone" => core.lock().remove_page(1).unwrap(),
                "tile moved" => core.lock().move_cell((1, 1, 1), (1, 2, 2)),
                _ => {
                    let done = core.lock().assign_files(1, 0, 0, &[three]);
                    assert!(done.iter().all(Result::is_ok));
                }
            }
            hold.store(false, Relaxed);
            frames(&mut core, true, change, idle);
            let what = format!("{change}, waiting: {waiting}");
            let page = core.lock().project().pages.iter().position(|p| p.id == second);
            let on = |r, c| page.map_or(String::new(), |p| on_page(&core, p, r, c));
            let said = core.alerts().any(|a| a.text == NOT_ADDED);
            assert_eq!(said, change == "page gone", "{what}");
            match change {
                "page moved" => assert_eq!((page, on(0, 0)), (Some(0), "two".into()), "{what}"),
                "tile moved" => {
                    assert_eq!((on(2, 2), on(1, 1)), ("two".into(), String::new()), "{what}");
                }
                "tile taken" => {
                    assert_eq!((on(0, 0), on(0, 1)), ("three".into(), "two".into()), "{what}");
                }
                _ => assert!(core.asset_files().iter().all(|(_, p)| !p.ends_with("two.wav"))),
            }
            assert!(core.prompts.error.is_none(), "{what}: {:?}", core.prompts.error);
        }
    }
}

#[test]
fn dropped_files_go_elsewhere_on_a_page_made_smaller_and_are_said_on_a_full_one() {
    for full in [false, true] {
        let (mut core, _dir, [one, two, three], hold) = to_drop();
        core.lock().add_page("Two", 2, 2);
        core.assign_into_session(0, 0, 0, vec![one]);
        core.assign_into_session(1, 1, 1, vec![two]);
        core.lock().resize_page(1, 1, 1).unwrap();
        if full {
            assert!(core.lock().assign_files(1, 0, 0, &[three]).iter().all(Result::is_ok));
        }
        hold.store(false, Relaxed);
        frames(&mut core, true, "both", idle);
        assert_eq!(on_page(&core, 1, 0, 0), if full { "three" } else { "two" });
        assert_eq!(core.prompts.error.as_deref(), full.then_some("This page is full."));
    }
}

#[test]
fn a_page_moved_in_line_before_a_copy_ends_is_followed() {
    let (mut core, _dir, [one, two, _], hold) = to_drop();
    core.lock().add_page("Two", 4, 4);
    let second = core.lock().project().pages[1].id;
    core.assign_into_session(1, 0, 0, vec![two]);
    // A slow check, and behind it the page's move.
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    core.apply(vec![Intent::AssignFiles(0, 3, 3, vec![one]), Intent::MovePage(1, 0)]);
    assert_eq!(core.waiting.len(), 1);
    hold.store(false, Relaxed);
    frames(&mut core, true, "the copy", |c| {
        c.job.as_ref().is_none_or(|j| j.control.progress().0 == 1)
    });
    for _ in 0..50 {
        frame(&mut core, true);
        std::thread::sleep(Duration::from_millis(2));
    }
    go.send(()).unwrap();
    frames(&mut core, true, "both", idle);
    assert_eq!(core.lock().project().pages[0].id, second);
    assert_eq!(on_page(&core, 0, 0, 0), "two");
}

fn not_added_is_said(core: &Core) -> bool {
    core.alerts().any(|a| a.text == NOT_ADDED)
}

#[test]
fn a_file_that_waits_for_a_save_comes_in_though_another_could_not_be_copied() {
    let (mut core, dir, b) = untitled_with_a_tile();
    core.assign_into_session(0, 1, 1, vec![b]);
    let hold = core.cleanup.gate.clone();
    hold.store(true, Relaxed);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the copy", |c| c.job.is_some());
    // As it ends when a file cannot be read.
    let (tx, rx) = channel();
    tx.send(JobResult::SavedAs(kept(dir.path()), vec![], vec!["a.wav: no".into()])).unwrap();
    core.job.as_mut().unwrap().rx = rx;
    hold.store(false, Relaxed);
    frames(&mut core, true, "the save", |c| c.lock().path().is_some());
    frames(&mut core, true, "the end of it", |c| idle(c) && c.saves.is_empty() && c.after_save.is_none());
    assert!(core.prompts.error.is_some(), "the other one is not said");
    assert_eq!(on_tile(&core, 1, 1), "b");
}

#[test]
fn a_file_that_waits_for_a_save_that_fails_is_said() {
    let (mut core, dir, b) = untitled_with_a_tile();
    core.assign_into_session(0, 1, 1, vec![b]);
    let go = hold_saves(&core);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the save", |c| !c.saves.is_empty());
    let folder = dir.path().join("Kept");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, b"in the way").unwrap();
    go.send(()).unwrap();
    all_written(&mut core);
    assert!(core.after_save.is_none() && core.prompts.error.is_some());
    assert!(not_added_is_said(&core));
}

#[test]
fn a_file_for_a_new_session_is_said_when_the_one_before_is_edited_meanwhile() {
    let (mut core, dir) = core();
    let b = dir.path().join("b.wav");
    std::fs::write(&b, silence()).unwrap();
    core.assign_into_session(0, 1, 1, vec![b]);
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    let intents = create_there(&mut core, dir.path());
    core.apply(intents);
    core.lock().add_page("Two", 4, 4);
    go.send(()).unwrap();
    frames(&mut core, true, "the question", |c| c.prompts.confirm_discard.is_some());
    assert!(not_added_is_said(&core));
}

#[test]
fn quitting_with_save_brings_in_a_file_that_waited_for_the_save_first() {
    // Asked while the panel is up, or while the session is being written.
    for writing in [false, true] {
        let (mut core, dir, b) = untitled_with_a_tile();
        core.assign_into_session(0, 1, 1, vec![b]);
        let go = hold_saves(&core);
        let mut intents = Vec::new();
        if writing {
            save_there(&mut core, dir.path());
            frames(&mut core, true, "the save", |c| !c.saves.is_empty());
        }
        let snap = core.snapshot();
        core.save_first(AfterSave::Quit, &snap, &mut intents);
        core.apply(intents);
        if !writing {
            save_there(&mut core, dir.path());
        }
        go.send(()).unwrap();
        frames(&mut core, true, "the quit", |c| c.quit_after_save);
        let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
        assert_eq!(saved.carts().count(), 2, "{writing}: quit without the file");
        assert!(!core.lock().is_dirty());
    }
}

#[test]
fn a_copy_given_up_with_its_session_is_not_asked_about_twice() {
    let ways = [("restore", "Version 5"), ("new", "Fresh")];
    // A file being copied, or an import being added.
    for (way, comes, import) in ways.iter().flat_map(|(w, c)| [(*w, *c, false), (*w, *c, true)]) {
        let (mut core, dir, [one, ..], hold) = to_drop();
        let backups = session_with_backups(&mut core, dir.path());
        if import {
            core.start_job("Importing a.dta…".into(), |ctl| {
                ctl.step();
                JobResult::Merged(Box::new(Controller::new_project("Added")))
            });
        } else {
            core.assign_into_session(0, 0, 0, vec![one]);
        }
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(action(way, dir.path(), &backups), &snap, &mut intents);
        let asked = core.prompts.confirm_discard.take().expect("the save question");
        let (go, wait) = channel();
        core.prepare_gate = Some((wait, channel().0));
        core.leave_unsaved(asked, &mut intents);
        if way == "new" {
            intents = create_there(&mut core, dir.path());
        }
        core.apply(intents);
        assert!(core.is_preparing());
        // It is copied while the next session is read.
        hold.store(false, Relaxed);
        frames(&mut core, true, "the copy", |c| {
            c.job.as_ref().is_none_or(|j| j.control.progress().0 == 1)
        });
        for _ in 0..50 {
            frame(&mut core, true);
            std::thread::sleep(Duration::from_millis(2));
        }
        go.send(()).unwrap();
        frames(&mut core, true, comes, |c| {
            assert!(c.prompts.confirm_discard.is_none(), "{way}: asked twice");
            name(c) == comes
        });
    }
}

#[test]
fn a_copy_comes_in_when_the_next_session_does_not() {
    let (mut core, dir, [one, ..], hold) = to_drop();
    core.assign_into_session(0, 0, 0, vec![one]);
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(PendingAction::New, &snap, &mut intents);
    let asked = core.prompts.confirm_discard.take().unwrap();
    core.leave_unsaved(asked, &mut intents);
    // A file is where its folder should be.
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    let intents = create_there(&mut core, &file);
    core.apply(intents);
    hold.store(false, Relaxed);
    frames(&mut core, true, "the file", |c| on_tile(c, 0, 0) == "one");
    assert!(core.prompts.new_session.is_some());
}

#[test]
fn an_edit_after_an_autosave_was_discarded_is_offered_after_a_crash() {
    let (mut core, _dir, file, auto) = opened_after_a_crash();
    recover_first(&mut core, false);
    core.finish_writes();
    assert!(!auto.exists());
    core.apply(vec![Intent::AddPage]);
    crate::crash::autosave_now(&core.ctrl, core.session_id);
    let (mut next, _dir2) = self::core();
    own_session_id(&mut next);
    open_again(&mut next, &file);
    let found = offered(&next);
    assert_eq!(found.len(), 1, "the edit is not offered");
    assert_eq!(pages(&found[0]), 2);
}

/// A folder that lets files be made and read, but not listed.
#[cfg(unix)]
#[test]
fn an_autosave_in_a_folder_that_cannot_be_listed_is_offered_and_not_written_over() {
    use std::os::unix::fs::PermissionsExt;
    let (_core, _dir, file, auto) = opened_after_a_crash();
    let folder = file.parent().unwrap();
    let rights = |mode| std::fs::set_permissions(folder, PermissionsExt::from_mode(mode)).unwrap();
    rights(0o300);
    let listed = std::fs::read_dir(folder).is_ok();
    let (mut next, _dir2) = self::core();
    own_session_id(&mut next);
    next.start_open(file.clone(), false);
    frames(&mut next, true, "the session", |c| c.opening.is_none());
    let found = offered(&next);
    next.apply(vec![Intent::AddPage]);
    next.write_autosave();
    next.finish_writes();
    let kept = loads(&auto);
    rights(0o700);
    assert!(!listed, "the folder can be listed: nothing was tested");
    assert_eq!(found, [auto]);
    assert_eq!(kept, "Unsaved");
}

#[test]
fn the_question_about_unsaved_work_waits_for_its_time_but_not_for_long() {
    let (mut core, _dir) = core();
    let (_go, times) = std::sync::mpsc::channel();
    core.prompts.looking_at_times = Some((Instant::now(), times));
    core.poll_recover_times();
    assert!(!core.recover_ready());
    let until = Instant::now() + Duration::from_secs(20);
    while !core.recover_ready() {
        assert!(Instant::now() < until, "a disk that hangs holds up the question");
        std::thread::sleep(Duration::from_millis(10));
        core.poll_recover_times();
    }
    assert_eq!(core.recover_time(), None);
}

#[test]
fn an_edit_that_waits_is_made_on_the_page_it_was_for() {
    use bubble_control::ReassignScope;
    let edits = [
        "paste", "control", "clear", "delete", "paste page", "clear cell", "move cell", "move tiles",
        "move page", "files",
    ];
    for edit in edits {
        for (before, place) in [("deletion", Some(0)), ("move", Some(2)), ("its deletion", None)] {
            let what = format!("{edit}, {before}");
            let (mut core, dir) = core();
            // Pages One, Two and Three, each with a tile of its name on the second cell.
            core.lock().add_page("Two", 4, 6);
            core.lock().add_page("Three", 4, 6);
            core.lock().rename_page(0, "One");
            core.lock().save_as(&dir.path().join("Show.bubble")).unwrap();
            let file = dir.path().join("a.wav");
            std::fs::write(&file, silence()).unwrap();
            for page in 0..3 {
                assert!(core.lock().assign_files(page, 0, 1, std::slice::from_ref(&file))[0].is_ok());
            }
            let start = now(&core);
            let ids = [0, 1, 2].map(|p| start.pages[p].id);
            let tile = start.pages[1].cells[0].cart.id;
            let clip = core.lock().copy_cart(tile).unwrap();
            let page = core.lock().copy_page(2).unwrap();
            // While a file is looked at, page Two is edited where it is shown.
            let (go, wait) = channel();
            core.prepare_gate = Some((wait, channel().0));
            core.apply(vec![Intent::Retarget(Vec::new(), start.clone())]);
            core.apply(vec![match before {
                "deletion" => Intent::RemovePage(0),
                "move" => Intent::MovePage(1, 2),
                _ => Intent::RemovePage(1),
            }]);
            core.apply(vec![match edit {
                "paste" => Intent::Paste(1, 0, 0, clip),
                "control" => Intent::CreateControl(1, 0, 0, bubble_project::Control::StopAll, None),
                "clear" => Intent::ClearPage(1),
                "delete" => Intent::RemovePage(1),
                "paste page" => Intent::PastePage(1, page),
                "clear cell" => Intent::ClearCell(1, 0, 1),
                "move cell" => Intent::MoveCell((1, 0, 1), (1, 0, 0)),
                "move tiles" => {
                    Intent::ReassignOutputs(None, "B".into(), ReassignScope::Page(1))
                }
                "move page" => Intent::MovePage(1, 2),
                _ => Intent::AssignFiles(1, 0, 0, vec![file]),
            }]);
            assert_eq!(*now(&core), *start, "{what}: nothing waited");
            go.send(()).unwrap();
            frames(&mut core, true, &what, |c| !c.has_unapplied_work());
            let p = now(&core);
            // The other pages are as they were.
            for (id, was) in [(ids[0], 0), (ids[2], 2)] {
                match p.pages.iter().find(|p| p.id == id) {
                    Some(page) => assert!(*page == start.pages[was], "{what}: another page changed"),
                    None => assert!(was == 0 && before == "deletion", "{what}: another page went"),
                }
            }
            let mine = p.pages.iter().position(|p| p.id == ids[1]);
            let page = mine.map(|p2| &p.pages[p2]);
            let has = |col| page.unwrap().cell(0, col).is_some();
            match (place, edit) {
                (None, _) => assert_eq!(p.pages.len(), 2, "{what}"),
                (_, "delete") => assert!(page.is_none(), "{what}"),
                // To the end, which is where the first move took it already.
                (_, "move page") => assert_eq!(mine, Some(p.pages.len() - 1), "{what}"),
                (Some(place), _) => {
                    assert_eq!(mine, Some(place), "{what}");
                    let tiles = match edit {
                        "paste" | "control" | "files" => (true, true),
                        "clear" | "clear cell" => (false, false),
                        "move cell" => (true, false),
                        _ => (false, true),
                    };
                    assert_eq!((has(0), has(1)), tiles, "{what}");
                    let output = page.unwrap().cells.last().map(|c| c.cart.output.as_str());
                    assert_eq!(output == Some("B"), edit == "move tiles", "{what}");
                }
            }
            let said = core.alerts().any(|a| a.text == NOT_ADDED);
            assert_eq!(said, place.is_none() && edit == "files", "{what}");
            assert!(core.prompts.error.is_none(), "{what}");
        }
    }
}

#[test]
fn files_chosen_in_a_panel_go_to_the_page_it_was_opened_for() {
    for (change, place) in
        [("nothing", Some(1)), ("deletion", Some(0)), ("its deletion", None), ("another session", None)]
    {
        let (mut core, dir) = core();
        core.lock().add_page("Two", 4, 6);
        core.lock().add_page("Three", 4, 6);
        core.lock().save_as(&dir.path().join("Show.bubble")).unwrap();
        let start = now(&core);
        let file = dir.path().join("Sting.wav");
        std::fs::write(&file, silence()).unwrap();
        core.ask_for_files(1, 0, 3, true);
        match change {
            "deletion" => core.apply(vec![Intent::RemovePage(0)]),
            "its deletion" => core.apply(vec![Intent::RemovePage(1)]),
            // A copy of this one, with the same pages.
            "another session" => {
                let copy = Project::clone(&start);
                let path = core.lock().path().map(Path::to_path_buf);
                core.lock().replace_project(copy, path);
            }
            _ => {}
        }
        core.files.answer(vec![file]);
        frame(&mut core, true);
        frames(&mut core, true, change, idle);
        let p = now(&core);
        let with: Vec<_> = (0..p.pages.len()).filter(|i| !p.pages[*i].cells.is_empty()).collect();
        assert_eq!(with, Vec::from_iter(place), "{change}");
        if let Some(place) = place {
            assert_eq!(p.pages[place].id, start.pages[1].id, "{change}");
            assert!(p.pages[place].cell(0, 3).is_some(), "{change}");
        }
        assert_eq!(core.alerts().any(|a| a.text == NOT_ADDED), place.is_none(), "{change}");
    }
}

#[test]
fn an_edit_for_a_row_that_went_meanwhile_leaves_a_session_that_can_be_saved() {
    for edit in ["move", "files", "paste", "control", "undo and redo", "move, row after"] {
        let (mut core, dir) = core();
        let show = dir.path().join("Show.bubble");
        core.lock().save_as(&show).unwrap();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, silence()).unwrap();
        assert!(core.lock().assign_files(0, 0, 0, std::slice::from_ref(&file))[0].is_ok());
        let start = now(&core);
        let (page, tile) = (&start.pages[0], start.pages[0].cells[0].cart.id);
        let clip = core.lock().copy_cart(tile).unwrap();
        // While a file is looked at, the last row goes, and is still shown.
        let last = page.rows - 1;
        let row_goes = Intent::ResizePage(page.id, Some(last), None);
        let (go, wait) = channel();
        core.prepare_gate = Some((wait, channel().0));
        core.apply(vec![Intent::Retarget(Vec::new(), start.clone())]);
        let to_last = Intent::MoveCell((0, 0, 0), (0, last, 1));
        core.apply(match edit {
            "move" => vec![row_goes, to_last],
            "files" => vec![row_goes, Intent::AssignFiles(0, last, 1, vec![file.clone(), file])],
            "paste" => vec![row_goes, Intent::Paste(0, last, 1, clip)],
            "control" => {
                let stop = bubble_project::Control::StopAll;
                vec![row_goes, Intent::CreateControl(0, last, 1, stop, None)]
            }
            "undo and redo" => vec![to_last, Intent::Undo, row_goes, Intent::Redo],
            _ => vec![to_last, row_goes],
        });
        assert_eq!(*now(&core), *start, "{edit}: nothing waited");
        go.send(()).unwrap();
        frames(&mut core, true, edit, |c| !c.has_unapplied_work());
        let p = now(&core);
        let page = &p.pages[0];
        let outside = page.cells.iter().any(|c| c.row >= page.rows || c.col >= page.cols);
        assert!(!outside, "{edit}: a tile outside the grid");
        // The row stays only where a tile was on it first; else the tile stays where it was.
        let after = edit == "move, row after";
        assert_eq!(page.rows, if after { last + 1 } else { last }, "{edit}");
        let at = if after { (0, last, 1) } else { (0, 0, 0) };
        assert_eq!(p.cart_position(tile), Some(at), "{edit}");
        // Files go to free tiles of the page, as those copied meanwhile do.
        assert_eq!(page.cells.len(), if edit == "files" { 3 } else { 1 }, "{edit}");
        let saved = core.lock().save();
        assert!(saved.is_ok(), "{edit}: not saved: {:?}", saved.err());
        assert_eq!(bubble_project::io::load(&show).unwrap().pages, p.pages, "{edit}");
    }
}

/// Pages One, Two and Three, with X on the first tile of One and Y on the second.
fn x_and_y() -> (Core, tempfile::TempDir, PathBuf, [Uuid; 2]) {
    let (core, dir) = core();
    core.lock().add_page("Two", 4, 6);
    core.lock().add_page("Three", 4, 6);
    core.lock().save_as(&dir.path().join("Show.bubble")).unwrap();
    let file = dir.path().join("a.wav");
    std::fs::write(&file, silence()).unwrap();
    let ids = [0, 1].map(|col| core.lock().assign_file(0, 0, col, &file).unwrap());
    (core, dir, file, ids)
}

/// Applies `edits` one by one, as the user makes them, while a file is looked at, and then
/// lets it all go ahead.
fn while_waiting(core: &mut Core, what: &str, edits: Vec<Intent>) {
    let start = now(core);
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    core.apply(vec![Intent::Retarget(Vec::new(), start.clone())]);
    for edit in edits {
        core.apply(vec![edit]);
    }
    assert_eq!(*now(core), *start, "{what}: nothing waited");
    go.send(()).unwrap();
    frames(core, true, what, |c| !c.has_unapplied_work());
}

#[test]
fn an_edit_of_a_tile_that_waits_is_made_on_that_tile() {
    // Where X and Y end, X's edit coming after `before`, on the place it is shown in.
    let (one, two) = ((0, 0, 0), (0, 0, 1));
    let far = (0, 2, 2);
    let swap = || vec![Intent::MoveCell(one, two)];
    let undone = |again: bool| {
        let mut edits = swap();
        edits.push(Intent::Undo);
        edits.extend(again.then_some(Intent::Redo));
        edits
    };
    let page_two = (1, 1, 1);
    let cases = [
        ("delete, swapped", "delete", swap(), None, Some(one)),
        ("delete, on another page", "delete", vec![Intent::MoveCell(one, page_two)], None, Some(two)),
        ("delete, deleted", "delete", vec![Intent::ClearCell(0, 0, 0), Intent::MoveCell(two, one)], None, Some(one)),
        // The swap undone, and undone and done again.
        ("delete, undo", "delete", undone(false), None, Some(two)),
        ("delete, redo", "delete", undone(true), None, Some(one)),
        ("move, swapped", "move", swap(), Some(far), Some(one)),
        ("move, on another page", "move", vec![Intent::MoveCell(one, page_two)], Some(far), Some(two)),
        ("move, deleted", "move", vec![Intent::ClearCell(0, 0, 0), Intent::MoveCell(two, one)], None, Some(one)),
        ("move, undo", "move", undone(false), Some(far), Some(two)),
        ("move, redo", "move", undone(true), Some(far), Some(one)),
        // The same drag made twice, as nothing was seen to move, is one.
        ("move, the same again", "again", swap(), Some(two), Some(one)),
    ];
    for (what, edit, mut edits, x_at, y_at) in cases {
        let (mut core, _dir, _file, [x, y]) = x_and_y();
        edits.push(match edit {
            "delete" => Intent::ClearCell(0, 0, 0),
            "move" => Intent::MoveCell(one, far),
            _ => Intent::MoveCell(one, two),
        });
        while_waiting(&mut core, what, edits);
        let p = now(&core);
        assert_eq!((p.cart_position(x), p.cart_position(y)), (x_at, y_at), "{what}");
        assert!(core.prompts.error.is_none(), "{what}");
        assert_eq!(core.alerts().count(), 0, "{what}");
    }
}

#[test]
fn a_tile_moved_between_two_pages_stays_when_the_other_page_went() {
    // From page One to page Two, one of them deleted before it in line.
    for (gone, left) in [(1, Some((0, 0, 0))), (0, None)] {
        let what = format!("page {gone} gone");
        let (mut core, _dir, _file, [x, y]) = x_and_y();
        let to_two = || Intent::MoveCell((0, 0, 0), (1, 1, 1));
        while_waiting(&mut core, &what, vec![Intent::RemovePage(gone), to_two()]);
        let p = now(&core);
        assert_eq!(p.pages.len(), 2, "{what}");
        assert_eq!(p.cart_position(x), left, "{what}");
        assert_eq!(p.cart_position(y), left.map(|_| (0, 0, 1)), "{what}");
        // The page back again before the move: it is made.
        let (mut core, _dir, _file, [x, _]) = x_and_y();
        while_waiting(&mut core, &what, vec![Intent::RemovePage(gone), Intent::Undo, to_two()]);
        assert_eq!(now(&core).cart_position(x), Some((1, 1, 1)), "{what}, undone");
    }
}

#[test]
fn a_file_chosen_to_replace_a_tiles_goes_to_that_tile() {
    for (change, place) in [("swapped", Some((0, 0, 1))), ("deleted", None), ("other session", None)] {
        let (mut core, dir, _file, [x, y]) = x_and_y();
        let of = |core: &Core, id| now(core).cart(id).and_then(|c| c.asset);
        let before = of(&core, y);
        core.ask_for_files(0, 0, 0, false);
        match change {
            "swapped" => core.apply(vec![Intent::MoveCell((0, 0, 0), (0, 0, 1))]),
            // Another tile is in its place.
            "deleted" => {
                core.apply(vec![Intent::ClearCell(0, 0, 0), Intent::MoveCell((0, 0, 1), (0, 0, 0))])
            }
            _ => {
                let copy = Project::clone(&now(&core));
                let path = core.lock().path().map(Path::to_path_buf);
                core.lock().replace_project(copy, path);
            }
        }
        let file = dir.path().join("Sting.wav");
        std::fs::write(&file, silence()).unwrap();
        core.files.answer(vec![file]);
        frame(&mut core, true);
        frames(&mut core, true, change, idle);
        assert_eq!(of(&core, y), before, "{change}: the other tile has the file");
        if place.is_some() {
            assert_eq!(now(&core).cart_position(x), place, "{change}");
            assert_ne!(of(&core, x), before, "{change}");
        }
        assert_eq!(core.alerts().any(|a| a.text == NOT_ADDED), place.is_none(), "{change}");
    }
}

#[test]
fn files_chosen_for_an_empty_tile_leave_one_that_came_there_alone() {
    // On page One: X, Y and four empty tiles in the first row.
    for (change, at) in [("nothing", Some((0, 2))), ("a tile came", Some((0, 3))), ("page full", None)] {
        let (mut core, dir, _file, [x, _]) = x_and_y();
        let before = now(&core).cart(x).unwrap().clone();
        core.ask_for_files(0, 0, 2, true);
        if change != "nothing" {
            core.apply(vec![Intent::MoveCell((0, 0, 0), (0, 0, 2))]);
        }
        if change == "page full" {
            let page = now(&core).pages[0].id;
            core.apply(vec![Intent::MoveCell((0, 0, 1), (0, 0, 0))]);
            core.apply(vec![Intent::MoveCell((0, 0, 2), (0, 0, 1))]);
            core.apply(vec![Intent::ResizePage(page, Some(1), Some(2))]);
            assert_eq!(now(&core).pages[0].cols, 2);
        }
        let file = dir.path().join("Sting.wav");
        std::fs::write(&file, silence()).unwrap();
        core.files.answer(vec![file]);
        frame(&mut core, true);
        frames(&mut core, true, change, idle);
        assert!(now(&core).cart(x).is_some_and(|c| *c == before), "{change}: its file was replaced");
        let new = |r, c| on_tile(&core, r, c).starts_with("Sting");
        let found = (0..4).flat_map(|r| (0..6).map(move |c| (r, c))).find(|(r, c)| new(*r, *c));
        assert_eq!(found, at, "{change}");
        let full = core.prompts.error.as_deref() == Some("This page is full.");
        assert_eq!(full, at.is_none(), "{change}");
    }
}

#[test]
fn files_for_a_tile_that_is_not_there_are_said_not_to_be_added() {
    for (page, row) in [(0, 4), (3, 0), (0, 0)] {
        let (mut core, _dir, file, _) = x_and_y();
        let before = now(&core);
        core.apply(vec![Intent::AssignFiles(page, row, 5, vec![file])]);
        frames(&mut core, true, "the files", idle);
        let there = (page, row) == (0, 0);
        assert_eq!(*now(&core) == *before, !there, "page {page}, row {row}");
        let said = core.alerts().any(|a| a.text == NOT_ADDED);
        assert_eq!(said, !there, "page {page}, row {row}");
    }
}

#[test]
fn files_that_wait_go_to_their_tile_or_to_a_free_one() {
    let (one, two, page_two) = ((0, 0, 0), (0, 0, 1), (1, 1, 1));
    let free = (0, 0, 2);
    let cases = [
        // For X, on the first tile when they were given.
        ("swapped", vec![Intent::MoveCell(one, two)], one, two),
        ("on another page", vec![Intent::MoveCell(one, page_two)], one, page_two),
        ("deleted", vec![Intent::ClearCell(0, 0, 0)], one, one),
        ("another took its cell", vec![Intent::ClearCell(0, 0, 0), Intent::MoveCell(two, one)], one, two),
        // For an empty one.
        ("still empty", vec![Intent::MoveCell(one, page_two)], free, free),
        ("another took it", vec![Intent::MoveCell(one, free)], free, (0, 0, 3)),
    ];
    for (what, mut edits, given, at) in cases {
        let (mut core, dir, _file, [x, y]) = x_and_y();
        let before = [x, y].map(|id| now(&core).cart(id).unwrap().clone());
        let new = dir.path().join("Sting.wav");
        std::fs::write(&new, silence()).unwrap();
        edits.push(Intent::AssignFiles(given.0, given.1, given.2, vec![new]));
        while_waiting(&mut core, what, edits);
        let (page, row, col) = at;
        assert!(on_page(&core, page, row, col).starts_with("Sting"), "{what}");
        let p = now(&core);
        // Nobody else's file was replaced.
        for was in before {
            let mine = p.cart_position(was.id) == Some(at);
            assert!(mine || p.cart(was.id).is_none_or(|c| *c == was), "{what}");
        }
        assert_eq!(p.cart_position(x) == Some(at), ["swapped", "on another page"].contains(&what), "{what}");
        assert_ne!(p.cart_position(y), Some(at), "{what}");
        assert_eq!(core.alerts().count(), 0, "{what}");
    }
}
