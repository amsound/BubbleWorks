//! Audio outside the session's folder is looked for on a helper thread, and copied in.

use super::super::cleanup::UnusedState;
use super::leaving::{agree, create_there, frame, idle, silence};
use super::*;

/// Session `name`, open, with a tile that plays `outside.wav` from `dir`; what looks for such
/// files waits.
fn with_outside(core: &mut Core, dir: &Path, name: &str) -> (PathBuf, Hold) {
    let file = bubble_project::session::create_session_folder(dir, name).unwrap();
    bubble_project::io::save(&mut Controller::new_project(name), &file).unwrap();
    core.lock().open(&file).unwrap();
    let sound = dir.join("outside.wav");
    std::fs::write(&sound, silence()).unwrap();
    assert!(core.lock().assign_files(0, 0, 0, &[sound]).iter().all(Result::is_ok));
    core.lock().save().unwrap();
    (file, look(core))
}

/// Has the session looked over, as after opening it, on a disk that does not answer.
pub(super) fn look(core: &mut Core) -> Hold {
    let hold = Hold::held();
    core.outside_hold = hold.clone();
    core.want_collect = true;
    let t = Instant::now();
    core.collect_when_idle();
    assert!(t.elapsed() < Duration::from_secs(5), "the interface waited for the disk");
    assert!(core.looking_outside());
    hold
}

