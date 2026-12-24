//! Session Settings' unused audio files, with a session open.

use std::sync::mpsc::channel;

use super::super::cleanup::UnusedState;
use super::leaving::*;
use super::*;

/// A session on disk, open, with `files` in its Audio folder that no tile plays.
fn session_with(core: &mut Core, at: &Path, files: &[&str]) -> PathBuf {
    let file = bubble_project::session::create_session_folder(at, "Show").unwrap();
    bubble_project::io::save(&mut Controller::new_project("Show"), &file).unwrap();
    core.lock().open(&file).unwrap();
    for f in files {
        std::fs::write(file.parent().unwrap().join("Audio").join(f), silence()).unwrap();
    }
    file
}

/// What Session Settings shows once it has counted: the files offered, and how many are
/// kept for a backup.
fn counted(core: &mut Core) -> (Vec<String>, usize) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        core.poll_unused(true);
        match &core.cleanup.state {
            Some(UnusedState::Counted(u)) => {
                let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
                return (u.files.iter().map(|(p, _)| name(p)).collect(), u.for_backups);
            }
            Some(UnusedState::Failed(e)) => panic!("{e}"),
            _ => assert!(Instant::now() < until, "never counted"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn what_a_backup_of_the_open_session_uses_is_not_offered() {
    let (mut core, dir) = core();
    let file = session_with(&mut core, dir.path(), &["One.wav", "Free.wav"]);
    let one = file.parent().unwrap().join("Audio").join("One.wav");
    // On a tile when a backup was made, and off it since; then opened again.
    assert!(core.lock().assign_files(0, 0, 0, &[one])[0].is_ok());
    core.keep_backup();
    core.writer.finish();
    core.lock().clear_cell(0, 0, 0);
    core.lock().save().unwrap();
    core.lock().open(&file).unwrap();
    assert_eq!(counted(&mut core), (vec!["Free.wav".into()], 1));
    // The backup made room for newer ones: offered.
    let id = core.lock().project().id;
    std::fs::remove_dir_all(crate::backups::folder(id).unwrap()).unwrap();
    core.poll_unused(false);
    assert_eq!(counted(&mut core), (vec!["Free.wav".into(), "One.wav".into()], 0));
}

#[test]
fn a_file_copied_in_for_a_tile_is_not_moved_before_the_tile_has_it() {
    let (mut core, dir) = core();
    let file = session_with(&mut core, dir.path(), &["New.wav"]);
    let new = file.parent().unwrap().join("Audio").join("New.wav");
    assert_eq!(counted(&mut core).0, ["New.wav"]);
    // Copied, and looked at before the tile has it.
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![new.clone()])]);
    core.poll_unused(true);
    assert_eq!(core.cleanup.state, Some(UnusedState::Counting), "it is offered");
    core.recycle_unused(vec![new.clone()], 0);
    assert!(!core.cleanup.moving(), "it is moved");
    go.send(()).unwrap();
    frames(&mut core, true, "the file", idle);
    assert_eq!(counted(&mut core), (vec![], 0));
    assert!(new.exists());
}

#[test]
fn two_files_whose_names_differ_only_in_how_accents_are_written_get_a_wav_each() {
    let (mut core, dir) = core();
    session_with(&mut core, dir.path(), &[]);
    let rate = core.prefs.rate();
    // At another rate, and as long as each other: nothing else tells them apart.
    let wav = crate::testutil::wav_bytes_channels(2000, rate / 2, 1);
    let names = ["Caf\u{e9}", "Cafe\u{301}"];
    let mut files = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let at = dir.path().join(format!("From {i}")).join(format!("{name}.wav"));
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, &wav).unwrap();
        files.push(at);
    }
    core.lock().assign_files(0, 0, 0, &files);
    core.lock().edit_settings(|s| s.convert_to_wav = true);
    let found = convert::ToConvert::found(&core, core.asset_files());
    core.start_conversion(found);
    let done = core.job.as_ref().unwrap().rx.recv_timeout(Duration::from_secs(20));
    assert!(done.is_ok(), "never converted");
    let audio = dir.path().join("Show").join("Audio");
    assert_eq!(std::fs::read_dir(audio).unwrap().count(), 2, "one plays the other's audio");
}

#[test]
fn the_files_are_counted_again_after_something_that_changed_nothing() {
    let (mut core, dir) = core();
    let file = session_with(&mut core, dir.path(), &["One.wav"]);
    assert_eq!(counted(&mut core).0, ["One.wav"]);
    // Files being copied in, and cancelled; one more is there afterwards.
    let hold = core.cleanup.gate.clone();
    hold.store(true, std::sync::atomic::Ordering::Relaxed);
    core.assign_into_session(0, 0, 0, vec![dir.path().join("None.wav")]);
    core.poll_unused(true);
    assert_eq!(core.cleanup.state, Some(UnusedState::Counting));
    std::fs::write(file.parent().unwrap().join("Audio").join("Two.wav"), silence()).unwrap();
    let edits = core.lock().edit_count();
    core.cancel_job();
    hold.store(false, std::sync::atomic::Ordering::Relaxed);
    frames(&mut core, true, "the copy", idle);
    assert_eq!(core.lock().edit_count(), edits, "it did change something");
    assert_eq!(counted(&mut core).0, ["One.wav", "Two.wav"]);
}

#[test]
fn a_move_that_stops_short_does_not_hold_up_files_added_since() {
    let (mut core, dir) = core();
    session_with(&mut core, dir.path(), &[]);
    let new = dir.path().join("New.wav");
    std::fs::write(&new, silence()).unwrap();
    let stopped = core.cleanup.pretend_moving();
    core.assign_into_session(0, 0, 0, vec![new]);
    core.poll_unused(false);
    assert!(core.cleanup.moving());
    drop(stopped);
    core.poll_unused(false);
    assert!(!core.cleanup.moving());
    let said = core.prompts.error.take().expect("not said");
    assert!(said.starts_with("Something went wrong while the unused audio files"), "{said}");
    frames(&mut core, true, "the file", idle);
    assert_eq!(on_tile(&core, 0, 0), "New");
}

#[test]
fn a_thread_the_system_refuses_is_not_asked_for_at_every_frame() {
    let (mut core, dir) = core();
    session_with(&mut core, dir.path(), &["One.wav"]);
    core.cleanup.no_threads = Some(Default::default());
    let start = Instant::now();
    let asked = |core: &Core| core.cleanup.no_threads.as_ref().unwrap().get();
    for _ in 0..50 {
        core.poll_unused(true);
    }
    // (Once a second, however slow this is.)
    assert!(asked(&core) >= 1 && u64::from(asked(&core)) <= 1 + start.elapsed().as_secs());
    // And asked again: it is counted once there are threads.
    core.cleanup.no_threads = None;
    assert_eq!(counted(&mut core).0, ["One.wav"]);
}
