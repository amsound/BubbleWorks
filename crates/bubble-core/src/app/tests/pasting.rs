//! Tiles and pages copied in one session and pasted into another.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::channel;

use super::leaving::*;
use super::*;

/// Audio like no other: a tenth of a second at one level.
fn sound(level: u8) -> Vec<u8> {
    let mut b = silence();
    b[44..].fill(level);
    b
}

/// A session called `name` in a folder of its own, open, with `files` (name, level) in its
/// Audio folder on the first tiles.
fn open_session(core: &mut Core, at: &Path, name: &str, files: &[(&str, u8)]) -> PathBuf {
    let file = bubble_project::session::create_session_folder(at, name).unwrap();
    bubble_project::io::save(&mut Controller::new_project(name), &file).unwrap();
    core.lock().open(&file).unwrap();
    for (i, (f, level)) in files.iter().enumerate() {
        let to = file.parent().unwrap().join("Audio").join(f);
        std::fs::write(&to, sound(*level)).unwrap();
        let done = core.lock().assign_files(0, 0, i as u16, &[to]);
        assert!(done.iter().all(Result::is_ok), "{done:?}");
    }
    core.lock().save().unwrap();
    file
}

fn copied(core: &Core, row: u16, col: u16) -> CartClip {
    let c = core.lock();
    let id = c.project().pages[0].cell(row, col).unwrap().cart.id;
    c.copy_cart(id).unwrap()
}

/// The file the tile at (row, col) of the first page plays.
fn plays(core: &Core, row: u16, col: u16) -> Option<PathBuf> {
    let asset = core.lock().project().pages[0].cell(row, col)?.cart.asset?;
    core.asset_files().into_iter().find(|(id, _)| *id == asset).map(|(_, p)| p)
}

fn audio(session: &Path) -> Vec<String> {
    let dir = std::fs::read_dir(session.parent().unwrap().join("Audio")).unwrap();
    let mut names: Vec<_> =
        dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// "Sting" copied in session A, then session B opened, which has another "Sting". Files
/// are not copied until the flag is cleared.
fn from_a_to_b() -> (Core, tempfile::TempDir, CartClip, [PathBuf; 2], Arc<std::sync::atomic::AtomicBool>)
{
    let (mut core, dir) = core();
    let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let clip = copied(&core, 0, 0);
    let b = open_session(&mut core, dir.path(), "B", &[("Sting.wav", 2)]);
    let hold = core.cleanup.gate.clone();
    hold.store(true, Relaxed);
    (core, dir, clip, [a, b], hold)
}

fn arrived(core: &mut Core, hold: &std::sync::atomic::AtomicBool) {
    hold.store(false, Relaxed);
    frames(core, true, "the copy", idle);
}

#[test]
fn a_tile_pasted_into_another_session_brings_its_audio() {
    let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone())]);
    // There at once, with its own sound.
    let theirs = a.parent().unwrap().join("Audio").join("Sting.wav");
    assert_eq!(plays(&core, 1, 1), Some(theirs.clone()));
    assert!(core.work_coming());
    // Again, while it is copied.
    core.apply(vec![Intent::Paste(0, 1, 2, clip.clone())]);
    arrived(&mut core, &hold);
    let ours = b.parent().unwrap().join("Audio").join("Sting (2).wav");
    assert_eq!(plays(&core, 1, 1), Some(ours.clone()));
    assert_eq!(plays(&core, 1, 2), Some(ours.clone()));
    assert_eq!(std::fs::read(&ours).unwrap(), sound(1));
    // And once it is there: nothing is copied twice, and the file is one asset.
    core.apply(vec![Intent::Paste(0, 1, 3, clip)]);
    arrived(&mut core, &hold);
    assert_eq!(plays(&core, 1, 3), Some(ours));
    assert_eq!(audio(&b), ["Sting (2).wav", "Sting.wav"]);
    assert_eq!(core.lock().project().assets.len(), 2);
    // The session is complete without the other one.
    core.lock().save().unwrap();
    std::fs::remove_dir_all(a.parent().unwrap()).unwrap();
    core.lock().open(&b).unwrap();
    assert_eq!(std::fs::read(plays(&core, 1, 1).unwrap()).unwrap(), sound(1));
    assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
}

#[test]
fn a_paste_into_the_same_session_copies_nothing() {
    for way in ["open", "opened again", "cut", "saved as"] {
        let (mut core, dir) = core();
        let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
        let clip = copied(&core, 0, 0);
        let mut at = a.clone();
        match way {
            "opened again" => core.lock().open(&a).unwrap(),
            "cut" => core.lock().clear_cell(0, 0, 0),
            "saved as" => {
                at = bubble_project::session::create_session_folder(dir.path(), "C").unwrap();
                let to = at.parent().unwrap().join("Audio").join("Sting.wav");
                std::fs::write(&to, sound(1)).unwrap();
                let asset = core.asset_files()[0].0;
                core.lock().save_as(&at).unwrap();
                core.lock().retarget_assets(&[(asset, to)]);
            }
            _ => {}
        }
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        assert!(idle(&core), "{way}: something is copied");
        let file = at.parent().unwrap().join("Audio").join("Sting.wav");
        assert_eq!(plays(&core, 1, 1), Some(file), "{way}");
        assert_eq!(core.lock().project().assets.len(), 1, "{way}");
        assert_eq!(audio(&at), ["Sting.wav"], "{way}");
    }
}

#[test]
fn undo_and_redo_of_a_paste_are_right_before_and_after_its_audio_is_there() {
    let (mut core, _dir, clip, [_, b], hold) = from_a_to_b();
    let folder = b.parent().unwrap().to_path_buf();
    let steps = core.lock().undo_len();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.apply(vec![Intent::AddPage]);
    core.apply(vec![Intent::Undo, Intent::Undo]);
    assert!(plays(&core, 1, 1).is_none());
    assert_eq!(core.lock().undo_len(), steps, "more than one step");
    // Undone as its audio comes in, then done again.
    arrived(&mut core, &hold);
    assert!(plays(&core, 1, 1).is_none());
    core.apply(vec![Intent::Redo]);
    assert!(plays(&core, 1, 1).unwrap().starts_with(&folder), "still plays the other one's");
    core.apply(vec![Intent::Redo]);
    assert_eq!(core.lock().project().pages.len(), 2);
    assert!(plays(&core, 1, 1).unwrap().starts_with(&folder));
    // The state between the paste and the page, from before the audio was there.
    core.apply(vec![Intent::Undo]);
    assert!(plays(&core, 1, 1).unwrap().starts_with(&folder));
    core.apply(vec![Intent::Undo, Intent::Redo]);
    assert!(plays(&core, 1, 1).unwrap().starts_with(&folder));
}

#[test]
fn a_pasted_tile_never_plays_another_file_of_the_same_name() {
    // The original is gone, or another file is in its place; its fingerprint is known or
    // not (from an older session).
    for (gone, known) in [(true, true), (true, false), (false, true)] {
        let what = format!("gone: {gone}, known: {known}");
        let (mut core, _dir, mut clip, [a, _], hold) = from_a_to_b();
        if !known {
            clip.asset.as_mut().unwrap().fingerprint = None;
        }
        let file = a.parent().unwrap().join("Audio").join("Sting.wav");
        std::fs::remove_file(&file).unwrap();
        if !gone {
            std::fs::write(&file, sound(3)).unwrap();
        }
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        arrived(&mut core, &hold);
        assert_eq!(plays(&core, 1, 1), None, "{what}");
        let said = core.prompts.error.take().expect("not said");
        let end = if gone { "is missing" } else { "is another file now" };
        assert!(said.starts_with("Some files could not be copied:"), "{said}");
        assert!(said.contains("Sting.wav") && said.ends_with(end), "{said}");
        // The tile is kept, and undo takes it away.
        assert!(core.lock().project().pages[0].cell(1, 1).is_some(), "{what}");
        core.apply(vec![Intent::Undo, Intent::Redo]);
        assert_eq!(plays(&core, 1, 1), None, "{what}");
    }
}