/// What the interface does each frame, until `done`.
fn until(core: &mut Core, what: &str, mut done: impl FnMut(&Core) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(core) {
        assert!(Instant::now() < end, "never: {what}");
        frame(core, true);
        core.collect_when_idle();
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits for the look that `hold` held: only the test and the core have it then.
pub(super) fn look_ended(hold: &Hold) {
    let end = Instant::now() + Duration::from_secs(20);
    while Arc::strong_count(&hold.0) > 2 {
        assert!(Instant::now() < end, "the look never ends");
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn finished(core: &mut Core) {
    until(core, "the end", |c| idle(c) && !c.want_collect);
}

/// The files in the session's Audio folder.
fn audio(file: &Path) -> Vec<String> {
    let dir = std::fs::read_dir(file.parent().unwrap().join("Audio")).unwrap();
    let names = dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

/// The one file the session plays.
fn plays(core: &Core) -> PathBuf {
    let files = core.asset_files();
    assert_eq!(files.len(), 1, "{files:?}");
    files[0].1.clone()
}

fn busy(core: &mut Core) -> Option<String> {
    let snap = core.snapshot();
    // (Not the audio being prepared.)
    core.job.as_ref()?;
    core.busy(&snap).map(|b| b.text)
}

#[test]
fn a_disk_that_does_not_answer_holds_nothing_up_and_the_audio_is_collected_when_it_does() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    for _ in 0..5 {
        frame(&mut core, true);
        core.collect_when_idle();
    }
    // Nothing is said, waited for or asked about, and the session is free.
    assert_eq!(busy(&mut core), None);
    assert!(!core.has_jobs() && core.waited_job().is_none());
    assert!(!core.work_coming() && !core.change_under_way());
    assert!(core.ctrl.try_lock().is_ok(), "the session is locked meanwhile");
    // It can be edited and saved.
    core.apply(vec![Intent::AddPage, Intent::Save]);
    until(&mut core, "the save", |c| c.saves.is_empty() && !c.lock().is_dirty());
    assert_eq!(bubble_project::io::load(&file).unwrap().pages.len(), 2);
    assert!(core.looking_outside() && audio(&file).is_empty());

    hold.let_go();
    let mut said = None;
    until(&mut core, "the copy", |c| {
        said = said.take().or(c.job.as_ref().map(|j| j.label.clone()));
        idle(c)
    });
    assert_eq!(said.as_deref(), Some("Collecting 1 file into the session…"));
    assert_eq!(audio(&file), ["outside.wav"]);
    assert!(plays(&core).starts_with(file.parent().unwrap()));
}

#[test]
fn with_nothing_to_copy_no_job_starts() {
    let (mut core, dir) = core();
    let (_, hold) = with_outside(&mut core, dir.path(), "Show");
    hold.let_go();
    finished(&mut core);
    let jobs = core.jobs_started;
    assert_eq!(jobs, 1);
    look(&mut core).let_go();
    finished(&mut core);
    assert_eq!(core.jobs_started, jobs);
}

#[test]
fn another_session_does_not_wait_for_the_last_ones_disk_nor_get_its_files() {
    let (mut core, dir) = core();
    let (a, stuck) = with_outside(&mut core, dir.path(), "A");
    let b = bubble_project::session::create_session_folder(dir.path(), "B").unwrap();
    let mut p = core.lock().project().clone();
    let other = dir.path().join("other.wav");
    std::fs::write(&other, silence()).unwrap();
    // The very same tile and asset, as in a copy of the session, with another file.
    p.assets[0].path = other.to_string_lossy().into_owned();
    p.assets[0].absolute_hint = None;
    bubble_project::io::save(&mut p, &b).unwrap();
    core.outside_hold = Hold::default();
    core.start_open(b.clone(), false);
    until(&mut core, "the session", |c| c.opening.is_none());
    finished(&mut core);
    assert_eq!(audio(&b), ["other.wav"]);
    stuck.let_go();
    look(&mut core).let_go();
    finished(&mut core);
    assert_eq!((audio(&a), audio(&b)), (vec![], vec!["other.wav".to_string()]));
    assert!(plays(&core).ends_with("other.wav"));
}

#[test]
fn what_changed_while_the_disk_was_slow_counts() {
    for way in ["deleted", "deleted and undone", "another file", "saved elsewhere"] {
        let (mut core, dir) = core();
        let (file, hold) = with_outside(&mut core, dir.path(), "Show");
        let mut at = file.clone();
        match way {
            "deleted" => core.apply(vec![Intent::ClearCell(0, 0, 0)]),
            "deleted and undone" => core.apply(vec![Intent::ClearCell(0, 0, 0), Intent::Undo]),
            "another file" => {
                let second = dir.path().join("second.wav");
                std::fs::write(&second, silence()).unwrap();
                let asset = core.lock().project().assets[0].id;
                core.apply(vec![Intent::Relink(asset, second)]);
                core.settle(Duration::from_secs(5));
                // Not what is asked for again after it: found out from the session.
                core.want_collect = false;
            }
            _ => {
                at = bubble_project::session::create_session_folder(dir.path(), "New").unwrap();
                core.lock().save_as(&at).unwrap();
            }
        }
        core.outside_hold = Hold::default();
        hold.let_go();
        finished(&mut core);
        let want: &[&str] = match way {
            "deleted" => &[],
            "another file" => &["second.wav"],
            _ => &["outside.wav"],
        };
        assert_eq!(audio(&at), want, "{way}");
        if at != file {
            assert!(audio(&file).is_empty(), "copied into the folder it left");
        }
        if way != "deleted" {
            assert!(plays(&core).starts_with(at.parent().unwrap()), "{way}");
        }
        assert!(core.prompts.error.is_none(), "{way}: {:?}", core.prompts.error);
    }
}

#[test]
fn files_dropped_while_the_disk_is_slow_come_first_and_the_rest_after() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    let gate = core.cleanup.gate.clone();
    gate.store(true, Ordering::Relaxed);
    let mine = dir.path().join("mine.wav");
    std::fs::write(&mine, silence()).unwrap();
    core.assign_into_session(0, 2, 2, vec![mine]);
    let first = core.job.as_ref().expect("it waits for the look").label.clone();
    // The look ends meanwhile: its turn is after the job.
    hold.let_go();
    for _ in 0..5 {
        frame(&mut core, true);
        core.collect_when_idle();
    }
    assert_eq!(core.job.as_ref().map(|j| j.label.clone()), Some(first));
    gate.store(false, Ordering::Relaxed);
    finished(&mut core);
    assert_eq!(audio(&file), ["mine.wav", "outside.wav"]);
    let folder = file.parent().unwrap();
    assert!(core.asset_files().iter().all(|(_, p)| p.starts_with(folder)));
}

#[test]
fn clean_up_and_converting_wait_for_the_look() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    std::fs::write(file.parent().unwrap().join("Audio").join("unused.wav"), silence()).unwrap();
    core.wav_check = Some(false);
    // (Long enough for a count that did not wait.)
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(2));
        frame(&mut core, true);
        core.wav_check_when_idle();
        core.poll_unused(true);
        core.collect_when_idle();
    }
    assert_eq!(core.cleanup.state, Some(UnusedState::Counting), "it is offered");
    assert_eq!(core.wav_check, Some(false), "looked for files to convert");
    hold.let_go();
    finished(&mut core);
    let end = Instant::now() + Duration::from_secs(20);
    while core.cleanup.state == Some(UnusedState::Counting) {
        assert!(Instant::now() < end, "never counted");
        core.poll_unused(true);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_new_session_named_while_the_disk_was_slow_is_made_without_another_question() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    agree(&mut core, PendingAction::New);
    assert!(core.prompts.new_session.is_some(), "no panel");
    // The look ends while the panel is up; its answer is taken once the panel has gone.
    hold.let_go();
    look_ended(&hold);
    for _ in 0..5 {
        frame(&mut core, true);
        core.collect_when_idle();
    }
    assert!(core.job.is_none());
    let intents = create_there(&mut core, dir.path());
    core.apply(intents);
    assert!(core.prompts.confirm_discard.is_none() && core.prompts.confirm_change.is_none());
    until(&mut core, "the session", |c| c.lock().path() != Some(&file) && c.opening.is_none());
    finished(&mut core);
    assert!(audio(&file).is_empty());
}

#[test]
fn a_save_as_under_way_as_the_look_ends_keeps_its_own_copies() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    let new = bubble_project::session::create_session_folder(dir.path(), "New").unwrap();
    let copy = new.parent().unwrap().join("Audio").join("outside.wav");
    std::fs::write(&copy, silence()).unwrap();
    let asset = core.lock().project().assets[0].id;
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    let to = new.clone();
    core.start_job("Copying…".into(), move |_| {
        JobResult::SavedAs(to, vec![(asset, copy)], Vec::new())
    });
    let jobs = core.jobs_started;
    hold.let_go();
    look_ended(&hold);
    // Copied, but not saved there yet.
    until(&mut core, "the copies", |c| c.is_preparing());
    for _ in 0..5 {
        frame(&mut core, true);
        core.collect_when_idle();
    }
    assert_eq!(core.jobs_started, jobs, "collected into the folder being left");
    go.send(()).unwrap();
    finished(&mut core);
    assert_eq!(core.lock().path(), Some(new.as_path()));
    assert!(plays(&core).starts_with(new.parent().unwrap()));
    assert!(audio(&file).is_empty());
}

