//! Cancel in Tile setup, and what is still on its way to its tile.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::channel;

use super::leaving::*;
use super::*;

/// A session on disk with "Old" on the first tile, and "New" and "Other" beside it, not in
/// it yet. Returns the tile and those two.
fn session(core: &mut Core, at: &Path) -> (Uuid, PathBuf, PathBuf) {
    let file = bubble_project::session::create_session_folder(at, "Show").unwrap();
    bubble_project::io::save(&mut Controller::new_project("Show"), &file).unwrap();
    core.lock().open(&file).unwrap();
    let [old, new, other] = ["Old", "New", "Other"].map(|n| at.join(format!("{n}.wav")));
    for (f, frames) in [(&old, 480), (&new, 960), (&other, 1440)] {
        std::fs::write(f, crate::testutil::wav_bytes_channels(frames, 48_000, 2)).unwrap();
    }
    core.assign_into_session(0, 0, 0, vec![old]);
    frames(core, true, "the tile", idle);
    let id = core.lock().project().pages[0].cells[0].cart.id;
    (id, new, other)
}

/// Cancel, as the window does it.
fn cancel(core: &mut Core) {
    let s = core.tile_setup.take().expect("Tile setup is not open");
    let after = core.cancel_tile_setup(&s);
    core.apply(after.into_iter().collect());
}

#[test]
fn cancel_takes_a_replaced_file_back_with_the_undo_history_full() {
    let (mut core, dir) = core();
    let (id, new, _) = session(&mut core, dir.path());
    for i in 0..60 {
        core.lock().rename_page(0, &format!("Page {i}"));
        core.lock().edit_settings(|s| s.default_fade_out_ms = i + 1);
    }
    let full = core.lock().undo_len();
    assert_eq!(full, 100);
    core.tile_setup_opened(id);
    core.assign_into_session(0, 0, 0, vec![new]);
    frames(&mut core, true, "the file", idle);
    assert_eq!(on_tile(&core, 0, 0), "New");
    cancel(&mut core);
    assert_eq!(on_tile(&core, 0, 0), "Old");
    // As if it had not been: nothing to undo of it, and all else is as it was.
    assert_eq!(core.lock().undo_len(), full - 1);
    assert_eq!(core.lock().project().pages[0].name, "Page 59");
    assert_eq!(core.lock().project().settings.default_fade_out_ms, 60);
}

#[test]
fn cancel_leaves_alone_what_else_came_in_while_tile_setup_was_open() {
    let (mut core, dir) = core();
    let (id, new, other) = session(&mut core, dir.path());
    // Dropped before Tile setup was opened, and copied by the time it closes.
    let hold = core.cleanup.gate.clone();
    hold.store(true, Relaxed);
    core.assign_into_session(0, 1, 1, vec![other]);
    core.tile_setup_opened(id);
    // (Two edits of a kind within a second are one undo step.)
    core.lock().rename_page(0, "Mine");
    hold.store(false, Relaxed);
    frames(&mut core, true, "the dropped file", idle);
    core.lock().edit_settings(|s| s.default_fade_out_ms = 77);
    core.assign_into_session(0, 0, 0, vec![new]);
    frames(&mut core, true, "the file", idle);
    assert_eq!(on_tile(&core, 0, 0), "New");
    cancel(&mut core);
    assert_eq!(on_tile(&core, 0, 0), "Old");
    assert_eq!(on_tile(&core, 1, 1), "Other", "a dropped file was taken away");
    let asset = core.lock().project().cart(id).unwrap().asset.unwrap();
    assert!(core.lock().project().asset(asset).is_some());
}

