//! The alerts behind the button in the page bar.

use super::*;
use crate::alerts::{Action, Event, Kind, Level, Open};

fn texts(core: &Core) -> Vec<String> {
    core.alerts().map(|a| a.text.clone()).collect()
}

fn update(core: &mut Core) {
    let snap = core.snapshot();
    core.update_alerts(&snap, None);
}

fn id_of(core: &Core, kind: Kind) -> u64 {
    core.alerts().find(|a| a.kind == kind).expect("no such alert").id
}

#[test]
fn what_happened_stays_in_one_row_until_dismissed() {
    let (mut core, _dir) = core();
    update(&mut core);
    assert!(texts(&core).is_empty());
    core.happened(Event::Dropouts(0));
    assert!(texts(&core).is_empty(), "no dropout is no alert");
    core.happened(Event::Dropouts(1));
    update(&mut core);
    assert_eq!(texts(&core), ["Audio dropout"]);
    core.happened(Event::Dropouts(2));
    update(&mut core);
    assert_eq!(texts(&core), ["Audio dropouts (3)"]);
    core.happened(Event::Restarted(vec![1]));
    core.happened(Event::Restarted(vec![0, 1]));
    update(&mut core);
    let restarted = "Outputs A and B restarted: tiles playing there stopped (2)";
    assert_eq!(texts(&core), [restarted, "Audio dropouts (3)"], "red first");
    core.dismiss_alert(id_of(&core, Kind::Dropouts));
    update(&mut core);
    assert_eq!(texts(&core), [restarted]);
    // Again: a row afresh.
    core.happened(Event::Dropouts(1));
    update(&mut core);
    assert_eq!(texts(&core), [restarted, "Audio dropout"]);
    // Two imports: the note of the latest.
    core.happened(Event::Import("one".into()));
    core.happened(Event::Import("two".into()));
    update(&mut core);
    assert_eq!(texts(&core), [restarted, "two", "Audio dropout"], "newest first");
    assert!(core.alerts().all(|a| a.time.len() == 5 && a.time.contains(':')));
}

#[test]
fn what_goes_on_goes_by_itself_and_stays_dismissed_until_it_ends() {
    let (mut core, _dir) = core();
    core.midi.errors = vec!["Pad: busy".into(), "Keys: busy".into()];
    core.autosave_slow = Some("Saving is taking a long time: a.bubble".into());
    core.autosave_problem = Some("Autosave failed: disk full".into());
    update(&mut core);
    let all = texts(&core);
    assert_eq!(all[0], "Autosave failed: disk full");
    assert_eq!(all.len(), 4, "a row for each device: {all:?}");
    // Must be put right: no X.
    core.dismiss_alert(id_of(&core, Kind::Autosave));
    let pad = core.alerts().find(|a| a.text == "MIDI: Pad: busy").unwrap().id;
    core.dismiss_alert(pad);
    for _ in 0..3 {
        update(&mut core);
        assert!(!texts(&core).contains(&"MIDI: Pad: busy".into()), "came back");
        assert_eq!(texts(&core).len(), 3);
    }
    core.midi.errors.remove(0);
    update(&mut core);
    core.midi.errors.push("Pad: busy".into());
    update(&mut core);
    assert_eq!(texts(&core).len(), 4, "it ended and happened again");
    core.midi.errors.clear();
    core.autosave_slow = None;
    core.autosave_problem = None;
    update(&mut core);
    assert!(texts(&core).is_empty());
}

/// Dismisses the one alert there is; gone in the next frames.
fn dismiss(core: &mut Core) {
    let ids: Vec<u64> = core.alerts().map(|a| a.id).collect();
    assert_eq!(ids.len(), 1);
    core.dismiss_alert(ids[0]);
    for _ in 0..2 {
        update(core);
        assert!(texts(core).is_empty(), "came back for nothing new");
    }
}

#[test]
fn a_dismissed_slow_save_comes_back_for_another_file() {
    let (mut core, _dir) = core();
    core.autosave_slow = Some("Saving is taking a long time: autosave.bubble".into());
    update(&mut core);
    dismiss(&mut core);
    // The first is stuck still, and the session's own save is too now.
    core.autosave_slow = Some("Saving is taking a long time: Show.bubble".into());
    update(&mut core);
    assert_eq!(texts(&core), ["Saving is taking a long time: Show.bubble"]);
    dismiss(&mut core);
}

#[test]
fn a_dismissed_sample_rate_comes_back_for_another_wrong_one() {
    let (mut core, _dir) = core_with_outputs(&[(0, 2)]);
    let mut at = |rate: u32| {
        core.audio[0].device_rate = Some(rate);
        update(&mut core);
        let said = texts(&core);
        if !said.is_empty() {
            dismiss(&mut core);
        }
        said.len()
    };
    let ours = 48_000;
    assert_eq!([at(ours), at(44_100), at(44_100), at(96_000), at(96_000)], [0, 1, 0, 1, 0]);
}