/// Whether the tile's audio is looked up and cannot be played.
fn is_silent(core: &Core, row: u16, col: u16) -> bool {
    let mut c = core.lock();
    c.tick();
    let asset = c.project().pages[0].cell(row, col).unwrap().cart.asset.unwrap();
    matches!(c.asset_state(asset), Some(AssetState::Missing { .. }))
}

#[test]
fn a_pasted_tile_does_not_play_a_file_that_was_replaced_since_it_was_copied() {
    // Replaced before the paste, or once its audio is ready; and for a file the first
    // session had no fingerprint of, or found replaced already.
    for (when, known) in
        [("before", "yes"), ("after", "yes"), ("before", "no"), ("before", "edited")]
    {
        let what = format!("{when} the paste, known: {known}");
        let (mut core, dir) = core_with_outputs(&[(0, 2)]);
        let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
        let file = a.parent().unwrap().join("Audio").join("Sting.wav");
        if known != "yes" {
            let mut p = bubble_project::io::load(&a).unwrap();
            match known {
                "no" => p.assets[0].fingerprint = None,
                _ => std::fs::write(&file, sound(4)).unwrap(),
            }
            bubble_project::io::save(&mut p, &a).unwrap();
            core.lock().open(&a).unwrap();
        }
        ready(&mut core, 0, 0);
        let clip = copied(&core, 0, 0);
        let b = open_session(&mut core, dir.path(), "B", &[]);
        let hold = core.cleanup.gate.clone();
        hold.store(true, Relaxed);
        if when == "before" {
            std::fs::write(&file, sound(3)).unwrap();
        }
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        if when == "before" {
            // Not while it waits for its turn either.
            frames(&mut core, true, &what, |c| {
                assert!(!is_ready(c, 1, 1), "{what}: the other file can be played");
                is_silent(c, 1, 1)
            });
        } else {
            ready(&mut core, 1, 1);
            std::fs::write(&file, sound(3)).unwrap();
        }
        arrived(&mut core, &hold);
        frames(&mut core, true, &what, |c| is_silent(c, 1, 1));
        let said = core.prompts.error.take().expect("not said");
        assert!(said.ends_with("Sting.wav is another file now"), "{what}: {said}");
        assert!(audio(&b).is_empty(), "{what}");
    }
}

#[test]
fn a_pasted_file_replaced_before_a_crash_is_never_copied_in_later() {
    let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.lock().save().unwrap();
    let file = a.parent().unwrap().join("Audio").join("Sting.wav");
    std::fs::write(&file, sound(3)).unwrap();
    for right in [false, true] {
        // The right one put back is brought in, by itself.
        if right {
            std::fs::write(&file, sound(1)).unwrap();
        }
        let (mut next, _dir2) = self::core();
        next.start_open(b.clone(), false);
        frames(&mut next, true, "the session", |c| c.opening.is_none());
        loaded(&mut next);
        next.collect_when_idle();
        frames(&mut next, true, "the copy", idle);
        if right {
            assert_eq!(std::fs::read(plays(&next, 1, 1).unwrap()).unwrap(), sound(1));
            assert!(next.lock().project().assets.iter().all(|a| !a.pasted));
        } else {
            assert_eq!(plays(&next, 1, 1), None);
        }
        assert_eq!(audio(&b).len(), 1 + usize::from(right));
    }
    hold.store(false, Relaxed);
}

#[test]
fn a_file_located_for_a_pasted_tile_while_its_audio_is_copied_stays() {
    let (mut core, dir, clip, [_, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    let asset = core.lock().project().pages[0].cell(1, 1).unwrap().cart.asset.unwrap();
    let mine = dir.path().join("Mine.wav");
    std::fs::write(&mine, sound(5)).unwrap();
    core.apply(vec![Intent::Relink(asset, mine)]);
    core.settle(Duration::from_secs(5));
    arrived(&mut core, &hold);
    assert_eq!(std::fs::read(plays(&core, 1, 1).unwrap()).unwrap(), sound(5));
    // Taken back, it is the pasted one again, and that is in the folder by now.
    core.apply(vec![Intent::Undo]);
    let file = plays(&core, 1, 1).unwrap();
    assert!(file.starts_with(b.parent().unwrap()), "{file:?}");
    assert_eq!(std::fs::read(file).unwrap(), sound(1));
}

#[test]
fn a_second_paste_never_takes_away_the_copy_the_first_one_brought() {
    let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone()), Intent::Paste(0, 1, 2, clip)]);
    hold.store(false, Relaxed);
    let ours = b.parent().unwrap().join("Audio").join("Sting (2).wav");
    frames(&mut core, true, "the first copy", |c| {
        let there = plays(c, 1, 1) == Some(ours.clone());
        hold.store(there, Relaxed);
        there
    });
    // Another file is there by the second one's turn.
    std::fs::write(a.parent().unwrap().join("Audio").join("Sting.wav"), sound(3)).unwrap();
    arrived(&mut core, &hold);
    for col in [1, 2] {
        assert_eq!(plays(&core, 1, col), Some(ours.clone()));
    }
    assert_eq!(std::fs::read(&ours).unwrap(), sound(1));
    assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
}

#[test]
fn a_file_already_edited_when_its_tile_was_copied_is_brought() {
    let (mut core, dir) = core_with_outputs(&[(0, 2)]);
    let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let file = a.parent().unwrap().join("Audio").join("Sting.wav");
    std::fs::write(&file, sound(4)).unwrap();
    core.lock().open(&a).unwrap();
    ready(&mut core, 0, 0);
    let clip = copied(&core, 0, 0);
    open_session(&mut core, dir.path(), "B", &[]);
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    frames(&mut core, true, "the copy", idle);
    assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
    assert_eq!(std::fs::read(plays(&core, 1, 1).unwrap()).unwrap(), sound(4));
}

/// Whether the tile's audio can be played this instant.
fn is_ready(core: &Core, row: u16, col: u16) -> bool {
    let mut c = core.lock();
    c.tick();
    let asset = c.project().pages[0].cell(row, col).unwrap().cart.asset.unwrap();
    matches!(c.asset_state(asset), Some(AssetState::Ready { .. }))
}

fn ready(core: &mut Core, row: u16, col: u16) {
    frames(core, true, "its audio", |c| is_ready(c, row, col));
}

#[test]
fn a_pasted_tile_can_be_played_all_the_while_its_audio_is_copied() {
    // A short file, held in memory, and a long one, read as it plays.
    for seconds in [1, 120] {
        let (mut core, dir) = core_with_outputs(&[(0, 2)]);
        let a = open_session(&mut core, dir.path(), "A", &[]);
        let mut long = silence();
        long.resize(44 + 96_000 * seconds, 7);
        let size = long.len() as u32;
        long[4..8].copy_from_slice(&(size - 8).to_le_bytes());
        long[40..44].copy_from_slice(&(size - 44).to_le_bytes());
        let file = a.parent().unwrap().join("Audio").join("Long.wav");
        std::fs::write(&file, long).unwrap();
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
        frames(&mut core, true, "the file", idle);
        let clip = copied(&core, 0, 0);
        let b = open_session(&mut core, dir.path(), "B", &[]);
        let hold = core.cleanup.gate.clone();
        hold.store(true, Relaxed);
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        ready(&mut core, 1, 1);
        hold.store(false, Relaxed);
        frames(&mut core, true, "the copy", |c| {
            assert!(is_ready(c, 1, 1), "{seconds} s: a trigger would be refused");
            idle(c)
        });
        assert!(plays(&core, 1, 1).unwrap().starts_with(b.parent().unwrap()));
        // Read from its own folder from then on.
        for _ in 0..100 {
            frame(&mut core, true);
            assert!(is_ready(&core, 1, 1));
            std::thread::sleep(Duration::from_millis(2));
        }
        let c = core.lock();
        let asset = c.project().pages[0].cell(1, 1).unwrap().cart.asset.unwrap();
        let state = c.asset_state(asset);
        let Some(AssetState::Ready { path, audio, .. }) = state else { panic!() };
        assert_eq!(audio.is_streamed(), seconds > 1);
        assert!(path.starts_with(b.parent().unwrap()));
    }
}

