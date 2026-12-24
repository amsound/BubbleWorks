//! Files to convert to WAV are looked for on a helper thread, and converted.

use super::leaving::{frame, idle};
use super::*;
use std::sync::atomic::Ordering::Relaxed;

/// A sound that is converted: at neither rate the engine runs at.
fn other_rate(dir: &Path, name: &str) -> PathBuf {
    let file = dir.join(name);
    std::fs::write(&file, crate::testutil::wav_bytes_channels(3200, 32_000, 2)).unwrap();
    file
}

/// Session `name`, open and set to convert, with `names` in its Audio folder on its first
/// tiles.
fn converts(core: &mut Core, dir: &Path, name: &str, names: &[&str]) -> (PathBuf, Vec<PathBuf>) {
    let file = bubble_project::session::create_session_folder(dir, name).unwrap();
    let mut session = Controller::new_project(name);
    session.settings.convert_to_wav = true;
    bubble_project::io::save(&mut session, &file).unwrap();
    core.lock().open(&file).unwrap();
    let audio = file.with_file_name("Audio");
    let files: Vec<_> = names.iter().map(|n| other_rate(&audio, n)).collect();
    for (i, f) in files.iter().enumerate() {
        core.lock().assign_file(0, 0, i as u16, f).unwrap();
    }
    core.lock().save().unwrap();
    (file, files)
}

/// Has the session looked over, on a disk that does not answer.
fn look(core: &mut Core, ask: bool) -> Hold {
    let hold = Hold::held();
    core.wav_hold = hold.clone();
    core.want_wav_check(ask);
    let t = Instant::now();
    core.wav_check_when_idle();
    assert!(t.elapsed() < Duration::from_secs(5), "the interface waited for the disk");
    assert!(core.wav_look.is_some() && core.wav_check.is_none());
    hold
}

/// How many looks `hold` has or had waiting: the test and the core have it too.
fn looks(hold: &Hold) -> usize {
    Arc::strong_count(&hold.0) - 2
}