/// Locate gives a tile another file while its first one is copied or converted: what was
/// made of the first is not the tile's any more.
#[test]
fn what_was_made_of_a_file_is_not_used_once_the_tile_has_another() {
    for job in ["converted", "collected", "saved as"] {
        // Before it is done, or before what it made is in the session.
        for late in [false, true] {
            let (mut core, dir) = core();
            let show = bubble_project::session::create_session_folder(dir.path(), "Show").unwrap();
            bubble_project::io::save(&mut Controller::new_project("Show"), &show).unwrap();
            core.lock().open(&show).unwrap();
            let new = bubble_project::session::create_session_folder(dir.path(), "New").unwrap();
            let file = |of: &Path, name: &str, frames: u32| {
                let f = of.parent().unwrap().join("Audio").join(name);
                std::fs::write(&f, crate::testutil::wav_bytes_channels(frames, 48_000, 2)).unwrap();
                f
            };
            let (a, b) = (file(&show, "Caf\u{e9}.wav", 4800), file(&show, "b.wav", 9600));
            let made = file(if job == "saved as" { &new } else { &show }, "made.wav", 4800);
            let tile = core.lock().assign_file(0, 0, 0, &a).unwrap();
            let trim = Some(bubble_project::Trim { in_frames: 480, out_frames: 960 });
            core.lock().edit_cart(tile, |x| x.trim = trim);
            core.lock().add_page("Two", 4, 4);
            let asset = core.lock().project().assets[0].id;
            let offered = convert::ToConvert::found(&core, vec![(asset, a.clone())]);
            core.lock().edit_settings(|s| s.convert_to_wav = true);
            let done = vec![bubble_control::Conversion {
                asset,
                file: made.clone(),
                from_rate: 24_000,
                to_rate: 48_000,
            }];
            let result = match job {
                "converted" => JobResult::Converted(done, Vec::new()),
                "collected" => JobResult::Collected(vec![(asset, made)], Vec::new()),
                _ => JobResult::SavedAs(new.clone(), vec![(asset, made)], Vec::new()),
            };
            let (go, wait) = channel::<()>();
            core.start_job("Working…".into(), move |_| {
                let _ = wait.recv();
                result
            });
            if late {
                // Locate waits in line before it.
                let (look, held) = channel();
                core.prepare_gate = Some((held, channel().0));
                core.apply(vec![Intent::Relink(asset, b.clone())]);
                go.send(()).unwrap();
                until(&mut core, "the job", |c| c.job.is_none());
                look.send(()).unwrap();
            } else {
                core.apply(vec![Intent::Relink(asset, b.clone())]);
                until(&mut core, "the file", |c| !c.is_preparing());
                go.send(()).unwrap();
            }
            finished(&mut core);
            let what = format!("{job}, {late}");
            assert_eq!(plays(&core).file_name(), b.file_name(), "{what}");
            let trim_is = |core: &Core| core.lock().project().cart(tile).unwrap().trim;
            assert_eq!(trim_is(&core), trim, "{what}");
            // Undone, it has its first file again, and done again the one it was given.
            assert!(core.lock().undo());
            assert_eq!(plays(&core).file_name(), a.file_name(), "{what}");
            assert_eq!(trim_is(&core), trim, "{what}");
            assert!(core.lock().redo());
            assert_eq!(plays(&core).file_name(), b.file_name(), "{what}");
            // Nor is the first file converted, offered before.
            core.start_conversion(offered);
            assert!(!core.has_jobs(), "{what}");
        }
    }
}