#[test]
fn a_page_pasted_into_another_session_brings_all_its_audio() {
    let (mut core, dir) = core();
    let names: Vec<String> = (0..4).map(|n| format!("{n}.wav")).collect();
    let files: Vec<(&str, u8)> = names.iter().map(|n| (n.as_str(), n.as_bytes()[0])).collect();
    open_session(&mut core, dir.path(), "A", &files);
    // 24 tiles of those four files, one of which goes missing.
    let clips: Vec<_> = (0..4).map(|n| copied(&core, 0, n)).collect();
    for i in 0..24u16 {
        core.apply(vec![Intent::Paste(0, i / 6, i % 6, clips[usize::from(i % 4)].clone())]);
    }
    let page = core.lock().copy_page(0).unwrap();
    std::fs::remove_file(dir.path().join("A").join("Audio").join("3.wav")).unwrap();
    let b = open_session(&mut core, dir.path(), "B", &[("old.wav", 9)]);
    core.lock().resize_page(0, 2, 2).unwrap();
    let steps = core.lock().undo_len();
    core.apply(vec![Intent::PastePage(0, page)]);
    assert_eq!(core.lock().undo_len(), steps + 1);
    frames(&mut core, true, "the copy", idle);
    for i in 0..24u16 {
        let file = plays(&core, i / 6, i % 6);
        let want = names[usize::from(i % 4)].as_str();
        if want == "3.wav" {
            assert_eq!(file, None);
        } else {
            assert_eq!(file, Some(b.parent().unwrap().join("Audio").join(want)));
        }
    }
    assert_eq!(audio(&b), ["0.wav", "1.wav", "2.wav", "old.wav"]);
    assert_eq!(core.lock().project().assets.len(), 4);
    let said = core.prompts.error.take().expect("the missing one is not said");
    assert_eq!(said.lines().count(), 2, "{said}");
    core.apply(vec![Intent::Undo]);
    assert_eq!(on_tile(&core, 0, 0), "old");
}

#[test]
fn the_audio_of_a_paste_is_made_ready_for_undo_and_redo_before_the_lock_is_taken() {
    for meanwhile in ["nothing", "undone"] {
        let (mut core, dir, clip, _, hold) = from_a_to_b();
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        for name in ["One", "Two", "Three"] {
            let page = now(&core).pages[0].id;
            core.apply(vec![Intent::AddPage, Intent::RenamePage(page, name.into())]);
        }
        let (go, wait) = channel();
        let (tell, looked) = channel();
        core.prepare_gate = Some((wait, tell));
        hold.store(false, Relaxed);
        frames(&mut core, true, meanwhile, |c| c.preparing.is_some());
        assert!(core.lock().project().assets.iter().any(|a| a.pasted), "{meanwhile}");
        go.send(()).unwrap();
        looked.recv_timeout(Duration::from_secs(20)).unwrap();
        // Past the paste: only redo has it.
        while meanwhile == "undone" && core.lock().undo() {}
        frames(&mut core, true, meanwhile, idle);
        // (Undone, what was on show is a step more.)
        let late = usize::from(meanwhile == "undone");
        assert_eq!(core.lock().steps_put_in_late(), late, "{meanwhile}");
        while core.lock().redo() {}
        for p in core.lock().projects_kept() {
            assert!(!p.assets.iter().any(|a| a.pasted), "{meanwhile}");
        }
        let copy = dir.path().join("B").join("Audio").join("Sting (2).wav");
        assert_eq!(plays(&core, 1, 1), Some(copy), "{meanwhile}");
    }
}