#[test]
fn a_dismissed_volume_comes_back_only_when_clearly_worse() {
    let (mut core, _dir) = core_with_outputs(&[(0, 2)]);
    let mut at = |percent: u32, muted: bool| {
        let volume = bubble_engine::device_volume::DeviceVolume {
            scalar: percent as f32 / 100.0,
            db: None,
            muted,
        };
        core.audio[0].volume = Some(volume);
        update(&mut core);
        let said = texts(&core);
        if !said.is_empty() {
            dismiss(&mut core);
        }
        !said.is_empty()
    };
    assert!(!at(100, false) && at(80, false), "the first");
    // Wandering about where it was, and up and down again.
    for v in [79, 80, 78, 81, 75, 99, 80, 72] {
        assert!(!at(v, false), "{v} %");
    }
    assert!(at(70, false), "clearly lower");
    assert!(!at(70, false) && !at(61, false) && !at(80, false));
    assert!(at(70, true), "muted");
    assert!(!at(70, true) && !at(70, false));
    assert!(at(70, true), "muted again");
    assert!(at(6, false), "nearly nothing");
    assert!(!at(4, false) && at(3, false) && at(0, false) && !at(0, false));
    // Put right, and wrong again.
    assert!(!at(100, false) && at(80, false));
}

#[test]
fn missing_files_are_one_row_named_when_there_is_one() {
    let (mut core, dir) = core();
    let files: Vec<PathBuf> = ["Goal horn.wav", "b.wav", "c.wav"]
        .iter()
        .map(|n| {
            let p = dir.path().join(n);
            std::fs::write(&p, crate::testutil::wav_bytes(4_800, 48_000)).unwrap();
            p
        })
        .collect();
    assert!(core.lock().assign_files(0, 0, 0, &files).iter().all(Result::is_ok));
    let mut snap = core.snapshot();
    let ids: Vec<Uuid> = snap.project.assets.iter().map(|a| a.id).collect();
    snap.missing = vec![ids[0]];
    core.update_alerts(&snap, None);
    let a = core.alerts().next().unwrap().clone();
    assert_eq!((a.text.as_str(), a.level()), ("Goal horn.wav missing", Level::Error));
    assert_eq!(a.action, Some(Action::Relink));
    assert!(!a.kind.can_dismiss());
    snap.missing = ids;
    core.update_alerts(&snap, None);
    assert_eq!(texts(&core), ["3 files missing"]);
    assert_eq!(core.alerts().next().unwrap().id, a.id, "the same row");
    snap.missing.clear();
    core.update_alerts(&snap, None);
    assert!(texts(&core).is_empty());
}

#[test]
fn a_file_that_could_not_be_read_can_be_located_while_the_session_has_it() {
    let (mut core, dir) = core_with_outputs(&[(0, 2)]);
    let file = dir.path().join("long.wav");
    std::fs::write(&file, crate::testutil::wav_bytes(4_800, 48_000)).unwrap();
    assert!(core.lock().assign_files(0, 0, 0, std::slice::from_ref(&file)).iter().all(Result::is_ok));
    let asset = core.lock().project().assets[0].id;
    let path = core.asset_files().remove(0).1;
    let until = Instant::now() + Duration::from_secs(20);
    while core.lock().asset_at(&path).is_none() {
        assert!(Instant::now() < until, "the file was not found");
        std::thread::sleep(Duration::from_millis(5));
    }
    core.could_not_read(path.display().to_string());
    update(&mut core);
    let a = core.alerts().next().unwrap().clone();
    assert_eq!(a.text, "Could not read long.wav: its tile stopped");
    assert_eq!((a.level(), a.action), (Level::Error, Some(Action::Locate(asset))));
    core.could_not_read(path.display().to_string());
    update(&mut core);
    assert_eq!(texts(&core), ["Could not read long.wav: its tile stopped (2)"]);
    core.could_not_read("E:\\audio\\other.wav".into());
    update(&mut core);
    assert_eq!(texts(&core), ["Could not read 2 files: their tiles stopped"]);
    // Another session: said still, with nothing to locate in it.
    core.lock().replace_project(Controller::new_project("Untitled"), None);
    update(&mut core);
    assert_eq!(core.alerts().map(|a| a.action).collect::<Vec<_>>(), [None]);
    core.dismiss_alert(a.id);
    update(&mut core);
    assert!(texts(&core).is_empty());
}

#[test]
fn a_wait_says_so_and_has_no_x() {
    let (mut core, _dir) = core();
    core.closing_after_job = Some("Copying files…".into());
    update(&mut core);
    assert_eq!(texts(&core), ["Closing when \u{201c}Copying files\u{201d} is done; close again to close now"]);
    core.dismiss_alert(id_of(&core, Kind::Closing));
    assert_eq!(texts(&core).len(), 1);
    core.closing_after_job = None;
    update(&mut core);
    assert!(texts(&core).is_empty());
}