#[test]
fn a_file_still_on_its_way_from_tile_setup_does_not_come_after_cancel() {
    for by in ["cancel", "another session"] {
        for way in ["copied", "just copied", "in line", "looked at"] {
            let what = format!("{by}, {way}");
            let (mut core, dir) = core();
            let (id, new, other) = session(&mut core, dir.path());
            let hold = core.cleanup.gate.clone();
            hold.store(way != "looked at" && way != "just copied", Relaxed);
            if way == "in line" {
                core.assign_into_session(0, 1, 1, vec![other]);
            }
            core.tile_setup_opened(id);
            let (go, wait) = channel();
            core.prepare_gate = Some((wait, channel().0));
            core.assign_into_session(0, 0, 0, vec![new]);
            match way {
                "looked at" => frames(&mut core, true, &what, |c| c.is_preparing()),
                "just copied" => {
                    let until = Instant::now() + Duration::from_secs(20);
                    while core.job.as_ref().unwrap().control.progress().0 == 0 {
                        assert!(Instant::now() < until, "{what}: never copied");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                _ => {}
            }
            if by == "cancel" {
                cancel(&mut core);
            } else {
                start_loading_another(&mut core, dir.path());
                core.cancel_load();
                assert!(core.tile_setup.is_none());
            }
            hold.store(false, Relaxed);
            go.send(()).unwrap();
            frames(&mut core, true, &what, idle);
            assert_eq!(on_tile(&core, 0, 0), "Old", "{what}");
            // Files dropped on the wall before are none of its business.
            let there = core.lock().project().pages[0].cell(1, 1).is_some();
            assert_eq!(there, way == "in line", "{what}");
            // Nor is it copied for nothing.
            let copy = dir.path().join("Show").join("Audio").join("New.wav");
            assert!(way != "in line" || !copy.exists(), "{what}: copied");
            assert!(core.prompts.error.is_none(), "{what}: {:?}", core.prompts.error);
            assert!(core.prompts.held.is_none(), "{what}: {:?}", core.prompts.held);
        }
    }
}

#[test]
fn a_file_still_on_its_way_from_tile_setup_comes_after_ok() {
    let (mut core, dir) = core();
    let (id, new, other) = session(&mut core, dir.path());
    let hold = core.cleanup.gate.clone();
    hold.store(true, Relaxed);
    core.tile_setup_opened(id);
    core.assign_into_session(0, 0, 0, vec![new]);
    core.tile_setup = None;
    // Opened again on the same tile and cancelled: the first one's still comes.
    core.tile_setup_opened(id);
    core.assign_into_session(0, 0, 0, vec![other]);
    cancel(&mut core);
    hold.store(false, Relaxed);
    frames(&mut core, true, "the file", idle);
    assert_eq!(on_tile(&core, 0, 0), "New");
}

#[test]
fn cancel_leaves_a_file_that_was_chosen_before_tile_setup_opened() {
    for again in [false, true] {
        let (mut core, dir) = core();
        let (id, new, other) = session(&mut core, dir.path());
        let hold = core.cleanup.gate.clone();
        hold.store(true, Relaxed);
        core.tile_setup_opened(id);
        core.assign_into_session(0, 0, 0, vec![new]);
        // OK, and opened again before it is copied.
        core.tile_setup = None;
        core.tile_setup_opened(id);
        hold.store(false, Relaxed);
        frames(&mut core, true, "the file", idle);
        assert_eq!(on_tile(&core, 0, 0), "New");
        if again {
            core.assign_into_session(0, 0, 0, vec![other]);
            frames(&mut core, true, "the other file", idle);
            assert_eq!(on_tile(&core, 0, 0), "Other");
        }
        cancel(&mut core);
        assert_eq!(on_tile(&core, 0, 0), "New", "again: {again}");
    }
}

/// Replace in Tile setup, and OK with a changed draft while the file is on its way: at
/// each stage of that. `change` is what else was edited there.
fn ok_while_on_its_way(change: impl Fn(&mut Cart), then: impl Fn(&str, &Cart)) {
    let ways = ["waiting", "copied", "looked at"].map(|w| [(w, false), (w, true)]);
    for (way, shared) in ways.into_iter().flatten() {
        let (mut core, dir) = core();
        let (id, new, other) = session(&mut core, dir.path());
        if shared {
            // Another tile plays the old file: it stays in the session.
            let clip = core.lock().copy_cart(id).unwrap();
            core.lock().paste_cart(0, 2, 2, &clip).unwrap();
            assert_eq!(core.lock().project().assets.len(), 1);
        }
        core.lock().edit_cart(id, |c| {
            c.trim = Some(bubble_project::Trim { in_frames: 10, out_frames: 400 });
        });
        let hold = core.cleanup.gate.clone();
        hold.store(way != "looked at", Relaxed);
        if way == "waiting" {
            core.assign_into_session(0, 1, 1, vec![other]);
        }
        core.tile_setup_opened(id);
        let was = core.lock().project().cart(id).unwrap().clone();
        let (go, wait) = channel();
        core.prepare_gate = Some((wait, channel().0));
        core.assign_into_session(0, 0, 0, vec![new]);
        if way == "looked at" {
            frames(&mut core, true, way, |c| c.is_preparing());
        }
        let mut now = was.clone();
        change(&mut now);
        core.tile_setup = None;
        core.apply(vec![Intent::ReplaceCart(Box::new(was.clone()), Box::new(now))]);
        hold.store(false, Relaxed);
        go.send(()).unwrap();
        frames(&mut core, true, way, idle);
        let c = core.lock();
        let cart = c.project().cart(id).unwrap();
        assert_ne!(cart.asset, was.asset, "{way}: the old file is back");
        let issues = bubble_project::validate::validate(c.project());
        assert!(issues.is_empty(), "{way}: {issues:?}");
        then(way, cart);
    }
}

#[test]
fn ok_with_other_changes_keeps_the_file_that_is_still_on_its_way() {
    ok_while_on_its_way(
        |c| c.color = Some("#112233".into()),
        |way, c| {
            assert_eq!(c.color.as_deref(), Some("#112233"), "{way}");
            assert_eq!(c.label, "New", "{way}");
        },
    );
}

#[test]
fn unsaved_work_and_a_backup_naming_a_file_the_session_lost_can_be_restored() {
    for way in ["unsaved work", "a backup"] {
        let (mut core, dir) = core();
        let (id, ..) = session(&mut core, dir.path());
        let mut p = core.lock().project().clone();
        p.assets.clear();
        let kept = dir.path().join("2026-12-20 18-05-09.bubble");
        std::fs::write(&kept, bubble_project::io::to_json_string(&p)).unwrap();
        // Changed since: what is restored is not what is open.
        core.lock().clear_cell(0, 0, 0);
        if way == "a backup" {
            let chosen = crate::backups::Chosen::new(kept).unwrap();
            core.apply(vec![Intent::RestoreBackup(chosen)]);
            frames(&mut core, true, way, idle);
        } else {
            let file = core.lock().path().map(Path::to_path_buf);
            core.recover(&kept, file);
        }
        assert!(core.prompts.error.is_none(), "{way}: {:?}", core.prompts.error);
        let c = core.lock();
        assert_eq!(c.project().cart(id).map(|c| c.label.as_str()), Some("Old"), "{way}");
        assert!(bubble_project::validate::validate(c.project()).is_empty(), "{way}");
    }
}

#[test]
fn a_label_typed_in_tile_setup_stays_when_the_file_comes_after_ok() {
    ok_while_on_its_way(
        |c| c.label = "Typed".into(),
        |way, c| assert_eq!(c.label, "Typed", "{way}"),
    );
}

#[test]
fn two_edits_of_a_tile_made_while_a_file_is_checked_both_stay() {
    let (mut core, dir) = core();
    let (id, new, _) = session(&mut core, dir.path());
    // They wait in line behind the look at a file for another tile.
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    core.apply(vec![Intent::AssignFiles(0, 0, 1, vec![new])]);
    let edit = |core: &mut Core, f: fn(&mut Cart)| {
        // As the wall shows the tile: without the edits that wait.
        let was = core.snapshot().project.cart(id).unwrap().clone();
        let mut now = was.clone();
        f(&mut now);
        core.apply(vec![Intent::ReplaceCart(Box::new(was), Box::new(now))]);
    };
    edit(&mut core, |c| c.color = Some("#112233".into()));
    edit(&mut core, |c| c.gain_db = -6.0);
    assert_eq!(core.lock().project().cart(id).unwrap().gain_db, 0.0, "they did not wait");
    go.send(()).unwrap();
    frames(&mut core, true, "the edits", idle);
    let cart = core.lock().project().cart(id).unwrap().clone();
    assert_eq!((cart.color.as_deref(), cart.gain_db), (Some("#112233"), -6.0));
}

#[test]
fn a_file_chosen_after_a_label_was_typed_brings_its_own_name() {
    let (mut core, dir) = core();
    let (id, new, _) = session(&mut core, dir.path());
    let was = core.lock().project().cart(id).unwrap().clone();
    let mut now = was.clone();
    now.label = "Typed".into();
    core.apply(vec![Intent::ReplaceCart(Box::new(was), Box::new(now))]);
    core.assign_into_session(0, 0, 0, vec![new]);
    frames(&mut core, true, "the file", idle);
    assert_eq!(core.lock().project().cart(id).unwrap().label, "New");
}

#[test]
fn cancel_in_the_frame_a_file_is_copied_takes_it_back() {
    let (mut core, dir) = core();
    let (id, new, _) = session(&mut core, dir.path());
    core.tile_setup_opened(id);
    core.assign_into_session(0, 0, 0, vec![new]);
    // One frame: the copy is done, then "Keep changes?" is answered with Discard.
    let mut intents = Vec::new();
    let until = Instant::now() + Duration::from_secs(20);
    while intents.is_empty() {
        assert!(Instant::now() < until, "never copied");
        core.poll_job(&mut intents);
        std::thread::sleep(Duration::from_millis(2));
    }
    let s = core.tile_setup.take().unwrap();
    intents.extend(core.cancel_tile_setup(&s));
    core.apply(intents);
    frames(&mut core, true, "the file", idle);
    assert_eq!(on_tile(&core, 0, 0), "Old");
}