#[test]
fn a_pasted_file_collected_as_the_session_opens_is_made_ready_for_undo_too() {
    let (mut core, dir, clip, _, _hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    let page = now(&core).pages[0].id;
    core.apply(vec![Intent::AddPage, Intent::RenamePage(page, "One".into())]);
    let copy = dir.path().join("B").join("Audio").join("Copy.wav");
    std::fs::write(&copy, sound(1)).unwrap();
    let asset = core.lock().project().assets.iter().find(|a| a.pasted).unwrap().id;
    core.apply(vec![Intent::Retarget(vec![(asset, copy.clone())], now(&core))]);
    frames(&mut core, true, "the look", |c| !c.has_unapplied_work());
    assert_eq!(plays(&core, 1, 1), Some(copy));
    assert_eq!(core.lock().steps_put_in_late(), 0);
    assert!(core.lock().projects_kept().iter().all(|p| !p.assets.iter().any(|a| a.pasted)));
}

#[test]
fn audio_on_its_way_into_the_session_is_converted_there_and_not_where_it_was() {
    for way in ["pasted", "collected"] {
        let (mut core, dir) = core();
        let a = open_session(&mut core, dir.path(), "A", &[]);
        // At another rate than the engine's: it is converted.
        let original = a.parent().unwrap().join("Audio").join("Sting.wav");
        let bytes = crate::testutil::wav_bytes_channels(4410, 44_100, 2);
        std::fs::write(&original, bytes).unwrap();
        assert!(core.lock().assign_files(0, 0, 0, std::slice::from_ref(&original)).iter().all(Result::is_ok));
        let clip = copied(&core, 0, 0);
        let b = open_session(&mut core, dir.path(), "B", &[]);
        core.lock().edit_settings(|s| s.convert_to_wav = true);
        let (go, wait) = channel();
        core.prepare_gate = Some((wait, channel().0));
        if way == "pasted" {
            core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        } else {
            assert!(core.lock().assign_files(0, 1, 1, std::slice::from_ref(&original)).iter().all(Result::is_ok));
            core.want_collect = true;
            core.collect_when_idle();
        }
        frames(&mut core, true, way, |c| c.preparing.is_some());
        // Its copy is there, but not in the session yet.
        assert_eq!(plays(&core, 1, 1), Some(original.clone()), "{way}");
        assert_eq!(core.wav_check, Some(false), "{way}");
        core.wav_check_when_idle();
        assert!(!core.has_jobs(), "{way}: converted from where it was");
        go.send(()).unwrap();
        frames(&mut core, true, way, idle);
        let copy = plays(&core, 1, 1).unwrap();
        assert!(copy.starts_with(b.parent().unwrap()), "{way}: {}", copy.display());
        super::converting::looked_over(&mut core, |c| c.has_jobs());
        frames(&mut core, true, way, idle);
        let rate = core.prefs.rate();
        let left = |p: &Path| bubble_engine::loader::needs_wav_conversion(p, rate).unwrap();
        assert!(core.asset_files().iter().all(|(_, p)| !left(p)), "{way}: never converted");
        assert_eq!(audio(&a), ["Sting.wav"], "{way}");
    }
}

#[test]
fn a_save_before_leaving_waits_for_the_audio_of_a_paste() {
    for way in ["quit", "open"] {
        let (mut core, dir, clip, [a, b], hold) = from_a_to_b();
        core.apply(vec![Intent::Paste(0, 1, 1, clip.clone()), Intent::Paste(0, 1, 2, clip)]);
        let what = match way {
            "quit" => AfterSave::Quit,
            _ => {
                let snap = core.snapshot();
                let mut intents = Vec::new();
                core.request(PendingAction::Open(a.clone()), &snap, &mut intents);
                AfterSave::Perform(core.prompts.confirm_discard.take().expect("the question"))
            }
        };
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.save_first(what, &snap, &mut intents);
        core.apply(intents);
        for _ in 0..20 {
            frame(&mut core, true);
        }
        assert!(!core.quit_after_save && core.opening.is_none(), "{way}: did not wait");
        hold.store(false, Relaxed);
        frames(&mut core, true, way, |c| {
            c.quit_after_save || c.lock().project().name == "A"
        });
        let saved = bubble_project::io::load(&b).unwrap();
        assert_eq!(saved.carts().count(), 3);
        assert!(saved.assets.iter().all(|a| a.path.starts_with("Audio/")), "{way}");
        assert_eq!(audio(&b), ["Sting (2).wav", "Sting.wav"]);
        drop(dir);
    }
}

#[test]
fn a_paste_saved_before_its_audio_was_copied_is_whole_when_opened_again() {
    let (mut core, _dir, clip, [_, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.lock().save().unwrap();
    // As after a crash: nothing of the copy comes in.
    let (mut next, _dir2) = self::core();
    next.start_open(b.clone(), false);
    frames(&mut next, true, "the session", |c| c.opening.is_none());
    loaded(&mut next);
    next.collect_when_idle();
    frames(&mut next, true, "the copy", idle);
    let file = plays(&next, 1, 1).unwrap();
    assert!(file.starts_with(b.parent().unwrap()));
    assert_eq!(std::fs::read(file).unwrap(), sound(1));
    hold.store(false, Relaxed);
}

const LEFT: &str = "Pasted audio was not all copied into the session";

#[test]
fn copying_pasted_audio_that_is_cancelled_is_said_and_done_later() {
    for way in ["running", "never ends"] {
        let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        core.cancel_job();
        if way == "never ends" {
            // Something waits behind it.
            let theirs = a.parent().unwrap().join("Audio").join("Sting.wav");
            core.assign_into_session(0, 2, 2, vec![theirs]);
            core.prepare_give_up = Duration::from_millis(10);
            frames(&mut core, true, way, |c| c.prompts.held.is_some());
        }
        arrived(&mut core, &hold);
        let (short, full) = core.prompts.held.clone().expect("not said");
        assert_eq!(short, LEFT);
        assert_eq!(
            full,
            format!(
                "{LEFT}.\n\nThe tiles play it from where it was. It will be copied when this \
                 session is next opened."
            )
        );
        // It is as said: it plays, and comes in with the session's next opening.
        assert!(plays(&core, 1, 1).unwrap().starts_with(a.parent().unwrap()));
        core.lock().save().unwrap();
        core.start_open(b.clone(), false);
        frames(&mut core, true, "the session", |c| c.opening.is_none());
        loaded(&mut core);
        core.collect_when_idle();
        frames(&mut core, true, "the copy", idle);
        assert!(plays(&core, 1, 1).unwrap().starts_with(b.parent().unwrap()), "{way}");
    }
}

#[test]
fn a_waiting_paste_dropped_as_bubble_closes_is_not_called_a_dropped_file() {
    let (mut core, _dir, clip, _, hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone())]);
    core.apply(vec![Intent::Paste(0, 1, 2, clip)]);
    core.cancel_jobs();
    // The tile is there: nothing is to be dropped, or pasted, again.
    assert!(core.alerts().next().is_none());
    assert_eq!(core.prompts.held.as_ref().expect("not said").0, LEFT);
    arrived(&mut core, &hold);
    assert!(core.lock().project().pages[0].cell(1, 2).is_some());
}

#[test]
fn a_backup_made_as_pasted_audio_was_copied_has_it_copied_when_restored() {
    let (mut core, _dir, clip, [_, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    let id = core.lock().project().id;
    core.keep_backup();
    core.writer.finish();
    arrived(&mut core, &hold);
    let backups = crate::backups::versions(&crate::backups::folder(id).unwrap());
    let chosen = crate::backups::Chosen::new(backups[0].0.clone()).unwrap();
    core.apply(vec![Intent::RestoreBackup(chosen)]);
    frames(&mut core, true, "the backup", |c| !c.has_unapplied_work());
    assert!(core.lock().project().assets.iter().any(|a| a.pasted), "not from before the copy");
    loaded(&mut core);
    core.collect_when_idle();
    frames(&mut core, true, "the copy", idle);
    assert!(plays(&core, 1, 1).unwrap().starts_with(b.parent().unwrap()));
    assert_eq!(audio(&b), ["Sting (2).wav", "Sting.wav"]);
}

#[test]
fn a_pasted_file_in_the_sessions_own_folder_is_like_any_other() {
    // Copied by an earlier Bubble, which keeps the mark; or put there by hand, and found
    // by its name.
    for way in ["earlier", "by hand"] {
        let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        core.cancel_job();
        arrived(&mut core, &hold);
        core.lock().save().unwrap();
        let folder = b.parent().unwrap().join("Audio");
        let mut ours = folder.join("Sting.wav");
        std::fs::remove_file(a.parent().unwrap().join("Audio").join("Sting.wav")).unwrap();
        if way == "earlier" {
            ours = folder.join("Sting (2).wav");
            let mut p = bubble_project::io::load(&b).unwrap();
            let asset = p.assets.iter_mut().find(|a| a.pasted).unwrap();
            asset.path = "Audio/Sting (2).wav".into();
            asset.absolute_hint = None;
            bubble_project::io::save(&mut p, &b).unwrap();
        }
        std::fs::write(&ours, sound(1)).unwrap();
        if way == "earlier" {
            // The mark goes with the opening itself: there is nothing to copy.
            core.lock().open(&b).unwrap();
            assert!(core.lock().project().assets.iter().all(|a| !a.pasted));
        }
        let open = |core: &mut Core| {
            core.start_open(b.clone(), false);
            frames(core, true, "the session", |c| c.opening.is_none());
            loaded(core);
            core.collect_when_idle();
            frames(core, true, "the copy", idle);
        };
        open(&mut core);
        assert_eq!(plays(&core, 1, 1), Some(ours.clone()), "{way}");
        assert!(core.lock().project().assets.iter().all(|a| !a.pasted), "{way}");
        core.lock().save().unwrap();
        // Edited there since: played, as any file of the session.
        std::fs::write(&ours, sound(6)).unwrap();
        open(&mut core);
        assert_eq!(plays(&core, 1, 1), Some(ours), "{way}");
    }
    // Edited while the mark was still in the file.
    let (mut core, _dir, clip, [_, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.cancel_job();
    arrived(&mut core, &hold);
    let ours = b.parent().unwrap().join("Audio").join("Mine.wav");
    std::fs::write(&ours, sound(6)).unwrap();
    let mut p = core.lock().project().clone();
    p.assets.iter_mut().find(|a| a.pasted).unwrap().path = "Audio/Mine.wav".into();
    let found = bubble_control::asset_files_of(&p, b.parent());
    assert!(found.iter().any(|(_, f)| *f == ours), "missing: {found:?}");
}

#[test]
fn a_pasted_file_replaced_between_the_look_and_the_copy_is_noticed() {
    let (mut core, _dir, clip, [a, _], hold) = from_a_to_b();
    core.after_look = Some(|at| std::fs::write(at, sound(3)).unwrap());
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    arrived(&mut core, &hold);
    assert_eq!(plays(&core, 1, 1), None);
    let said = core.prompts.error.take().expect("not said");
    assert!(said.ends_with("Sting.wav is another file now"), "{said}");
    // As when the session is opened later, and it happens to the file being collected.
    let file = a.parent().unwrap().join("Audio").join("Sting.wav");
    let asset = core.lock().project().pages[0].cell(1, 1).unwrap().cart.asset.unwrap();
    let of = now(&core);
    core.apply(vec![Intent::Retarget(vec![(asset, file)], of)]);
    core.settle(Duration::from_secs(5));
    assert_eq!(plays(&core, 1, 1), None);
}

#[test]
fn a_cancel_as_the_last_pasted_file_is_copied_says_nothing() {
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let clip = copied(&core, 0, 0);
    let b = open_session(&mut core, dir.path(), "B", &[]);
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    let until = Instant::now() + Duration::from_secs(20);
    while core.job.as_ref().unwrap().control.progress().0 == 0 {
        assert!(Instant::now() < until, "the copy never ends");
        std::thread::sleep(Duration::from_millis(2));
    }
    core.cancel_job();
    frames(&mut core, true, "the copy", idle);
    assert!(plays(&core, 1, 1).unwrap().starts_with(b.parent().unwrap()));
    assert!(core.prompts.held.is_none(), "{:?}", core.prompts.held);
}

#[test]
fn leaving_a_session_saved_by_hand_as_pasted_audio_is_copied_is_said() {
    let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip), Intent::Save]);
    core.writer.finish();
    core.poll_writes();
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.request(PendingAction::Open(a.clone()), &snap, &mut intents);
    let asked = core.prompts.confirm_discard.take().expect("not asked");
    core.leave_unsaved(asked, &mut intents);
    core.apply(intents);
    frames(&mut core, true, "the other session", |c| c.lock().path() == Some(a.as_path()));
    loaded(&mut core);
    arrived(&mut core, &hold);
    let (short, _) = core.prompts.held.clone().expect("not said");
    assert!(short.starts_with("The session changed; \u{201c}Copying 1 file"), "{short}");
    // Saved with the tile, it has its audio once it is opened again.
    core.start_open(b.clone(), false);
    frames(&mut core, true, "the session", |c| c.opening.is_none());
    loaded(&mut core);
    core.collect_when_idle();
    frames(&mut core, true, "the copy", idle);
    assert!(plays(&core, 1, 1).unwrap().starts_with(b.parent().unwrap()));
}

const NOT_PASTED: &str = "Not pasted: paste again in a moment";

#[test]
fn a_paste_into_an_untitled_session_gives_it_a_folder_first() {
    // Empty (a new session is made), or with a tile in it (it is saved).
    for work in [false, true] {
        for page in [false, true] {
            let what = format!("work: {work}, page: {page}");
            let (mut core, dir) = core();
            open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
            let id = core.lock().project().pages[0].cells[0].cart.id;
            let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
            core.lock().set_binding(id, key, Action::Play);
            let clip = core.lock().cut_cart(id).unwrap();
            let whole = core.lock().copy_page(0).unwrap();
            core.lock().replace_project(Controller::new_project("Untitled"), None);
            if work {
                core.lock().create_control(0, 3, 3, bubble_project::Control::StopAll, None);
            }
            core.clipboard = Some(clip.clone());
            let paste = |core: &Core| match page {
                false => Intent::Paste(0, 0, 0, core.paste_clip().unwrap()),
                true => Intent::PastePage(0, whole.clone()),
            };
            core.apply(vec![paste(&core)]);
            let then = &core.prompts.new_session.as_ref().expect("the panel").then;
            assert_eq!(matches!(then, AfterCreate::SaveAs), work, "{what}");
            // Cancelled: a cut tile keeps its key for the next paste.
            core.new_session_cancelled();
            assert!(core.after_save.is_none() && plays(&core, 0, 0).is_none());
            let kept = core.clipboard.as_ref().unwrap().bindings.len();
            assert_eq!(kept, 1, "{what}: the key is lost");
            assert!(core.alerts().next().is_none(), "{what}: said of a panel cancelled by hand");
            // Once more, and done.
            core.apply(vec![paste(&core)]);
            save_there(&mut core, dir.path());
            frames(&mut core, true, &what, |c| {
                idle(c) && c.after_save.is_none() && c.saves.is_empty() && plays(c, 0, 0).is_some()
            });
            let file = dir.path().join("Kept").join("Audio").join("Sting.wav");
            assert_eq!(plays(&core, 0, 0), Some(file), "{what}");
            let c = core.lock();
            assert_eq!(c.project().pages[0].cell(3, 3).is_some(), work && !page, "{what}");
            assert_eq!(c.project().bindings.len(), usize::from(!page), "{what}");
        }
    }
}

/// A tile with a key cut in session A, on the clipboard, and an empty untitled session.
fn cut_for_an_untitled_session() -> (Core, tempfile::TempDir) {
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let id = core.lock().project().pages[0].cells[0].cart.id;
    let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
    core.lock().set_binding(id, key, Action::Play);
    let clip = core.lock().cut_cart(id);
    core.clipboard = clip;
    core.lock().replace_project(Controller::new_project("Untitled"), None);
    (core, dir)
}

#[test]
fn a_cut_tile_keeps_its_key_when_its_paste_comes_to_nothing() {
    for way in ["question cancelled", "silent folder", "session changed", "edit waiting"] {
        let (mut core, dir) = cut_for_an_untitled_session();
        let clip = core.paste_clip().unwrap();
        core.apply(vec![Intent::Paste(0, 0, 0, clip)]);
        if way == "question cancelled" {
            // An edit made as the new session was named is asked about, and Cancel is
            // the answer.
            core.apply(vec![Intent::AddPage]);
            assert!(create_there(&mut core, dir.path()).is_empty());
            let asked = core.prompts.confirm_discard.take();
            assert!(matches!(asked, Some(PendingAction::Create(_))));
        } else {
            let (go, wait) = channel();
            core.prepare_gate = Some((wait, channel().0));
            let mut intents = create_there(&mut core, dir.path());
            if way == "edit waiting" {
                intents.insert(0, Intent::Retarget(Vec::new(), now(&core)));
            }
            core.apply(intents);
            if way == "silent folder" {
                core.prepare_give_up = Duration::from_millis(20);
            } else {
                core.lock().replace_project(Controller::new_project("Other"), None);
                go.send(()).unwrap();
            }
            frames(&mut core, true, way, |c| !c.has_unapplied_work());
            drop(go);
        }
        assert_eq!(core.lock().project().carts().count(), 0, "{way}");
        core.prompts.new_session = None;
        // The next paste has it, and only that.
        open_session(&mut core, dir.path(), "B", &[]);
        for col in [1, 2] {
            let clip = core.paste_clip().unwrap();
            core.apply(vec![Intent::Paste(0, 0, col, clip)]);
            let c = core.lock();
            let id = c.project().pages[0].cell(0, col).unwrap().cart.id;
            assert_eq!(c.bindings_for(id).len(), usize::from(col == 1), "{way}");
        }
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn two_pastes_of_a_cut_tile_made_at_once_give_its_key_to_one() {
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let id = core.lock().project().pages[0].cells[0].cart.id;
    let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
    core.lock().set_binding(id, key, Action::Play);
    let clip = core.lock().cut_cart(id);
    core.clipboard = clip;
    let (one, two) = (core.paste_clip().unwrap(), core.paste_clip().unwrap());
    core.apply(vec![
        Intent::ClearCell(0, 0, 0),
        Intent::Paste(0, 1, 1, one),
        Intent::Paste(0, 1, 2, two),
    ]);
    let c = core.lock();
    let targets: usize = c.project().bindings.iter().map(|b| b.targets.len()).sum();
    assert_eq!(targets, 1);
}

/// A tile with the key Q in a session "A", its clip once cut (and cleared), and its id.
fn cut_with_key(core: &mut Core, at: &Path) -> CartClip {
    open_session(core, at, "A", &[("Sting.wav", 1), ("Bed.wav", 2)]);
    let id = core.lock().project().pages[0].cells[0].cart.id;
    let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
    core.lock().set_binding(id, key, Action::Play);
    core.lock().cut_cart(id).unwrap()
}

/// How many tiles the session's keys play.
fn keyed(core: &Core) -> usize {
    core.lock().project().bindings.iter().map(|b| b.targets.len()).sum()
}

#[test]
fn two_pastes_that_wait_give_a_cut_key_to_one_whatever_is_copied_since() {
    let (mut core, dir) = core();
    core.clipboard = Some(cut_with_key(&mut core, dir.path()));
    core.apply(vec![Intent::ClearCell(0, 0, 0)]);
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    let bed = dir.path().join("A").join("Audio").join("Bed.wav");
    let pastes = [1, 2].map(|col| Intent::Paste(0, 1, col, core.paste_clip().unwrap()));
    core.apply(std::iter::once(Intent::AssignFiles(0, 3, 3, vec![bed])).chain(pastes).collect());
    assert!(core.has_unapplied_work());
    core.clipboard = Some(copied(&core, 0, 1));
    go.send(()).unwrap();
    frames(&mut core, true, "the pastes", idle);
    assert!(core.lock().project().pages[0].cell(1, 2).is_some());
    assert_eq!(keyed(&core), 1);
}

#[test]
fn a_cut_key_stays_on_the_clipboard_until_a_tile_has_received_it() {
    for way in ["taken there", "cut undone"] {
        let (mut core, dir) = core();
        let clip = cut_with_key(&mut core, dir.path());
        core.clipboard = Some(clip);
        core.apply(vec![Intent::ClearCell(0, 0, 0)]);
        if way == "cut undone" {
            // Pasted as a copy, as the tile is back with its key.
            core.apply(vec![Intent::Undo]);
            core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap())]);
            assert_eq!(keyed(&core), 1);
            let id = core.lock().project().pages[0].cells[0].cart.id;
            assert!(core.lock().bindings_for(id).len() == 1);
            core.apply(vec![Intent::ClearCell(0, 0, 0)]);
            assert_eq!(keyed(&core), 0);
        } else {
            open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
            let mine = core.lock().project().pages[0].cells[0].cart.id;
            let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
            core.lock().set_binding(mine, key, Action::Play);
            core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap())]);
            assert_eq!(keyed(&core), 1);
            // Free there now.
            core.lock().clear_bindings(mine, None, false);
        }
        core.apply(vec![Intent::Paste(0, 1, 2, core.paste_clip().unwrap())]);
        let c = core.lock();
        let id = c.project().pages[0].cell(1, 2).unwrap().cart.id;
        assert_eq!(c.bindings_for(id).len(), 1, "{way}: the key is lost");
        drop(c);
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn a_cut_key_comes_back_with_the_next_paste_when_the_first_is_undone() {
    for other in [false, true] {
        let (mut core, dir) = core();
        core.clipboard = Some(cut_with_key(&mut core, dir.path()));
        core.apply(vec![Intent::ClearCell(0, 0, 0)]);
        if other {
            open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
        }
        let paste = |core: &mut Core, col| {
            core.apply(vec![Intent::Paste(0, 1, col, core.paste_clip().unwrap())]);
        };
        let has_key = |core: &Core, col| {
            let c = core.lock();
            c.project().pages[0].cell(1, col).is_some_and(|t| !c.bindings_for(t.cart.id).is_empty())
        };
        // In the wrong place, taken back, and in the right one.
        paste(&mut core, 1);
        assert!(has_key(&core, 1));
        core.apply(vec![Intent::Undo]);
        assert_eq!(keyed(&core), 0);
        paste(&mut core, 2);
        assert!(has_key(&core, 2), "the key is lost");
        // Undone and done again: that tile has it again, and no other.
        core.apply(vec![Intent::Undo, Intent::Redo]);
        assert!(has_key(&core, 2));
        paste(&mut core, 3);
        assert!(!has_key(&core, 3) && keyed(&core) == 1);
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn a_cut_key_can_go_to_another_session_once_its_paste_is_undone() {
    for undone in [true, false] {
        let (mut core, dir) = core();
        core.clipboard = Some(cut_with_key(&mut core, dir.path()));
        core.apply(vec![Intent::ClearCell(0, 0, 0)]);
        core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap()), Intent::Undo]);
        if !undone {
            core.apply(vec![Intent::Redo]);
            core.lock().save().unwrap();
        }
        open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
        core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap())]);
        assert_eq!(keyed(&core), usize::from(undone));
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn a_cut_key_is_free_again_once_the_session_it_went_to_is_left_without_it() {
    // What becomes of the tile in B, and whether the key can still be given in C.
    for (what, free) in [
        ("not saved", true),
        ("saved", false),
        ("deleted and saved", true),
        ("saved, then deleted and not saved", false),
        ("not saved, and another tile pasted since", true),
    ] {
        let (mut core, dir) = core();
        core.clipboard = Some(cut_with_key(&mut core, dir.path()));
        core.apply(vec![Intent::ClearCell(0, 0, 0)]);
        core.lock().save().unwrap();
        open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
        core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap())]);
        assert_eq!(keyed(&core), 1, "{what}");
        match what {
            "saved" => core.lock().save().unwrap(),
            "deleted and saved" => {
                core.apply(vec![Intent::ClearCell(0, 1, 1)]);
                core.lock().save().unwrap();
            }
            "saved, then deleted and not saved" => {
                core.lock().save().unwrap();
                core.apply(vec![Intent::ClearCell(0, 1, 1)]);
            }
            "not saved, and another tile pasted since" => {
                let other = copied(&core, 0, 0);
                core.apply(vec![Intent::Paste(0, 1, 2, other)]);
            }
            _ => {}
        }
        // (The copying of its audio goes with the session.)
        core.cancel_jobs();
        open_session(&mut core, dir.path(), "C", &[("Else.wav", 4)]);
        core.apply(vec![Intent::Paste(0, 1, 1, core.paste_clip().unwrap())]);
        assert_eq!(keyed(&core), usize::from(free), "{what}");
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn a_cut_key_that_is_back_with_the_saved_session_is_not_given_again() {
    for shared in [false, true] {
        let (mut core, dir) = core();
        let file = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1), ("Bed.wav", 2)]);
        let ids: Vec<_> = {
            let c = core.lock();
            c.project().pages[0].cells.iter().map(|t| t.cart.id).collect()
        };
        let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
        core.lock().set_binding(ids[0], key, Action::Play);
        if shared {
            let mut p = core.lock().project().clone();
            p.bindings[0].targets.push(ids[1]);
            core.lock().replace_project(p, Some(file.clone()));
        }
        let clip = core.lock().cut_cart(ids[0]);
        core.clipboard = clip;
        core.apply(vec![Intent::ClearCell(0, 0, 0)]);
        let paste = |core: &mut Core, col| {
            core.apply(vec![Intent::Paste(0, 1, col, core.paste_clip().unwrap())]);
        };
        paste(&mut core, 1);
        let all = 1 + usize::from(shared);
        assert_eq!(keyed(&core), all);
        core.lock().save().unwrap();
        core.apply(vec![Intent::Undo]);
        paste(&mut core, 2);
        assert_eq!(keyed(&core), all);
        // Closed without saving, and opened again: the first paste is back, with the key.
        core.cancel_jobs();
        core.lock().open(&file).unwrap();
        assert_eq!(keyed(&core), all);
        paste(&mut core, 3);
        assert_eq!(keyed(&core), all, "shared: {shared}: on two tiles");
        frames(&mut core, true, "the copies", idle);
    }
}