#[test]
fn what_was_not_added_or_pasted_is_said_until_it_is_dismissed() {
    use super::session::Incoming;
    let (mut core, dir) = core();
    let files = Incoming::Files(vec![dir.path().join("a.wav")]);
    let page = core.lock().copy_page(0).unwrap();
    let paste = Incoming::Page(Box::new(page));
    core.not_brought(&files);
    update(&mut core);
    let not_added = "Files not added: drop them again in a moment";
    assert_eq!(texts(&core), [not_added]);
    // Nobody was at the computer for a while, and another session is open now.
    let id = id_of(&core, Kind::NotAdded);
    core.lock().replace_project(Controller::new_project("B"), None);
    update(&mut core);
    assert_eq!(texts(&core), [not_added]);
    core.not_brought(&files);
    core.not_brought(&paste);
    update(&mut core);
    let again = format!("{not_added} (2)");
    assert_eq!(texts(&core), ["Not pasted: paste again in a moment", again.as_str()]);
    assert_eq!(id_of(&core, Kind::NotAdded), id, "another row");
    assert!(core.alerts().all(|a| a.kind.can_dismiss() && a.level() == Level::Warn));
    core.dismiss_alert(id);
    core.dismiss_alert(id_of(&core, Kind::NotPasted));
    update(&mut core);
    assert!(texts(&core).is_empty());
    // Once more, after it was read: counted from one.
    core.not_brought(&files);
    assert_eq!(texts(&core), [not_added]);
}

#[test]
fn a_wait_to_open_is_one_row_from_tile_to_tile() {
    let (mut core, dir) = core();
    let idle = core.snapshot();
    let mut playing = core.snapshot();
    let state = bubble_control::CartState::Playing;
    let tile = bubble_control::CartRuntime { state, ..Default::default() };
    playing.runtime.insert(Uuid::new_v4(), tile);
    let edited = (core.lock().session_no(), AfterSave::Perform(PendingAction::Close));
    let waits = "\u{201c}b.bubble\u{201d} waits to open until nothing is playing";
    for (again, note) in [(None, waits), (Some(edited), ASKS_AGAIN)] {
        core.later = Some(dir.path().join("b.bubble"));
        core.ask_again = again;
        core.update_alerts(&idle, None);
        assert!(texts(&core).is_empty(), "with nothing playing it is opened at once");
        core.update_alerts(&playing, None);
        let id = id_of(&core, Kind::Later);
        for snap in [&idle, &playing, &idle, &playing, &idle] {
            core.update_alerts(snap, None);
            assert_eq!(texts(&core), [note]);
            assert_eq!(id_of(&core, Kind::Later), id, "another row");
        }
        // Opened, dropped or asked about.
        (core.later, core.ask_again) = (None, None);
        core.update_alerts(&idle, None);
        assert!(texts(&core).is_empty());
    }
}

#[test]
fn rows_keep_their_place_while_the_list_is_open() {
    let (mut core, _dir) = core();
    let snap = core.snapshot();
    core.happened(Event::Dropouts(1));
    core.midi.errors = vec!["Pad: busy".into()];
    core.update_alerts(&snap, None);
    assert_eq!(texts(&core), ["MIDI: Pad: busy", "Audio dropout"]);
    // One more dropout, and something new and red.
    core.happened(Event::Dropouts(1));
    core.autosave_problem = Some("Autosave failed: x".into());
    core.update_alerts(&snap, Some(Open::Downwards));
    assert_eq!(texts(&core), ["MIDI: Pad: busy", "Audio dropouts (2)", "Autosave failed: x"]);
    core.prefs_problem = Some("Preferences could not be saved: x".into());
    core.update_alerts(&snap, Some(Open::Upwards));
    let up = ["Preferences could not be saved: x", "MIDI: Pad: busy", "Audio dropouts (2)", "Autosave failed: x"];
    assert_eq!(texts(&core), up);
    // Closed, and opened again: red first, the newest first.
    core.update_alerts(&snap, None);
    let sorted = ["Preferences could not be saved: x", "Autosave failed: x", "Audio dropouts (2)", "MIDI: Pad: busy"];
    assert_eq!(texts(&core), sorted);
}

#[test]
fn problems_held_for_a_quiet_moment_are_a_row_each() {
    let (mut core, _dir) = core();
    core.hold_error("One", "One went wrong.".into());
    core.hold_error("Two", "Two went wrong.".into());
    core.hold_error("Two", "Two went wrong again.".into());
    update(&mut core);
    let mut said = texts(&core);
    said.sort();
    assert_eq!(said, ["One", "Two"]);
    core.dismiss_alert(id_of(&core, Kind::Held));
    update(&mut core);
    assert_eq!(texts(&core).len(), 1);
    // The box comes all the same, with all of it.
    core.release_held();
    let full = "One went wrong.\n\nTwo went wrong.\n\nTwo went wrong again.";
    assert_eq!(core.prompts.error.as_deref(), Some(full));
    update(&mut core);
    assert!(texts(&core).is_empty());
}