/// The files for undo and redo are made ready off the lock. If one is given another file
/// before they are put in, they are made again, off the lock too; not for ever.
#[test]
fn files_edited_while_others_are_made_ready_for_undo_are_made_ready_again() {
    for edits in [0, 1, 3, 4] {
        let (mut core, dir) = core();
        let file = |name: String| {
            let f = dir.path().join(name);
            let long = 4800 + f.to_string_lossy().bytes().map(u32::from).sum::<u32>();
            std::fs::write(&f, crate::testutil::wav_bytes_channels(long, 48_000, 2)).unwrap();
            f
        };
        let (a, b, copy) = (file("a.wav".into()), file("b.wav".into()), file("a copy.wav".into()));
        std::fs::copy(&a, &copy).unwrap();
        let one = core.lock().assign_file(0, 0, 0, &a).unwrap();
        let two = core.lock().assign_file(0, 0, 1, &b).unwrap();
        core.lock().add_page("Two", 4, 4);
        core.lock().rename_page(0, "Mine");
        let asset = |core: &Core, tile| core.lock().project().cart(tile).unwrap().asset.unwrap();
        let (first, second) = (asset(&core, one), asset(&core, two));
        let mut moves = vec![(first, copy.clone())];
        moves.push((second, file("b copy.wav".into())));
        std::fs::copy(&b, &moves[1].1).unwrap();
        let gate = |core: &mut Core| {
            let ((go, wait), (tell, looked)) = (channel(), channel());
            go.send(()).unwrap();
            core.prepare_gate = Some((wait, tell));
            looked
        };
        let other = file("other.wav".into());
        let mut looked = gate(&mut core);
        let of = now(&core);
        core.apply(vec![Intent::Retarget(moves, of)]);
        for i in 0..edits {
            looked.recv_timeout(Duration::from_secs(20)).unwrap();
            // Another file and its own again in turn: never what it was made ready with.
            match i {
                0 => _ = core.lock().relink(second, &other).unwrap(),
                2 => assert!(core.lock().redo()),
                _ => assert!(core.lock().undo()),
            }
            looked = gate(&mut core);
            core.poll_prepared();
            assert_eq!(core.is_preparing(), i < 3, "{edits}, {i}");
        }
        core.prepare_gate = None;
        core.settle(Duration::from_secs(20));
        assert!(!core.has_unapplied_work());
        let c = core.lock();
        assert_eq!(c.steps_put_in_late() > 0, edits == 4, "{edits}: done under the lock");
        let path = |p: &bubble_project::Project, id| p.asset(id).map(|a| a.path.clone());
        assert!(path(c.project(), first).unwrap().ends_with("a copy.wav"));
        let is = if edits % 2 == 0 { "b copy.wav" } else { "other.wav" };
        assert!(path(c.project(), second).unwrap().ends_with(is), "{edits}");
        for p in c.projects_kept().iter().filter_map(|p| path(p, first)) {
            assert!(p.ends_with("a copy.wav"), "{edits}: {p}");
        }
    }
}