#[test]
fn a_paste_that_cannot_come_in_is_said() {
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let clip = copied(&core, 0, 0);
    core.lock().replace_project(Controller::new_project("Untitled"), None);
    core.lock().create_control(0, 3, 3, bubble_project::Control::StopAll, None);
    core.apply(vec![Intent::Paste(0, 0, 0, clip.clone())]);
    // Another one while the session is named.
    core.apply(vec![Intent::Paste(0, 0, 1, clip)]);
    assert_eq!(core.alerts().map(|a| a.text.as_str()).collect::<Vec<_>>(), [NOT_PASTED]);
    let id = core.alerts().next().unwrap().id;
    core.dismiss_alert(id);
    // The save it waits for fails: something is where its folder was.
    let go = hold_saves(&core);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the save", |c| !c.saves.is_empty());
    let folder = dir.path().join("Kept");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::write(&folder, b"in the way").unwrap();
    go.send(()).unwrap();
    core.writer.finish();
    core.poll_writes();
    assert!(core.after_save.is_none() && core.prompts.error.is_some());
    assert!(core.alerts().any(|a| a.text == NOT_PASTED));
}

#[test]
fn a_paste_whose_session_is_left_as_its_audio_is_copied_is_said() {
    let (mut core, _dir, clip, [a, _], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.lock().open(&a).unwrap();
    arrived(&mut core, &hold);
    let (short, _) = core.prompts.held.clone().expect("not said");
    assert!(short.starts_with("The session changed"), "{short}");
    // Nothing of it came into the other session.
    assert_eq!(core.lock().project().carts().count(), 1);
    assert_eq!(audio(&a), ["Sting.wav"]);
}

#[test]
fn quitting_with_save_pastes_first_what_waited_for_the_save() {
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let clip = copied(&core, 0, 0);
    core.lock().replace_project(Controller::new_project("Untitled"), None);
    core.lock().create_control(0, 3, 3, bubble_project::Control::StopAll, None);
    core.apply(vec![Intent::Paste(0, 0, 0, clip)]);
    let snap = core.snapshot();
    let mut intents = Vec::new();
    core.save_first(AfterSave::Quit, &snap, &mut intents);
    core.apply(intents);
    save_there(&mut core, dir.path());
    frames(&mut core, true, "the quit", |c| c.quit_after_save);
    let saved = bubble_project::io::load(&kept(dir.path())).unwrap();
    assert_eq!(saved.carts().count(), 2, "quit without the tile");
    assert_eq!(saved.assets[0].path, "Audio/Sting.wav");
}

#[test]
fn a_pasted_tile_joins_no_group_of_another_session() {
    let (mut core, dir) = core();
    let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let id = core.lock().project().pages[0].cells[0].cart.id;
    let group = core.lock().project().groups[2].id;
    core.lock().edit_cart(id, |c| c.group = Some(group));
    core.lock().save().unwrap();
    let clip = copied(&core, 0, 0);
    let page = core.lock().copy_page(0).unwrap();
    let joined = |core: &Core, r, c| core.lock().project().pages[0].cell(r, c).unwrap().cart.group;
    // In its own session it keeps its group, also when that was opened again.
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone())]);
    assert_eq!(joined(&core, 1, 1), Some(group));
    core.lock().open(&a).unwrap();
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone())]);
    assert_eq!(joined(&core, 1, 1), Some(group));

    open_session(&mut core, dir.path(), "B", &[("Mine.wav", 2)]);
    let (mine, own) = {
        let c = core.lock();
        (c.project().pages[0].cells[0].cart.id, c.project().groups[4].id)
    };
    core.lock().edit_cart(mine, |c| c.group = Some(own));
    core.apply(vec![Intent::Paste(0, 1, 1, clip.clone())]);
    assert_eq!(joined(&core, 1, 1), None);
    // Its attributes leave a tile in the group it is in.
    core.apply(vec![Intent::PasteAttrs(clip.cart, vec![mine], AttrSet::ALL)]);
    assert_eq!(joined(&core, 0, 0), Some(own));
    core.apply(vec![Intent::PastePage(0, page)]);
    assert_eq!(joined(&core, 0, 0), None);
    frames(&mut core, true, "the copies", idle);
}