/// What the interface does each frame, until `done`.
pub(super) fn looked_over(core: &mut Core, mut done: impl FnMut(&Core) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(core) {
        assert!(Instant::now() < end, "never looked over");
        core.wav_check_when_idle();
        frame(core, true);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn finished(core: &mut Core) {
    looked_over(core, |c| idle(c) && c.wav_check.is_none() && c.wav_look.is_none());
}

/// The names of the files the session plays.
fn plays(core: &Core) -> Vec<String> {
    let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<_> = core.asset_files().iter().map(|(_, p)| name(p)).collect();
    names.sort();
    names
}

#[test]
fn a_disk_that_does_not_answer_holds_nothing_up_and_the_files_are_converted_when_it_does() {
    let (mut core, dir) = core();
    let (file, _) = converts(&mut core, dir.path(), "Show", &["a.wav", "b.wav"]);
    let hold = look(&mut core, false);
    // Asked for again and again: one look at a time.
    for _ in 0..5 {
        core.want_wav_check(false);
        core.wav_check_when_idle();
        frame(&mut core, true);
    }
    assert_eq!(looks(&hold), 1);
    // Nothing waits for it, and the session is free.
    assert!(!core.has_jobs() && core.waited_job().is_none() && !core.has_unapplied_work());
    assert!(!core.work_coming() && !core.change_under_way());
    assert!(core.ctrl.try_lock().is_ok(), "the session is locked meanwhile");
    core.apply(vec![Intent::AddPage, Intent::Save]);
    looked_over(&mut core, |c| c.saves.is_empty() && !c.lock().is_dirty());
    assert_eq!(bubble_project::io::load(&file).unwrap().pages.len(), 2);
    // Nor does leaving: nothing to save, so only that is asked.
    let snap = core.snapshot();
    core.request(PendingAction::New, &snap, &mut Vec::new());
    assert!(matches!(core.prompts.confirm_change, Some(PendingAction::New)));
    // Found while that is asked: not converted under the question.
    hold.let_go();
    let end = Instant::now() + Duration::from_secs(20);
    while looks(&hold) > 0 {
        assert!(Instant::now() < end, "the look never ends");
        std::thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..5 {
        core.wav_check_when_idle();
        frame(&mut core, true);
    }
    assert!(!core.has_jobs() && core.jobs_started == 0, "converting under the question");
    core.prompts.confirm_change = None;
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k.wav", "b 48k.wav"]);
}

#[test]
fn a_tile_given_another_file_while_they_are_looked_over_keeps_it() {
    let (mut core, dir) = core();
    let (file, files) = converts(&mut core, dir.path(), "Show", &["a.wav", "b.wav", "c.wav"]);
    let hold = look(&mut core, false);
    let other = other_rate(&file.with_file_name("Audio"), "other.wav");
    let of = |core: &Core, p: &Path| core.asset_files().iter().find(|(_, f)| f == p).unwrap().0;
    let a = of(&core, &files[0]);
    core.lock().relink(a, &other).unwrap();
    // And one deleted.
    core.lock().clear_cell(0, 0, 1);
    hold.let_go();
    looked_over(&mut core, |c| c.has_jobs());
    finished(&mut core);
    let c = core.lock();
    let asset = |col| c.project().pages[0].cell(0, col).and_then(|x| x.cart.asset);
    let name = |id| c.project().asset(id).unwrap().path.clone();
    assert!(name(asset(0).unwrap()).ends_with("other 48k.wav"));
    assert!(name(asset(2).unwrap()).ends_with("c 48k.wav"));
    assert_eq!(asset(1), None);
    drop(c);
    assert!(!file.with_file_name("Audio").join("a 48k.wav").exists(), "the file it had");
}

#[test]
fn another_session_does_not_wait_for_the_last_ones_look_nor_get_its_files() {
    let (mut core, dir) = core();
    let (a, _) = converts(&mut core, dir.path(), "A", &["a.wav"]);
    let stuck = look(&mut core, false);
    core.wav_hold = Hold::default();
    converts(&mut core, dir.path(), "B", &["b.wav"]);
    core.want_wav_check(false);
    finished(&mut core);
    assert_eq!(plays(&core), ["b 48k.wav"]);
    let jobs = core.jobs_started;
    stuck.let_go();
    for _ in 0..50 {
        core.wav_check_when_idle();
        frame(&mut core, true);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!((core.jobs_started, plays(&core)), (jobs, vec!["b 48k.wav".to_string()]));
    assert!(!a.with_file_name("Audio").join("a 48k.wav").exists());
}

#[test]
fn files_found_are_not_converted_once_that_is_switched_off() {
    let (mut core, dir) = core();
    converts(&mut core, dir.path(), "Show", &["a.wav"]);
    let hold = look(&mut core, false);
    core.lock().edit_settings(|s| s.convert_to_wav = false);
    hold.let_go();
    finished(&mut core);
    assert_eq!((core.jobs_started, plays(&core)), (0, vec!["a.wav".to_string()]));
}

#[test]
fn files_found_for_another_rate_or_folder_are_looked_over_again() {
    for what in ["rate", "folder"] {
        let (mut core, dir) = core();
        converts(&mut core, dir.path(), "Show", &["a.wav"]);
        let hold = look(&mut core, true);
        // Another look, which waits: it is due once the first has ended.
        let next = Hold::held();
        core.wav_hold = next.clone();
        match what {
            "rate" => core.prefs.sample_rate = 44_100,
            _ => {
                let to = bubble_project::session::create_session_folder(dir.path(), "New").unwrap();
                let (a, from) = core.asset_files().remove(0);
                let copy = to.with_file_name("Audio").join("a.wav");
                std::fs::copy(from, &copy).unwrap();
                let of = core.lock().project_shared();
                // (The session keeps its number, and the file its place in the folder.)
                let session = core.lock().session_no();
                core.apply(vec![Intent::SaveAsWith(to.clone(), vec![(a, copy)], of)]);
                looked_over(&mut core, |c| idle(c) && c.lock().path() == Some(&*to));
                assert_eq!(core.lock().session_no(), session);
            }
        }
        hold.let_go();
        looked_over(&mut core, |_| looks(&next) == 1);
        assert!(core.prompts.convert_offer.is_none(), "{what}: offered what was found before");
        next.let_go();
        looked_over(&mut core, |c| c.prompts.convert_offer.is_some());
        assert_eq!(core.jobs_started, 0, "{what}: it is offered first");
    }
}

#[test]
fn a_look_for_files_to_convert_that_breaks_off_holds_nothing_up() {
    let (mut core, dir) = core();
    converts(&mut core, dir.path(), "Show", &["a.wav"]);
    look(&mut core, false).break_it();
    finished(&mut core);
    assert_eq!(core.jobs_started, 0);
    look(&mut core, false).let_go();
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k.wav"]);
}

#[test]
fn a_drive_that_fails_before_what_was_found_is_converted_holds_nothing_up() {
    let (mut core, dir) = core();
    let (file, _) = converts(&mut core, dir.path(), "Show", &["a.wav", "b.wav"]);
    let was = core.lock().project_shared();
    let looked_up = core.looked_up.load(Relaxed);
    core.want_wav_check(true);
    looked_over(&mut core, |c| c.prompts.convert_offer.is_some());
    // The drive is gone.
    let audio = file.with_file_name("Audio");
    std::fs::rename(&audio, file.with_file_name("Gone")).unwrap();
    let files = core.prompts.convert_offer.take().unwrap();
    core.start_conversion(files);
    assert!(core.has_jobs());
    let on_it = core.looked_up.load(Relaxed) - looked_up;
    assert_eq!(on_it, 0, "the files are looked up on the interface thread");
    finished(&mut core);
    // Said when nothing plays, and the tiles keep their files.
    assert_eq!(core.prompts.error, None);
    let (short, _) = core.prompts.held.take().expect("not said");
    assert_eq!(short, "Some files could not be converted to WAV");
    assert!(core.lock().project().assets == was.assets && !core.lock().is_dirty());
}

#[test]
fn files_found_are_not_converted_into_another_session() {
    for same_file in [false, true] {
        let (mut core, dir) = core();
        let (a, _) = converts(&mut core, dir.path(), "A", &["a.wav"]);
        core.want_wav_check(true);
        looked_over(&mut core, |c| c.prompts.convert_offer.is_some());
        let files = core.prompts.convert_offer.take().unwrap();
        // (Read again, as from a backup, its folder and tiles are the same.)
        match same_file {
            true => core.lock().open(&a).map(|_| ()).unwrap(),
            false => _ = converts(&mut core, dir.path(), "B", &["b.wav"]),
        }
        core.start_conversion(files);
        assert!(!core.has_jobs() && core.wav_check == Some(true), "{same_file}");
    }
}

#[test]
fn a_file_put_on_a_tile_after_the_look_is_not_taken_for_a_conversion() {
    let (mut core, dir) = core();
    let (_, files) = converts(&mut core, dir.path(), "Show", &["a.wav"]);
    core.want_wav_check(true);
    looked_over(&mut core, |c| c.prompts.convert_offer.is_some());
    let found = core.prompts.convert_offer.take().unwrap();
    // As the WAV made from the other would be called, and like it but for what is heard.
    let own = files[0].with_file_name("a 48k.wav");
    bubble_engine::loader::convert_to_wav(&files[0], &own, 48_000).unwrap();
    core.lock().assign_file(0, 0, 1, &own).unwrap();
    core.start_conversion(found);
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k (2).wav", "a 48k.wav"]);
}

#[test]
fn what_undo_brings_back_after_the_look_is_converted_too() {
    for (what, redo) in [("tile", false), ("setting", false), ("tile", true)] {
        let (mut core, dir) = core();
        converts(&mut core, dir.path(), "Show", &["a.wav", "b.wav"]);
        let change = |core: &mut Core| match what {
            "tile" => core.lock().clear_cell(0, 0, 0),
            _ => core.lock().edit_settings(|s| s.convert_to_wav = false),
        };
        if redo {
            // A tile that comes by Redo.
            while core.lock().undo() {}
            assert!(plays(&core).is_empty());
        }
        let hold = look(&mut core, false);
        if !redo {
            change(&mut core);
        }
        hold.let_go();
        finished(&mut core);
        assert_eq!(plays(&core).contains(&"a.wav".into()), what == "setting", "{what}, {redo}");
        match redo {
            true => core.apply(vec![Intent::Redo, Intent::Redo]),
            false => core.apply(vec![Intent::Undo]),
        }
        looked_over(&mut core, |c| c.wav_check.is_none() && c.wav_look.is_none());
        if let Some(files) = core.prompts.convert_offer.take() {
            core.start_conversion(files);
        }
        finished(&mut core);
        assert_eq!(plays(&core), ["a 48k.wav", "b 48k.wav"], "{what}, {redo}");
        // It is done, and undoing and redoing something else looks no further.
        core.apply(vec![Intent::AddPage, Intent::Undo, Intent::Redo]);
        assert!(core.wav_check.is_none(), "{what}, {redo}");
    }
}

#[test]
fn the_file_tile_setup_gives_back_is_converted_too() {
    let (mut core, dir) = core();
    let (file, _) = converts(&mut core, dir.path(), "Show", &["a.wav"]);
    let tile = core.lock().project().pages[0].cell(0, 0).unwrap().cart.id;
    core.tile_setup_opened(tile);
    let other = other_rate(&file.with_file_name("Audio"), "other.wav");
    core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![other])]);
    looked_over(&mut core, |c| !c.has_unapplied_work());
    core.want_wav_check(false);
    finished(&mut core);
    assert_eq!(plays(&core), ["other 48k.wav"]);
    let setup = core.tile_setup.clone().unwrap();
    let left = core.cancel_tile_setup(&setup);
    core.apply(left.into_iter().collect());
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k.wav"]);
}

#[test]
fn a_look_for_files_to_convert_that_takes_long_is_logged_once() {
    let line = "looking for files to convert: not finished after 30 s";
    keep_log();
    let (mut core, dir) = core();
    converts(&mut core, dir.path(), "Show", &["a.wav"]);
    let before = Instant::now();
    let mut hold = look(&mut core, false);
    let at = core.wav_look.as_ref().unwrap().tell_at.unwrap();
    let due = Duration::from_secs(30);
    assert!((before + due..=Instant::now() + due).contains(&at));
    core.wav_check_when_idle();
    assert_eq!(logged(line), 0, "logged at once");
    for looks in 1..=2 {
        core.wav_look.as_mut().unwrap().tell_at = Some(Instant::now());
        for _ in 0..3 {
            core.wav_check_when_idle();
        }
        assert_eq!(logged(line), looks);
        // The next one is told of again.
        hold.let_go();
        finished(&mut core);
        hold = look(&mut core, false);
    }
    // One that has ended, and waits for a question to be answered, is not.
    core.prompts.confirm_discard = Some(PendingAction::New);
    hold.let_go();
    let end = Instant::now() + Duration::from_secs(20);
    while !core.wav_look.as_ref().unwrap().ended() {
        assert!(Instant::now() < end, "the look never ends");
        std::thread::sleep(Duration::from_millis(2));
    }
    core.wav_look.as_mut().unwrap().tell_at = Some(Instant::now());
    core.wav_check_when_idle();
    assert_eq!(logged(line), 2);
}

/// Cuts the first tile, or its page's tiles, while the files are looked over, and pastes
/// what was cut once that is done.
fn cut_and_pasted(page: bool) {
    let (mut core, dir) = core();
    converts(&mut core, dir.path(), "Show", &["a.wav"]);
    let hold = look(&mut core, false);
    let paste = {
        let mut c = core.lock();
        let tile = c.project().pages[0].cell(0, 0).unwrap().cart.id;
        let paste = match page {
            true => Intent::PastePage(0, c.copy_page(0).unwrap()),
            false => Intent::Paste(0, 1, 1, c.copy_cart(tile).unwrap()),
        };
        c.clear_cell(0, 0, 0);
        paste
    };
    hold.let_go();
    finished(&mut core);
    assert!(plays(&core).is_empty());
    core.apply(vec![paste]);
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k.wav"]);
}

#[test]
fn a_tile_cut_during_the_look_and_pasted_back_is_converted() {
    cut_and_pasted(false);
}

#[test]
fn a_page_cut_during_the_look_and_pasted_back_is_converted() {
    cut_and_pasted(true);
}

/// Opened by nobody until what is given back is dropped.
#[cfg(windows)]
fn locked(file: &Path) -> impl Drop + use<> {
    use std::os::windows::fs::OpenOptionsExt;
    struct Held(Option<std::fs::File>);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.take();
        }
    }
    // (Not while something still reads it.)
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match std::fs::OpenOptions::new().read(true).share_mode(0).open(file) {
            Ok(f) => return Held(Some(f)),
            Err(e) => assert!(Instant::now() < end, "never free: {e}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Opened by nobody until what is given back is dropped.
#[cfg(unix)]
fn locked(file: &Path) -> impl Drop + use<> {
    use std::os::unix::fs::PermissionsExt;
    struct Closed(PathBuf);
    impl Drop for Closed {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, PermissionsExt::from_mode(0o600));
        }
    }
    std::fs::set_permissions(file, PermissionsExt::from_mode(0o000)).unwrap();
    Closed(file.to_path_buf())
}

#[test]
fn files_that_cannot_be_opened_are_left_out_and_logged_once() {
    let line = "looking for files to convert: 2 files could not be opened and were left out";
    keep_log();
    let (mut core, dir) = core();
    let (_, files) = converts(&mut core, dir.path(), "Show", &["a.wav", "b.wav", "c.wav"]);
    let held = [locked(&files[0]), locked(&files[1])];
    core.want_wav_check(true);
    looked_over(&mut core, |c| c.prompts.convert_offer.is_some());
    for _ in 0..3 {
        core.wav_check_when_idle();
    }
    assert_eq!(logged(line), 1);
    let found = core.prompts.convert_offer.take().unwrap();
    core.start_conversion(found);
    looked_over(&mut core, |c| c.job.is_none() && idle(c));
    drop(held);
    assert!(core.prompts.held.is_none(), "said to have failed");
    assert_eq!(plays(&core), ["a.wav", "b.wav", "c 48k.wav"]);
    // Once they can be, they are.
    core.want_wav_check(false);
    finished(&mut core);
    assert_eq!(plays(&core), ["a 48k.wav", "b 48k.wav", "c 48k.wav"]);
    assert_eq!(logged(line), 1);
}