#[test]
fn a_file_that_cannot_be_collected_is_said_once_nothing_plays() {
    keep_log();
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    hold.let_go();
    look_ended(&hold);
    // Gone before it is copied.
    std::fs::remove_file(dir.path().join("outside.wav")).unwrap();
    finished(&mut core);
    assert_eq!(core.prompts.error, None, "an alert over whatever plays");
    let (short, full) = core.prompts.held.clone().expect("not said");
    assert_eq!(short, "Some files could not be copied");
    // In the log by now: Bubble may close before it is said.
    assert_eq!(logged(&full), 1);
    assert!(full.starts_with("Some files could not be copied:\noutside.wav: "), "{full}");
    assert!(audio(&file).is_empty());
    // The interface found a quiet moment.
    core.release_held();
    assert_eq!(core.prompts.error, Some(full));
}

#[test]
fn a_job_of_bubbles_own_that_fails_waits_for_quiet_and_one_asked_for_does_not() {
    for unasked in [true, false] {
        for result in ["failed", "converted"] {
            let (mut core, _dir) = core();
            core.start_job("Working…".into(), move |_| match result {
                "failed" => JobResult::Failed("Could not start:\nno".into()),
                _ => JobResult::Converted(Vec::new(), vec!["a.mp3: no".into()]),
            });
            core.job.as_mut().unwrap().unasked = unasked;
            finished(&mut core);
            assert_eq!(core.prompts.held.is_some(), unasked, "{result}");
            assert_eq!(core.prompts.error.is_some(), !unasked, "{result}");
        }
    }
}

#[test]
fn a_look_that_breaks_off_holds_nothing_up_and_the_next_one_collects() {
    let (mut core, dir) = core();
    let (file, hold) = with_outside(&mut core, dir.path(), "Show");
    core.wav_check = Some(false);
    hold.break_it();
    finished(&mut core);
    // Not tried again at every frame, nothing said, and what waited for it goes on.
    assert!(!core.want_collect && core.jobs_started == 0);
    assert!(core.prompts.error.is_none() && core.prompts.held.is_none());
    core.wav_check_when_idle();
    assert_eq!(core.wav_check, None);
    look(&mut core).let_go();
    finished(&mut core);
    assert_eq!(audio(&file), ["outside.wav"]);
}

#[test]
fn files_are_not_looked_over_for_converting_while_the_session_is_being_left() {
    let (mut core, dir) = core();
    let (_, hold) = with_outside(&mut core, dir.path(), "Show");
    hold.let_go();
    finished(&mut core);
    core.wav_check = Some(false);
    core.prompts.confirm_discard = Some(PendingAction::New);
    core.wav_check_when_idle();
    assert_eq!(core.wav_check, Some(false), "a conversion could start under the question");
    // Cancelled.
    core.prompts.confirm_discard = None;
    core.wav_check_when_idle();
    assert_eq!(core.wav_check, None);
}