#[test]
fn a_cut_tile_brings_its_keys_to_another_session_only_where_they_are_free() {
    use bubble_project::BindingSource as B;
    let key = |k: &str| B::Key { key: k.into(), modifiers: vec![] };
    for case in ["free", "a tile's", "step to next", "a copy of the session"] {
        let (mut core, dir) = core();
        let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1), ("Bed.wav", 2)]);
        let id = core.lock().project().pages[0].cells[0].cart.id;
        core.lock().set_binding(id, key("KeyQ"), Action::Play);
        core.lock().save().unwrap();
        let clip = core.lock().cut_cart(id).unwrap();
        if case == "a copy of the session" {
            // The same ids; there the key was given to the other tile as well.
            let b = open_session(&mut core, dir.path(), "B", &[]);
            let mut p = bubble_project::io::load(&a).unwrap();
            let other = p.pages[0].cells[1].cart.id;
            p.bindings[0].targets = vec![other];
            p.pages[0].cells.remove(0);
            bubble_project::io::save(&mut p, &b).unwrap();
            core.lock().open(&b).unwrap();
        } else {
            open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
            let mine = core.lock().project().pages[0].cells[0].cart.id;
            match case {
                "a tile's" => core.lock().set_binding(mine, key("KeyQ"), Action::Play),
                "step to next" => {
                    core.lock().edit_settings(|s| s.step_to_next.play = vec![key("KeyQ")]);
                }
                _ => {}
            }
        }
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        let c = core.lock();
        let pasted = c.project().pages[0].cell(1, 1).unwrap().cart.id;
        assert_eq!(c.bindings_for(pasted).len(), usize::from(case == "free"), "{case}");
        assert!(c.project().bindings.iter().all(|b| b.targets.len() == 1), "{case}");
        drop(c);
        frames(&mut core, true, "the copy", idle);
    }
}

#[test]
fn a_cut_tile_brings_no_note_that_another_session_hears_in_another_way() {
    use bubble_project::{BindingSource as B, MidiChannel, MidiMessage as M};
    let midi = |device: &str, channel, message, number, threshold| B::Midi {
        device: device.into(),
        channel: MidiChannel(channel),
        message,
        number,
        threshold,
    };
    let note = |device, channel| midi(device, channel, M::NoteOn, 60, None);
    let cc = |threshold| midi("*", Some(1), M::Cc, 7, threshold);
    let key = |m: &[&str]| B::Key {
        key: "KeyQ".into(),
        modifiers: m.iter().map(|m| m.to_string()).collect(),
    };
    // (the tile's, the session's, whether the tile's comes along)
    for (its, theirs, comes) in [
        (note("Pad", Some(1)), note("*", Some(1)), false),
        (note("*", Some(1)), note("Pad", Some(1)), false),
        (note("Pad", Some(1)), note("Pad", None), false),
        (note("Pad", None), note("Pad", Some(2)), false),
        (note("Pad", Some(1)), midi("Pad", Some(1), M::NoteOff, 60, None), false),
        (cc(Some(64)), cc(Some(100)), false),
        (key(&["Ctrl", "Alt"]), key(&["Alt", "Ctrl"]), false),
        (note("Pad", Some(1)), note("Keys", Some(1)), true),
        (note("Pad", Some(1)), note("*", Some(2)), true),
        (note("*", None), midi("*", None, M::NoteOn, 61, None), true),
        (cc(None), midi("*", Some(1), M::NoteOn, 7, None), true),
        (key(&[]), key(&["Alt"]), true),
    ] {
        for step in [false, true] {
            let what = format!("{its:?} where {theirs:?} is used, step to next: {step}");
            let (mut core, dir) = core();
            open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
            let id = core.lock().project().pages[0].cells[0].cart.id;
            core.lock().set_binding(id, its.clone(), Action::Play);
            let clip = core.lock().cut_cart(id).unwrap();
            open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
            let mine = core.lock().project().pages[0].cells[0].cart.id;
            if step {
                core.lock().edit_settings(|s| s.step_to_next.play = vec![theirs.clone()]);
            } else {
                core.lock().set_binding(mine, theirs.clone(), Action::Play);
            }
            core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
            let c = core.lock();
            let pasted = c.project().pages[0].cell(1, 1).unwrap().cart.id;
            let has = c.bindings_for(pasted).len();
            // Step to next also keeps a note on any device and channel of the same name.
            if !(step && comes) {
                assert_eq!(has, usize::from(comes), "{what}");
            }
            drop(c);
            frames(&mut core, true, "the copy", idle);
        }
    }
}

#[test]
fn a_tile_cut_and_pasted_in_its_own_session_keeps_a_note_another_tile_hears_too() {
    use bubble_project::{BindingSource as B, MidiChannel, MidiMessage as M};
    let on = |device: &str| B::Midi {
        device: device.into(),
        channel: MidiChannel(None),
        message: M::NoteOn,
        number: 60,
        threshold: None,
    };
    let (mut core, dir) = core();
    open_session(&mut core, dir.path(), "A", &[("One.wav", 1), ("Two.wav", 2)]);
    let ids: Vec<_> = core.lock().project().carts().map(|(_, c)| c.cart.id).collect();
    core.lock().set_binding(ids[0], on("*"), Action::Play);
    core.lock().set_binding(ids[1], on("Pad"), Action::Play);
    let clip = core.lock().cut_cart(ids[0]).unwrap();
    core.apply(vec![Intent::ClearCell(0, 0, 0), Intent::Paste(0, 1, 1, clip)]);
    let c = core.lock();
    let pasted = c.project().pages[0].cell(1, 1).unwrap().cart.id;
    assert_eq!(c.bindings_for(pasted).len(), 1);
}

#[test]
fn a_save_as_before_during_or_after_the_copy_of_a_paste_has_its_audio() {
    for way in ["paste first", "save as first", "copy cancelled"] {
        let (mut core, dir, clip, [a, b], hold) = from_a_to_b();
        let save_as = |core: &mut Core| {
            core.begin_new_session(String::new(), AfterCreate::SaveAs);
            save_there(core, dir.path());
        };
        let paste = Intent::Paste(0, 1, 1, clip);
        if way == "save as first" {
            save_as(&mut core);
            // Its own files are being copied.
            frames(&mut core, true, way, |c| c.job.is_some() && !c.has_unapplied_work());
            core.apply(vec![paste]);
        } else {
            core.apply(vec![paste]);
            if way == "copy cancelled" {
                core.cancel_job();
                arrived(&mut core, &hold);
            }
            save_as(&mut core);
        }
        hold.store(false, Relaxed);
        let new = kept(dir.path());
        frames(&mut core, true, way, |c| {
            idle(c) && c.saves.is_empty() && c.lock().path() == Some(new.as_path())
        });
        assert!(core.prompts.error.is_none(), "{way}: {:?}", core.prompts.error);
        let file = plays(&core, 1, 1).unwrap();
        assert!(file.starts_with(new.parent().unwrap()), "{way}: {file:?}");
        assert_eq!(std::fs::read(&file).unwrap(), sound(1), "{way}");
        assert!(core.lock().project().assets.iter().all(|a| !a.pasted), "{way}");
        // Whole without the other two.
        core.lock().save().unwrap();
        for old in [&a, &b] {
            std::fs::remove_dir_all(old.parent().unwrap()).unwrap();
        }
        core.lock().open(&new).unwrap();
        assert_eq!(plays(&core, 1, 1), Some(file), "{way}");
        assert!(plays(&core, 0, 0).is_some(), "{way}");
    }
}

#[test]
fn a_pasted_file_that_cannot_be_copied_is_said_and_tried_again_later() {
    // One that cannot be written (as on a full disk), and one Bubble cannot play.
    for way in ["no room", "unsupported"] {
        let (mut core, dir) = core();
        let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
        let file = a.parent().unwrap().join("Audio").join("Sting.wav");
        if way == "unsupported" {
            std::fs::write(&file, b"no audio at all").unwrap();
            let mut p = bubble_project::io::load(&a).unwrap();
            let print = bubble_project::fingerprint::fingerprint_file(&file).unwrap();
            p.assets[0].fingerprint = Some(print);
            bubble_project::io::save(&mut p, &a).unwrap();
            core.lock().open(&a).unwrap();
        }
        let clip = copied(&core, 0, 0);
        let b = open_session(&mut core, dir.path(), "B", &[]);
        let folder = b.parent().unwrap().join("Audio");
        if way == "no room" {
            std::fs::remove_dir(&folder).unwrap();
            std::fs::write(&folder, b"in the way").unwrap();
        }
        core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
        frames(&mut core, true, "the copy", idle);
        let said = core.prompts.error.take().expect("not said");
        assert!(said.starts_with("Some files could not be copied:\n"), "{way}: {said}");
        let named = if way == "unsupported" { "Sting.wav: " } else { "Audio: " };
        assert!(said.contains(named) && said.lines().count() == 2, "{way}: {said}");
        // The tile stays, on the original, and nothing half-made is left.
        assert_eq!(plays(&core, 1, 1), Some(file.clone()), "{way}");
        if way == "unsupported" {
            assert!(audio(&b).is_empty(), "{:?}", audio(&b));
            continue;
        }
        std::fs::remove_file(&folder).unwrap();
        core.lock().save().unwrap();
        core.start_open(b.clone(), false);
        frames(&mut core, true, "the session", |c| c.opening.is_none());
        loaded(&mut core);
        core.collect_when_idle();
        frames(&mut core, true, "the copy", idle);
        assert_eq!(plays(&core, 1, 1), Some(folder.join("Sting.wav")));
    }
}

/// Whether Paste tile can be chosen in the menus.
fn can_choose_paste(core: &Core) -> bool {
    use crate::menu::{Cmd, Item, MenuState, build};
    let st = MenuState { edit_mode: true, selected: None, paste_target: Some((0, 3, 3)) };
    let menu = build(core, &core.snapshot(), &st);
    let mut items = menu.tops.iter().flat_map(|t| &t.items);
    items
        .find_map(|i| match i {
            Item::Action { cmd: Cmd::Paste, enabled, .. } => Some(*enabled),
            _ => None,
        })
        .unwrap()
}

#[test]
fn a_cut_stop_group_button_waits_on_the_clipboard_for_its_own_session() {
    use bubble_project::Control;
    let (mut core, dir) = core();
    assert!(!can_choose_paste(&core));
    let a = open_session(&mut core, dir.path(), "A", &[("Sting.wav", 1)]);
    let group = core.lock().project().groups[0].id;
    let key = bubble_project::BindingSource::Key { key: "KeyQ".into(), modifiers: vec![] };
    let id = core.lock().create_control(0, 1, 0, Control::StopGroup, Some(group)).unwrap();
    core.lock().set_binding(id, key, Action::Play);
    let clip = core.lock().cut_cart(id);
    core.clipboard = clip;
    core.apply(vec![Intent::ClearCell(0, 1, 0)]);
    assert!(can_choose_paste(&core));
    // Undo in its own session brings it back, as any cut tile.
    core.apply(vec![Intent::Undo]);
    assert!(core.lock().project().cart(id).is_some());
    core.apply(vec![Intent::Redo]);
    core.lock().save().unwrap();
    // Another session takes nothing, and has nothing to save or undo for it.
    open_session(&mut core, dir.path(), "B", &[("Mine.wav", 3)]);
    let before = core.lock().project().clone();
    let undo = core.lock().undo_len();
    assert!(!can_choose_paste(&core));
    core.apply(vec![Intent::Paste(0, 0, 0, core.paste_clip().unwrap())]);
    assert_eq!(core.lock().project(), &before);
    assert_eq!(core.lock().undo_len(), undo);
    assert!(!core.lock().is_dirty());
    assert!(core.prompts.error.is_none());
    // It is still there to be pasted back, with its group and its key.
    core.lock().open(&a).unwrap();
    assert!(can_choose_paste(&core));
    core.apply(vec![Intent::Paste(0, 2, 0, core.paste_clip().unwrap())]);
    let c = core.lock();
    let back = &c.project().pages[0].cell(2, 0).unwrap().cart;
    assert_eq!((back.control, back.group), (Some(Control::StopGroup), Some(group)));
    assert_eq!(c.bindings_for(back.id).len(), 1);
}

#[test]
fn a_pasted_file_replaced_while_what_was_found_waits_is_never_taken_for_it() {
    use super::collecting::{finished, look, look_ended};
    let (mut core, _dir, clip, [a, b], hold) = from_a_to_b();
    core.apply(vec![Intent::Paste(0, 1, 1, clip)]);
    core.cancel_job();
    arrived(&mut core, &hold);
    let theirs = a.parent().unwrap().join("Audio").join("Sting.wav");
    assert_eq!(plays(&core, 1, 1), Some(theirs.clone()));
    // Looked for as when the session is opened again, and found; then it is replaced.
    let looks = look(&mut core);
    looks.let_go();
    look_ended(&looks);
    std::fs::write(&theirs, sound(9)).unwrap();
    finished(&mut core);
    assert_eq!(plays(&core, 1, 1), None, "it plays the other file");
    assert!(core.lock().project().assets.iter().any(|a| a.pasted), "taken as brought");
    // The right one is back: collected the next time.
    std::fs::write(&theirs, sound(1)).unwrap();
    look(&mut core).let_go();
    finished(&mut core);
    let file = plays(&core, 1, 1).expect("not found again");
    assert!(file.starts_with(b.parent().unwrap()));
    assert_eq!(std::fs::read(file).unwrap(), sound(1));
}
