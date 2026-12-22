//! Controller tests with an offline engine (no audio device).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bubble_control::*;
use bubble_engine::{EndReason, Engine, EngineConfig, Mixer};
use bubble_project::{
    Action, BindingSource, MidiChannel, MidiMessage, OutroStart, Retrigger, Section, Sections,
    StepScope, StopScope, Trim,
};
use uuid::Uuid;

// One generator for the engine's and these tests (a test file, not a fixture).
#[path = "../../bubble-engine/tests/common/signals.rs"]
mod signals;

const SR: u32 = 48_000;

/// A generated test signal (B-109): see `signals.rs` for the names.
fn test_file(name: &str) -> PathBuf {
    signals::signal(name)
}

fn setup() -> (Controller, Mixer) {
    let (h, m) = Engine::new(EngineConfig::new(SR, 2));
    let mut c = Controller::new(Controller::new_project("Test"), None);
    c.attach_engine(h);
    (c, m)
}

fn wait_ready(c: &mut Controller) {
    let t = Instant::now();
    while c.assets_pending() > 0 {
        c.tick();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "assets never finished loading"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    c.tick();
}

/// Advances the engine by `frames` and processes events.
fn run(c: &mut Controller, m: &mut Mixer, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0; frames * 2];
    m.process(&mut out);
    c.tick();
    out
}

fn state(c: &Controller, cart: Uuid) -> CartState {
    c.runtime()[&cart].state
}

fn key(code: &str, pressed: bool, repeat: bool) -> InputEvent {
    InputEvent::Key {
        code: code.into(),
        modifiers: vec![],
        pressed,
        repeat,
    }
}

fn note_on(n: u8) -> InputEvent {
    InputEvent::Midi {
        port: "test".into(),
        event: MidiEvent::parse(&[0x90, n, 100]).unwrap(),
    }
}

#[test]
fn assign_play_and_stop_by_mouse() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    assert_eq!(c.project().cart(cart).unwrap().label, "1kHz 16 48 AB M18");
    wait_ready(&mut c);
    assert_eq!(state(&c, cart), CartState::Ready);
    // Asset metadata filled from the decoder.
    let meta = c.project().assets[0].meta.clone().unwrap();
    assert_eq!((meta.sample_rate, meta.channels), (48_000, 2));

    c.pointer_down(cart, MouseButton::Primary);
    let out = run(&mut c, &mut m, 4800);
    assert_eq!(state(&c, cart), CartState::Playing);
    let peak = out.iter().fold(0.0f32, |a, s| a.max(s.abs()));
    assert!(
        (20.0 * peak.log10() + 18.0).abs() < 0.2,
        "plays at −18 dBFS"
    );

    // Toggle mode: second click stops (with the default 100 ms fade).
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Stopping);
    run(&mut c, &mut m, 9600);
    assert_eq!(state(&c, cart), CartState::Ready);
    assert!(
        c.log()
            .iter()
            .any(|e| e.kind == LogKind::Started(TriggerSource::Mouse))
    );
}

#[test]
fn an_output_test_that_cannot_start_leaves_playing_tiles_alone() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    tone_wav(&wav, 1.0);
    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &wav).unwrap();
    wait_ready(&mut c);
    c.trigger(cart, TriggerSource::Ui, None);
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, cart), CartState::Playing);
    // Buffers that no longer fit the output (its channels changed since they were made).
    assert!(!c.start_output_test_with(0, bubble_engine::TestSignal::Tone, vec![vec![0.0; 480]]));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, cart), CartState::Playing, "a test that never started cut the tile");
    assert!(c.output_test().is_none());
}

#[test]
fn an_output_test_plays_at_line_up_and_locks_out_tiles_until_it_stops() {
    // Its own file, made here, so it runs wherever the tests do.
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    tone_wav(&wav, 1.0);
    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &wav).unwrap();
    wait_ready(&mut c);
    assert!(c.start_output_test(0, bubble_engine::TestSignal::Tone));
    run(&mut c, &mut m, 960);
    let out = run(&mut c, &mut m, 4800);
    let peak = out.iter().fold(0.0f32, |a, s| a.max(s.abs()));
    // GLITS at −18 dBFS through the default −10 dB output attenuation.
    assert!((20.0 * peak.log10() + 28.0).abs() < 0.3, "{} dB", 20.0 * peak.log10());
    // A tile on the tested output is refused.
    c.trigger(cart, TriggerSource::Ui, None);
    run(&mut c, &mut m, 960);
    assert_ne!(state(&c, cart), CartState::Playing);
    // Muting the left leaves only the right.
    c.mute_test_channel(0, true);
    run(&mut c, &mut m, 4800);
    let out = run(&mut c, &mut m, 960);
    assert!(out.chunks(2).all(|f| f[0].abs() < 1e-4), "left muted");
    // Stopped, the tile plays again.
    c.stop_output_test();
    run(&mut c, &mut m, 960);
    assert!(c.output_test().is_none());
    c.trigger(cart, TriggerSource::Ui, None);
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, cart), CartState::Playing);
}


/// A session with tiles 1–4 on page 1 (3 muted, 4 started by 2's Play next) and 1–2
/// on page 2 (numbers 7–8 on a 2 × 3 page 1), each playing a generated tone.
fn step_session() -> (Controller, Mixer, Vec<Uuid>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("t.wav");
    tone_wav(&wav, 1.0);
    let (mut c, m) = setup();
    c.resize_page(0, 2, 3).unwrap();
    let mut ids: Vec<Uuid> = (0..4).map(|i| c.assign_file(0, 0, i, &wav).unwrap()).collect();
    let p2 = c.add_page("Two", 2, 3).unwrap();
    ids.push(c.assign_file(p2, 0, 0, &wav).unwrap());
    ids.push(c.assign_file(p2, 0, 1, &wav).unwrap());
    c.edit_cart(ids[2], |x| x.muted = true);
    let fourth = ids[3].to_string();
    c.edit_cart(ids[1], |x| x.play_next = Some(fourth));
    wait_ready(&mut c);
    (c, m, ids, dir)
}

#[test]
fn step_to_next_plays_in_number_order_skipping_muted_and_chained_tiles() {
    let (mut c, mut m, ids, _dir) = step_session();
    assert_eq!(c.step_mark(), None, "off by default");
    c.edit_settings(|s| s.step_to_next.enabled = true);
    // Active page: 1, then 2 (3 is muted, 4 is 2's Play next), then 2 stays (no Loop).
    assert_eq!(c.step_mark(), Some(ids[0]));
    assert!(c.step_play(TriggerSource::Key));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Playing);
    assert_eq!(c.step_mark(), Some(ids[1]));
    c.step_play(TriggerSource::Key);
    assert_eq!(c.step_mark(), Some(ids[1]), "the last stays without Loop");
    c.edit_settings(|s| s.step_to_next.looping = true);
    c.step_play(TriggerSource::Key);
    assert_eq!(c.step_mark(), Some(ids[0]), "Loop goes back to the first");
    // Reset moves the border only.
    c.step_play(TriggerSource::Key);
    c.step_reset();
    assert_eq!(c.step_mark(), Some(ids[0]));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Playing, "Reset stops nothing");
    // Each page keeps its own place.
    c.step_play(TriggerSource::Key);
    c.set_current_page(1);
    assert_eq!(c.step_mark(), Some(ids[4]));
    c.set_current_page(0);
    assert_eq!(c.step_mark(), Some(ids[1]));
}

#[test]
fn a_step_range_crosses_pages_and_shows_the_page_that_plays() {
    let (mut c, mut m, ids, _dir) = step_session();
    c.edit_settings(|s| {
        let st = &mut s.step_to_next;
        st.enabled = true;
        st.scope = StepScope::Range;
        st.from = 2;
        st.to = 8;
    });
    assert_eq!(c.step_mark(), Some(ids[1]));
    c.step_play(TriggerSource::Key);
    assert_eq!(c.step_mark(), Some(ids[4]), "on to page 2's first");
    c.step_play(TriggerSource::Key);
    run(&mut c, &mut m, 960);
    assert_eq!(c.current_page(), 1, "the page of the tile that played is shown");
    // The arrows move the border, across pages in a range, never past its ends.
    c.step_move(-1);
    assert_eq!(c.step_mark(), Some(ids[4]));
    c.step_move(-1);
    assert_eq!((c.step_mark(), c.current_page()), (Some(ids[1]), 0));
    c.step_move(-1);
    assert_eq!(c.step_mark(), Some(ids[1]));
    // From after To: not used.
    c.edit_settings(|s| s.step_to_next.from = 9);
    assert!(!c.step_valid());
    assert_eq!(c.step_mark(), None);
    assert!(!c.step_play(TriggerSource::Key));
}

#[test]
fn up_and_down_move_the_step_border_a_row_past_tiles_it_cannot_play() {
    let (mut c, _m, ids, dir) = step_session();
    let wav = dir.path().join("t.wav");
    // Tile 5 (page 1, second row, middle) and tile 10 (page 2, second row, first).
    let five = c.assign_file(0, 1, 1, &wav).unwrap();
    let ten = c.assign_file(1, 1, 0, &wav).unwrap();
    wait_ready(&mut c);
    c.edit_settings(|s| s.step_to_next.enabled = true);
    // Active page: Down from 2 is 5, then nothing further down; Up is back to 2.
    c.step_move(1);
    assert_eq!(c.step_mark(), Some(ids[1]));
    assert!(c.step_move_row(true));
    assert_eq!(c.step_mark(), Some(five));
    c.step_move_row(true);
    assert_eq!(c.step_mark(), Some(five), "none below: stays");
    c.step_move_row(false);
    assert_eq!(c.step_mark(), Some(ids[1]));
    // Down from 1 on the active page: 4 is chained, so it stays on 1.
    c.step_reset();
    c.step_move_row(true);
    assert_eq!(c.step_mark(), Some(ids[0]));
    // A range across pages: Down from 1 passes 4 and goes on to page 2's 7, then 10.
    c.edit_settings(|s| {
        let st = &mut s.step_to_next;
        st.scope = StepScope::Range;
        st.from = 1;
        st.to = 12;
    });
    c.step_move_row(true);
    assert_eq!((c.step_mark(), c.current_page()), (Some(ids[4]), 1));
    c.step_move_row(true);
    assert_eq!(c.step_mark(), Some(ten));
    c.step_move_row(false);
    c.step_move_row(false);
    assert_eq!((c.step_mark(), c.current_page()), (Some(ids[0]), 0));
    // Off: the arrows do nothing.
    c.edit_settings(|s| s.step_to_next.enabled = false);
    assert!(!c.step_move_row(true));
}

#[test]
fn step_to_nexts_play_and_reset_do_nothing_in_edit_mode() {
    let (mut c, mut m, ids, _dir) = step_session();
    c.edit_settings(|s| {
        s.step_to_next.enabled = true;
        s.step_to_next.play = vec![BindingSource::Key {
            key: "F5".into(),
            modifiers: vec![],
        }];
    });
    c.set_show_mode(false);
    c.handle_input(&key("F5", true, false));
    c.handle_input(&key("F5", false, false));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Ready, "Edit mode: nothing plays");
    assert_eq!(c.step_mark(), Some(ids[0]), "and the border stays");
    c.set_show_mode(true);
    c.handle_input(&key("F5", true, false));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Playing, "Show mode plays");
    assert_eq!(c.step_mark(), Some(ids[1]));
}

#[test]
fn step_triggers_are_learned_and_refuse_a_tiles_key() {
    let (mut c, mut m, ids, _dir) = step_session();
    c.edit_settings(|s| s.step_to_next.enabled = true);
    c.set_binding(
        ids[0],
        BindingSource::Key {
            key: "KeyA".into(),
            modifiers: vec![],
        },
        Action::Play,
    );
    c.learn_step(Some(StepTrigger::Play));
    c.handle_input(&key("KeyA", true, false));
    assert_eq!(c.take_step_refused().as_deref(), Some("In use by tile 1"));
    assert!(c.project().settings.step_to_next.play.is_empty());
    c.learn_step(Some(StepTrigger::Play));
    c.handle_input(&key("Space", true, false));
    assert_eq!(c.step_learning(), None);
    assert_eq!(c.project().settings.step_to_next.play.len(), 1);
    // Space now plays the marked tile and moves on.
    c.handle_input(&key("Space", false, false));
    c.handle_input(&key("Space", true, false));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Playing);
    assert_eq!(c.step_mark(), Some(ids[1]));
    // Clear takes the key only; a MIDI note would stay.
    c.clear_step_trigger(StepTrigger::Play, false);
    assert_eq!(c.project().settings.step_to_next.play.len(), 1);
    c.clear_step_trigger(StepTrigger::Play, true);
    assert!(c.project().settings.step_to_next.play.is_empty());
}

#[test]
fn edit_modes_selection_becomes_the_next_tile_to_play() {
    let (mut c, _m, ids, _dir) = step_session();
    c.edit_settings(|s| s.step_to_next.enabled = true);
    assert!(c.step_set(ids[1]));
    assert_eq!(c.step_mark(), Some(ids[1]));
    // A muted tile (or one another tile's Play next starts) can't be the mark.
    assert!(!c.step_set(ids[2]));
    assert!(!c.step_set(ids[3]));
    assert_eq!(c.step_mark(), Some(ids[1]));
}

#[test]
fn a_tiles_learn_comes_first_and_refuses_step_to_nexts_key() {
    let (mut c, mut m, ids, _dir) = step_session();
    c.edit_settings(|s| {
        s.step_to_next.enabled = true;
        s.step_to_next.play = vec![BindingSource::Key {
            key: "Space".into(),
            modifiers: vec![],
        }];
    });
    c.start_learn(ids[4], Action::Play);
    assert!(c.handle_input(&key("Space", true, false)));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, ids[0]), CartState::Ready, "Learn took the key: nothing played");
    assert!(c.learning().is_none());
    assert!(c.project().bindings.is_empty(), "not learned");
}

#[test]
fn gain_edit_applies_live_and_persists() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_0.wav"))
        .unwrap();
    wait_ready(&mut c);
    c.trigger(cart, TriggerSource::Ui, None);
    run(&mut c, &mut m, 960);
    c.edit_cart(cart, |x| x.gain_db = -6.0);
    let out = run(&mut c, &mut m, 4800);
    let tail = &out[out.len() / 2..];
    let peak = tail.iter().fold(0.0f32, |a, s| a.max(s.abs()));
    // Cart −6 dB plus the default −10 dB global output attenuation.
    assert!(
        (20.0 * peak.log10() + 16.0).abs() < 0.3,
        "{} dB",
        20.0 * peak.log10()
    );
    assert!(c.is_dirty());
}

#[test]
fn key_learn_trigger_ignores_repeat_and_escape_is_an_ordinary_key() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    wait_ready(&mut c);
    c.start_learn(cart, Action::Play);
    assert!(c.handle_input(&key("F1", true, false)));
    assert!(c.learning().is_none());
    assert_eq!(c.bindings_for(cart).len(), 1);

    assert!(c.handle_input(&key("F1", true, false)));
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Playing);
    let started = |c: &Controller| {
        c.log()
            .iter()
            .filter(|e| e.kind == LogKind::Started(TriggerSource::Key))
            .count()
    };
    assert_eq!(started(&c), 1);
    // The log names the key pressed, as it was then; a click names none.
    let last_start = |c: &Controller| {
        c.log()
            .iter()
            .rev()
            .find(|e| matches!(e.kind, LogKind::Started(_)))
            .and_then(|e| e.input.clone())
    };
    assert_eq!(last_start(&c).as_deref(), Some("F1"));
    // Auto-repeat does not retrigger.
    c.handle_input(&key("F1", true, true));
    assert_eq!(started(&c), 1);

    // A new project binds nothing to Escape: it does not stop anything by itself.
    assert!(!c.handle_input(&key("Escape", true, false)));
    run(&mut c, &mut m, 960);
    assert_eq!(state(&c, cart), CartState::Playing);
    // Escape is learned like any other key (it does not cancel learning), in place of
    // F1: a tile has one key...
    c.start_learn(cart, Action::Stop);
    assert!(c.handle_input(&key("Escape", true, false)));
    assert!(c.learning().is_none());
    assert_eq!(c.bindings_for(cart).len(), 1);
    // ...and then triggers its cart.
    assert!(c.handle_input(&key("Escape", true, false)));
    run(&mut c, &mut m, 9600);
    assert_eq!(state(&c, cart), CartState::Ready);
}

#[test]
fn a_new_project_has_no_bindings() {
    assert!(Controller::new_project("x").bindings.is_empty());
}

#[test]
fn midi_ganged_and_overlapped_bindings() {
    let (mut c, mut m) = setup();
    let a = c
        .assign_file(0, 0, 0, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    assert_eq!(c.project().assets.len(), 1, "same file shares one asset");
    wait_ready(&mut c);
    let src = BindingSource::Midi {
        device: "*".into(),
        channel: MidiChannel(Some(1)),
        message: MidiMessage::NoteOn,
        number: 60,
        threshold: None,
    };
    c.set_binding(a, src.clone(), Action::Play);
    c.set_binding(b, src.clone(), Action::Play);
    assert_eq!(c.duplicates_of(&src, a), vec![b]);

    // Ganged (default): both play.
    c.handle_input(&note_on(60));
    run(&mut c, &mut m, 480);
    assert_eq!(
        (state(&c, a), state(&c, b)),
        (CartState::Playing, CartState::Playing)
    );
    c.stop_all(false);
    run(&mut c, &mut m, 480);

    // Overlapped: one per trigger, round-robin.
    c.edit_settings(|s| s.duplicate_binding_policy = bubble_project::DuplicatePolicy::Overlapped);
    c.handle_input(&note_on(60));
    run(&mut c, &mut m, 480);
    assert_eq!(
        (state(&c, a), state(&c, b)),
        (CartState::Playing, CartState::Ready)
    );
    c.handle_input(&note_on(60));
    run(&mut c, &mut m, 480);
    assert_eq!(
        (state(&c, a), state(&c, b)),
        (CartState::Playing, CartState::Playing)
    );
    // Wrong channel or note: no match.
    let other = InputEvent::Midi {
        port: "test".into(),
        event: MidiEvent::parse(&[0x91, 60, 100]).unwrap(),
    };
    assert!(!c.handle_input(&other));
}

#[test]
fn midi_parse_and_velocity_zero_note_off() {
    let e = MidiEvent::parse(&[0x93, 64, 0]).unwrap();
    assert_eq!(
        (e.channel, e.message, e.number),
        (4, MidiMessage::NoteOff, 64)
    );
    assert!(MidiEvent::parse(&[0xF8]).is_none(), "clock ignored");
    assert!(
        MidiEvent::parse(&[0x40]).is_none(),
        "running status without status byte"
    );
}

#[test]
fn exclusive_group_and_stop_all_on_play() {
    let (mut c, mut m) = setup();
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M20.wav"))
        .unwrap();
    let d = c
        .assign_file(0, 0, 2, &test_file("1kHz_16_48_AB_M24.wav"))
        .unwrap();
    wait_ready(&mut c);
    let g = c.ensure_group("Beds");
    c.edit_cart(a, |x| x.group = Some(g));
    c.edit_cart(b, |x| x.group = Some(g));
    c.trigger(a, TriggerSource::Ui, None);
    c.trigger(d, TriggerSource::Ui, None);
    run(&mut c, &mut m, 480);
    c.trigger(b, TriggerSource::Ui, None);
    run(&mut c, &mut m, 9600);
    assert_eq!(state(&c, a), CartState::Ready, "same group stopped");
    assert_eq!(state(&c, b), CartState::Playing);
    assert_eq!(state(&c, d), CartState::Playing, "other carts untouched");

    c.edit_cart(a, |x| {
        x.group = None;
        x.on_play.stop = StopScope::All;
    });
    c.trigger(a, TriggerSource::Ui, None);
    run(&mut c, &mut m, 9600);
    assert_eq!(
        (state(&c, a), state(&c, b), state(&c, d)),
        (CartState::Playing, CartState::Ready, CartState::Ready)
    );
}

#[test]
fn missing_file_is_rejected_then_relinked() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("Show");
    let audio = dir.path().join("Audio");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::copy(test_file("ding_16_48_AB.wav"), audio.join("ding.wav")).unwrap();
    std::fs::copy(test_file("ding_16_44_AB.wav"), audio.join("ding44.wav")).unwrap();
    let path = proj.join("Show.bubble");

    let (mut c, _m) = setup();
    c.save_as(&path).unwrap();
    assert_eq!(c.project().name, "Show", "named after its file");
    let a = c.assign_file(0, 0, 0, &audio.join("ding.wav")).unwrap();
    let b = c.assign_file(0, 0, 1, &audio.join("ding44.wav")).unwrap();
    assert_eq!(
        c.project().assets[0].path,
        "../Audio/ding.wav",
        "stored relative"
    );
    c.save().unwrap();
    // Loaded and closed first: Windows renames no folder with a file open in it.
    wait_ready(&mut c);

    // Move the audio folder (outside the project's search paths): both carts go missing.
    let t = Instant::now();
    while let Err(e) = std::fs::rename(&audio, dir.path().join("Sounds")) {
        assert!(t.elapsed() < Duration::from_secs(10), "audio folder not moved: {e}");
        c.tick();
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut p = c.project().clone();
    p.assets.iter_mut().for_each(|a| a.absolute_hint = None);
    c.replace_project(p, Some(path.clone()));
    wait_ready(&mut c);
    assert_eq!(state(&c, a), CartState::Missing);
    assert!(!c.trigger(a, TriggerSource::Ui, None));
    assert!(matches!(c.log().back().unwrap().kind, LogKind::Rejected(_)));

    let missing = c.missing_assets();
    assert_eq!(missing.len(), 2);
    let n = c
        .relink(missing[0], &dir.path().join("Sounds/ding.wav"))
        .unwrap();
    assert_eq!(n, 2, "second file relinked automatically");
    wait_ready(&mut c);
    assert_eq!(
        (state(&c, a), state(&c, b)),
        (CartState::Ready, CartState::Ready)
    );
    assert_eq!(c.project().assets[1].path, "../Sounds/ding44.wav");
}

#[test]
fn trims_scale_with_source_rate_and_play_next_chains() {
    let (mut c, mut m) = setup();
    // 44.1 kHz source in a 48 kHz engine.
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_44_AB_0.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    wait_ready(&mut c);
    c.edit_cart(a, |x| {
        x.trim = Some(Trim {
            in_frames: 0,
            out_frames: 4410,
        }); // 100 ms
        x.fade_out = Some(bubble_project::FadeSpec::ms(0));
        x.play_next = Some("next_cell".into());
    });
    c.trigger(a, TriggerSource::Ui, None);
    let rt = {
        run(&mut c, &mut m, 64);
        c.runtime()[&a]
    };
    assert!((rt.duration_s - 0.1).abs() < 0.001, "{}", rt.duration_s);
    run(&mut c, &mut m, 4800);
    run(&mut c, &mut m, 64);
    assert_eq!(state(&c, a), CartState::Ready);
    assert_eq!(
        state(&c, b),
        CartState::Playing,
        "play_next started the next cell"
    );
    assert!(
        c.log()
            .iter()
            .any(|e| e.kind == LogKind::Started(TriggerSource::PlayNext))
    );
}

#[test]
fn save_reopen_round_trip_keeps_carts_and_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Round.bubble");
    let (mut c, _m) = setup();
    let cart = c
        .assign_file(0, 1, 2, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    c.edit_cart(cart, |x| {
        x.color = Some("#AA3300".into());
        x.looping = true;
    });
    c.set_binding(
        cart,
        BindingSource::Key {
            key: "KeyQ".into(),
            modifiers: vec![],
        },
        Action::Toggle,
    );
    c.add_page("Second", 2, 2);
    c.save_as(&path).unwrap();
    assert!(!c.is_dirty());

    let mut c2 = Controller::new(Controller::new_project("x"), None);
    c2.open(&path).unwrap();
    let p = c2.project();
    assert_eq!(p.pages.len(), 2);
    let x = p.cart(cart).unwrap();
    assert_eq!((x.color.as_deref(), x.looping), (Some("#AA3300"), true));
    assert_eq!(c2.bindings_for(cart)[0].action, Action::Toggle);
    assert_eq!(p.cart_position(cart), Some((0, 1, 2)));
    assert!(Path::new(&p.assets[0].path).is_relative());
}

#[test]
fn grid_edits_are_validated() {
    let (mut c, _m) = setup();
    c.assign_file(0, 3, 5, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    assert!(c.resize_page(0, 2, 2).is_err(), "cart would fall outside");
    assert!(c.resize_page(0, 4, 8).is_ok());
    assert!(c.remove_page(0).is_err(), "last page");
    c.move_cell((0, 3, 5), (0, 0, 0));
    assert!(c.project().pages[0].cell(0, 0).is_some());
    c.clear_cell(0, 0, 0);
    assert!(c.project().assets.is_empty(), "unused asset pruned");
}

#[test]
fn undo_redo_and_edit_coalescing() {
    let (mut c, _m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    // A slider drag: many edits of the same cart within a second = one undo step.
    for g in 1..=10 {
        c.edit_cart(cart, |x| x.gain_db = -(g as f32));
    }
    c.edit_cart(cart, |x| x.gain_db = -10.0); // no-op does not add a step
    assert_eq!(c.project().cart(cart).unwrap().gain_db, -10.0);
    assert!(c.undo());
    assert_eq!(
        c.project().cart(cart).unwrap().gain_db,
        0.0,
        "whole drag undone at once"
    );
    assert!(c.undo());
    assert!(c.project().cart(cart).is_none(), "assignment undone");
    assert!(c.project().assets.is_empty());
    assert!(!c.undo());
    assert!(c.redo());
    assert!(c.redo());
    assert_eq!(c.project().cart(cart).unwrap().gain_db, -10.0);
    assert!(!c.can_redo());
    // A new edit clears the redo stack.
    c.undo();
    c.edit_cart(cart, |x| x.looping = true);
    assert!(!c.can_redo());
}

#[test]
fn copy_paste_cart_and_paste_attributes() {
    let (mut c, mut m) = setup();
    let a = c
        .assign_file(0, 0, 0, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    c.edit_cart(a, |x| {
        x.gain_db = -4.0;
        x.color = Some("#123456".into());
        x.looping = true;
    });
    c.set_binding(
        a,
        BindingSource::Key {
            key: "KeyZ".into(),
            modifiers: vec![],
        },
        Action::Play,
    );
    let clip = c.copy_cart(a).unwrap();
    let pasted = c.paste_cart(0, 1, 0, &clip).unwrap();
    assert_ne!(pasted, a);
    let p = c.project().cart(pasted).unwrap();
    assert_eq!(
        (p.gain_db, p.looping, p.asset),
        (-4.0, true, Some(clip.asset.unwrap().id))
    );
    assert!(c.bindings_for(pasted).is_empty(), "bindings are not copied");
    assert_eq!(c.project().assets.len(), 2, "asset shared, not duplicated");
    wait_ready(&mut c);
    c.trigger(pasted, TriggerSource::Ui, None);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, pasted), CartState::Playing);

    let from = c.project().cart(a).unwrap().clone();
    c.paste_attributes(
        &from,
        &[b],
        AttrSet {
            gain: true,
            colour: true,
            pan: false,
            fades: false,
            looping: false,
            behaviour: false,
        },
    );
    let bb = c.project().cart(b).unwrap();
    assert_eq!(
        (bb.gain_db, bb.color.as_deref(), bb.looping),
        (-4.0, Some("#123456"), false)
    );
    assert!(c.undo());
    assert_eq!(
        c.project().cart(b).unwrap().gain_db,
        0.0,
        "paste attributes is one undo step"
    );
}

#[test]
fn new_project_has_eight_groups_and_the_machine_minus_10_db() {
    let p = Controller::new_project("x");
    assert_eq!(bubble_control::Machine::default().output_level_db, -10.0);
    assert_eq!(p.groups.len(), 8);
    assert_eq!(p.groups[0].label(0), "G1");
    let mut g = p.groups[2].clone();
    g.name = "Beds".into();
    assert_eq!(g.label(2), "G3 Beds");
}

#[test]
fn hotkey_on_looping_cart_toggles_and_stays_stopped() {
    // Reported bug: repeated hotkey presses on a looping cart left it playing.
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    // A learned key plays; On Retrigger "Toggle stop" makes a second press stop.
    c.edit_cart(cart, |x| {
        x.looping = true;
        x.retrigger = Some(Retrigger::ToggleStop);
    });
    wait_ready(&mut c);
    let action = c.default_trigger_action();
    assert_eq!(
        action,
        Action::Play,
        "learned keys play; On Retrigger does the rest"
    );
    c.start_learn(cart, action);
    c.handle_input(&key("KeyL", true, false));
    for i in 0..6 {
        c.handle_input(&key("KeyL", true, false));
        run(&mut c, &mut m, 480);
        c.handle_input(&key("KeyL", false, false));
        run(&mut c, &mut m, 480);
        let expect = if i % 2 == 0 {
            CartState::Playing
        } else {
            CartState::Stopping
        };
        assert_eq!(state(&c, cart), expect, "press {}", i + 1);
    }
    run(&mut c, &mut m, 9600);
    assert_eq!(
        state(&c, cart),
        CartState::Ready,
        "even number of presses ends stopped"
    );
}

#[test]
fn tile_time_reflects_trim_and_speed() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap(); // 20 s
    wait_ready(&mut c);
    c.edit_cart(cart, |x| {
        x.trim = Some(Trim {
            in_frames: 48_000,
            out_frames: 48_000 * 5,
        }); // 4 s
        x.speed = 2.0;
    });
    let rt = c.runtime()[&cart];
    assert!(
        (rt.duration_s - 2.0).abs() < 1e-3,
        "4 s trimmed at 2× = 2 s, got {}",
        rt.duration_s
    );
    c.trigger(cart, TriggerSource::Ui, None);
    run(&mut c, &mut m, 4800); // 0.1 s wall clock = 0.2 s of audio
    let rt = c.runtime()[&cart];
    assert!((rt.remaining_s - 1.9).abs() < 0.01, "{}", rt.remaining_s);
    // x1: spin to normal speed (not the 2× preset) over the speed-up time.
    c.edit_cart(cart, |x| x.speedup_ms = 200);
    c.speed_to_normal(cart);
    run(&mut c, &mut m, 4800);
    let mid = c.runtime()[&cart].speed;
    assert!(mid > 1.3 && mid < 1.7, "half-way from 2× to 1×: {mid}");
    run(&mut c, &mut m, 9600);
    assert_eq!(c.runtime()[&cart].speed, 1.0);
    let peaks = c.take_cart_peaks();
    let l = peaks[&cart][0];
    assert!((20.0 * l.log10() + 18.0).abs() < 0.3, "meter sees −18 dBFS");
    // x0: slows to 0 % and the cart ends there.
    c.edit_cart(cart, |x| x.slowdown_ms = 100);
    c.slow_to_stop(cart);
    run(&mut c, &mut m, 9600);
    run(&mut c, &mut m, 960);
    assert_ne!(state(&c, cart), CartState::Playing, "halted carts end");
}

#[test]
fn groups_can_be_renamed_added_and_removed() {
    let (mut c, _m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let g2 = c.project().groups[1].id;
    c.edit_cart(cart, |x| x.group = Some(g2));
    let mut groups = c.project().groups.clone();
    groups[1].name = "Beds".into();
    c.set_groups(groups.clone());
    assert_eq!(c.project().groups[1].label(1), "G2 Beds");
    let id = c.add_group();
    assert_eq!(c.project().groups.len(), 9);
    assert_eq!(c.project().groups[8].id, id);
    // Removing the group a cart uses leaves the cart ungrouped.
    let mut groups = c.project().groups.clone();
    groups.remove(1);
    c.set_groups(groups);
    assert_eq!(c.project().cart(cart).unwrap().group, None);
    assert!(c.undo());
    assert_eq!(c.project().cart(cart).unwrap().group, Some(g2));
}

#[test]
fn x0_halt_ends_the_cart_and_the_next_play_starts_from_in() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    c.edit_cart(cart, |x| {
        x.looping = true;
        x.slowdown_ms = 50;
    });
    wait_ready(&mut c);
    let src = BindingSource::Key {
        key: "KeyA".into(),
        modifiers: vec![],
    };
    c.set_binding(cart, src, Action::Toggle);

    // While slowing, a press snaps back to real time and carries on.
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 9600);
    c.edit_cart(cart, |x| x.slowdown_ms = 1000);
    c.slow_to_stop(cart);
    run(&mut c, &mut m, 4800);
    assert!(c.runtime()[&cart].slowed);
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 960);
    let rt = c.runtime()[&cart];
    assert_eq!(rt.state, CartState::Playing);
    assert_eq!(rt.speed, 1.0);
    assert!(!rt.slowed);

    // Once at 0 % the cart ends; touch plays it again from the In point.
    c.edit_cart(cart, |x| x.slowdown_ms = 50);
    c.slow_to_stop(cart);
    run(&mut c, &mut m, 4800);
    run(&mut c, &mut m, 960);
    assert_ne!(state(&c, cart), CartState::Playing);
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 960);
    let rt = c.runtime()[&cart];
    assert_eq!(rt.state, CartState::Playing);
    assert_eq!(rt.speed, 1.0);
    assert!(rt.elapsed_s < 0.05, "restarted from In: {}", rt.elapsed_s);

    // Same with the hotkey.
    c.slow_to_stop(cart);
    run(&mut c, &mut m, 4800);
    run(&mut c, &mut m, 960);
    assert_ne!(state(&c, cart), CartState::Playing);
    c.handle_input(&key("KeyA", true, false));
    c.handle_input(&key("KeyA", false, false));
    run(&mut c, &mut m, 960);
    let rt = c.runtime()[&cart];
    assert_eq!(rt.state, CartState::Playing);
    assert!(rt.elapsed_s < 0.05);
}

#[test]
fn a_play_on_an_output_that_does_not_come_back_is_ended_in_the_log() {
    let (ha, mut ma) = Engine::new(EngineConfig::new(SR, 2));
    let (hb, mut mb) = Engine::new(EngineConfig::new(SR, 2));
    let route = |engine| Route {
        engine,
        offset: 0,
        channels: 2,
    };
    let mut c = Controller::new(Controller::new_project("Test"), None);
    c.attach_outputs(vec![ha, hb], vec![route(0), route(1)]);
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    c.edit_cart(a, |x| x.looping = true);
    c.edit_cart(b, |x| {
        x.looping = true;
        x.output = "B".into();
    });
    wait_ready(&mut c);
    c.trigger(a, TriggerSource::Mouse, None);
    c.trigger(b, TriggerSource::Mouse, None);
    let mut out = vec![0.0; 960 * 2];
    ma.process(&mut out);
    mb.process(&mut out);
    c.tick();
    let lost = |c: &Controller, cart| {
        c.log()
            .iter()
            .filter(|e| e.cart == Some(cart) && e.kind == LogKind::OutputLost)
            .count()
    };
    // Device A unplugged: the outputs reopen with B alone (kept, so its id stays).
    let mut engines = c.detach_engines();
    let kept_b = engines.remove(1);
    c.attach_outputs(vec![kept_b], vec![route(0), route(0)]);
    assert_eq!(lost(&c, a), 1, "the play on the lost device is ended");
    assert_eq!(lost(&c, b), 0, "the play on the kept device goes on");
    // No outputs at all: B's play ends too, and A's is not ended twice.
    let _ = c.detach_engines();
    c.attach_outputs(Vec::new(), Vec::new());
    assert_eq!((lost(&c, a), lost(&c, b)), (1, 1));
}

#[test]
fn outputs_route_carts_to_devices_and_groups_span_devices() {
    let (ha, mut ma) = Engine::new(EngineConfig::new(SR, 2));
    let (hb, mut mb) = Engine::new(EngineConfig::new(SR, 4));
    let mut c = Controller::new(Controller::new_project("Test"), None);
    c.attach_outputs(
        vec![ha, hb],
        vec![
            Route {
                engine: 0,
                offset: 0,
                channels: 2,
            },
            Route {
                engine: 1,
                offset: 2,
                channels: 2,
            },
        ],
    );
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let g = c.project().groups[0].id;
    c.edit_cart(a, |x| x.group = Some(g));
    c.edit_cart(b, |x| {
        x.group = Some(g);
        x.output = "B".into();
    });
    wait_ready(&mut c);
    let render = |m: &mut Mixer, ch: usize| {
        let mut out = vec![0.0; 960 * ch];
        m.process(&mut out);
        out
    };

    // Output B: second device, channels 3–4 only.
    c.trigger(b, TriggerSource::Ui, None);
    let ob = render(&mut mb, 4);
    let oa = render(&mut ma, 2);
    c.tick();
    let peak =
        |o: &[f32], ch: usize, k: usize| o.chunks(ch).map(|f| f[k].abs()).fold(0.0f32, f32::max);
    assert!(peak(&ob, 4, 2) > 0.05 && peak(&ob, 4, 3) > 0.05);
    assert_eq!(peak(&ob, 4, 0), 0.0);
    assert_eq!(peak(&oa, 2, 0), 0.0, "nothing on device A");
    assert_eq!(state(&c, b), CartState::Playing);

    // Same exclusive group on Output A stops the cart on the other device.
    c.trigger(a, TriggerSource::Ui, None);
    for _ in 0..20 {
        render(&mut ma, 2);
        render(&mut mb, 4);
    }
    c.tick();
    assert_eq!(state(&c, a), CartState::Playing);
    assert_ne!(
        state(&c, b),
        CartState::Playing,
        "group stop crossed devices"
    );

    // An output not set up on this machine falls back to Output A.
    c.edit_cart(b, |x| x.output = "F".into());
    c.trigger(b, TriggerSource::Ui, None);
    render(&mut ma, 2);
    render(&mut mb, 4);
    c.tick();
    assert_eq!(state(&c, b), CartState::Playing);
}

#[test]
fn stop_group_control_button_stops_its_group_only() {
    let (mut c, mut m) = setup();
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let b = c
        .assign_file(0, 0, 1, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let (g1, g2) = (c.project().groups[0].id, c.project().groups[1].id);
    c.edit_cart(a, |x| x.group = Some(g1));
    c.edit_cart(b, |x| x.group = Some(g2));
    wait_ready(&mut c);
    let stop = c
        .create_control(0, 1, 0, bubble_project::Control::StopGroup, Some(g1))
        .unwrap();
    let cart = c.project().cart(stop).unwrap();
    assert_eq!(cart.label, "Stop");
    assert!(cart.asset.is_none());
    assert_eq!(
        state(&c, stop),
        CartState::Ready,
        "control buttons are always ready"
    );

    c.trigger(a, TriggerSource::Ui, None);
    c.trigger(b, TriggerSource::Ui, None);
    run(&mut c, &mut m, 960);
    c.pointer_down(stop, MouseButton::Primary);
    run(&mut c, &mut m, 48_000);
    assert_ne!(state(&c, a), CartState::Playing, "group 1 stopped");
    assert_eq!(state(&c, b), CartState::Playing, "group 2 untouched");
    // The press plays nothing, so it is not in the playout log; the cart it stopped is.
    assert!(
        !c.log().iter().any(|e| e.cart == Some(stop)),
        "a control button press is logged as if it played"
    );
    assert!(
        c.log()
            .iter()
            .any(|e| e.cart == Some(a) && e.kind == LogKind::Ended(EndReason::Stopped)),
        "the stopped cart's end is not logged"
    );
}

#[test]
fn pages_move_and_paste_replaces_layout() {
    let (mut c, _m) = setup();
    c.assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    let p2 = c.add_page("Two", 2, 3).unwrap();
    c.set_current_page(0);
    c.move_page(0, p2);
    assert_eq!(c.project().pages[0].name, "Two");
    assert_eq!(c.current_page(), 1, "current page follows the move");
    let clip = c.copy_page(1).unwrap();
    c.paste_page(0, &clip);
    let p = &c.project().pages[0];
    assert_eq!((p.rows, p.cols, p.cells.len()), (4, 6, 1));
    assert!(c.undo());
    assert_eq!(c.project().pages[0].cells.len(), 0);
}

#[test]
fn preview_plays_unsaved_trim() {
    let (mut c, mut m) = setup();
    let id = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    wait_ready(&mut c);
    let mut draft = c.project().cart(id).unwrap().clone();
    draft.trim = Some(Trim {
        in_frames: 0,
        out_frames: 4_800,
    });
    assert!(c.preview(&draft));
    run(&mut c, &mut m, 960);
    let rt = c.runtime()[&id];
    assert!((rt.duration_s - 0.1).abs() < 1e-3, "{}", rt.duration_s);
    assert!(
        c.project().cart(id).unwrap().trim.is_none(),
        "project unchanged"
    );
}

#[test]
fn reassign_outputs_by_scope() {
    let (mut c, _m) = setup();
    let f = test_file("1kHz_16_48_AB_M18.wav");
    let a = c.assign_file(0, 0, 0, &f).unwrap();
    let b = c.assign_file(0, 0, 1, &f).unwrap();
    let p2 = c.add_page("Two", 2, 2).unwrap();
    let d = c.assign_file(p2, 0, 0, &f).unwrap();
    for id in [a, b, d] {
        c.edit_cart(id, |x| x.output = "B".into());
    }
    // Buttons 2–2 on page 1 only.
    let n = c.reassign_outputs(
        Some("B"),
        "A",
        &ReassignScope::Buttons {
            page: 0,
            first: 2,
            last: 2,
        },
    );
    assert_eq!(n, 1);
    assert_eq!(c.project().cart(b).unwrap().output, "A");
    assert_eq!(c.project().cart(a).unwrap().output, "B");
    // Everything from any output.
    assert_eq!(c.reassign_outputs(None, "A", &ReassignScope::All), 2);
    assert!(c.undo());
    assert_eq!(c.project().cart(d).unwrap().output, "B");
}

#[test]
fn move_group_moves_every_tile_of_one_group() {
    let (mut c, _m) = setup();
    let f = test_file("1kHz_16_48_AB_M18.wav");
    let a = c.assign_file(0, 0, 0, &f).unwrap();
    let b = c.assign_file(0, 0, 1, &f).unwrap();
    let p2 = c.add_page("Two", 2, 2).unwrap();
    let d = c.assign_file(p2, 0, 0, &f).unwrap();
    let g1 = c.add_group();
    let g2 = c.add_group();
    for id in [a, d] {
        c.edit_cart(id, |x| x.group = Some(g1));
    }
    assert_eq!(c.move_group(g1, g1), 0, "to itself: nothing");
    assert_eq!(c.move_group(g1, g2), 2, "on every page");
    assert_eq!(c.project().cart(a).unwrap().group, Some(g2));
    assert_eq!(c.project().cart(d).unwrap().group, Some(g2));
    assert_eq!(c.project().cart(b).unwrap().group, None, "others untouched");
    assert!(c.undo());
    assert_eq!(c.project().cart(d).unwrap().group, Some(g1));
}

#[test]
fn asset_cache_refuses_audio_beyond_its_budget() {
    let (mut c, _m) = setup();
    c.assign_file(0, 0, 0, &test_file("ding_16_48_AB.wav"))
        .unwrap();
    let project = c.project().clone();
    let settle = |cache: &mut AssetCache| {
        let t = Instant::now();
        while cache.pending() > 0 {
            cache.poll();
            assert!(t.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let mut tight = AssetCache::with_budget(1_000);
    tight.rearm_all(&project, None, SR, None);
    settle(&mut tight);
    let id = project.assets[0].id;
    match tight.state(id) {
        Some(AssetState::Error { message, .. }) => {
            assert!(message.contains("too long to hold in memory"), "{message}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(tight.memory().0, 0);

    let mut roomy = AssetCache::with_budget(1_000_000_000);
    roomy.rearm_all(&project, None, SR, None);
    settle(&mut roomy);
    assert!(roomy.state(id).and_then(AssetState::audio).is_some());
    assert!(roomy.memory().0 > 0, "prepared audio is counted");
}

#[test]
fn converting_to_wav_keeps_the_trimmed_duration() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m) = setup();
    let a = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_44_AB_0.wav"))
        .unwrap();
    wait_ready(&mut c);
    c.edit_cart(a, |x| {
        x.trim = Some(Trim {
            in_frames: 4410,
            out_frames: 8820,
        }); // 100–200 ms
    });
    let asset = c.project().cart(a).unwrap().asset.unwrap();
    let src = c.asset_files()[0].1.clone();
    let wav = dir.path().join("tone.wav");
    let info = bubble_engine::loader::convert_to_wav(&src, &wav, SR).unwrap();
    c.apply_conversions(&[Conversion {
        asset,
        file: wav.clone(),
        from_rate: info.sample_rate,
        to_rate: SR,
    }]);
    wait_ready(&mut c);
    let t = c.project().cart(a).unwrap().trim.unwrap();
    assert_eq!(
        (t.in_frames, t.out_frames),
        (4800, 9600),
        "rescaled to 48 kHz"
    );
    assert_eq!(c.asset_files()[0].1, wav, "asset points at the WAV");
    assert!(c.is_dirty());
    c.trigger(a, TriggerSource::Ui, None);
    run(&mut c, &mut m, 64);
    let rt = c.runtime()[&a];
    assert!((rt.duration_s - 0.1).abs() < 0.001, "{}", rt.duration_s);
    assert_eq!(state(&c, a), CartState::Playing);
}

/// A 2 s stereo tone at `path` (16-bit), for tests that need real audio.
fn tone(path: &std::path::Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for n in 0..SR as usize * 2 {
        let s = ((n as f32 * 440.0 / SR as f32 * std::f32::consts::TAU).sin() * 16_000.0) as i16;
        w.write_sample(s).unwrap();
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

#[test]
fn a_removed_playing_cart_stops_at_once_and_an_undo_never_leaves_one_playing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tone.wav");
    tone(&path);
    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &path).unwrap();
    // A long fade-out, which a removal must not wait for.
    c.edit_cart(cart, |x| x.fade_out = Some(bubble_project::FadeSpec::ms(1000)));
    wait_ready(&mut c);
    let silent = |o: &[f32]| o.iter().all(|s| s.abs() < 1e-6);

    // Delete while playing: silent within the 2 ms ramp, not after a 1 s fade.
    c.trigger(cart, TriggerSource::Mouse, None);
    run(&mut c, &mut m, 960);
    c.clear_cell(0, 0, 0);
    run(&mut c, &mut m, 480);
    assert!(silent(&run(&mut c, &mut m, 480)), "silent 10 ms after Delete");

    // Undo brings it back; playing it and then redoing the delete takes the tile away:
    // its audio must stop too (it played on with no tile).
    assert!(c.undo());
    wait_ready(&mut c);
    c.trigger(cart, TriggerSource::Mouse, None);
    run(&mut c, &mut m, 960);
    run(&mut c, &mut m, 960);
    assert!(!silent(&run(&mut c, &mut m, 480)), "playing again after the undo");
    assert!(c.redo(), "redo the delete");
    run(&mut c, &mut m, 480);
    assert!(silent(&run(&mut c, &mut m, 480)), "silent after the redo took the tile away");
}

#[test]
fn long_files_stream_with_a_head_at_each_in_point() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.wav");
    // 40 s of a 16-bit stereo tone: long enough to stream.
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for n in 0..SR as usize * 40 {
        let s = ((n as f32 * 440.0 / SR as f32 * std::f32::consts::TAU).sin() * 16_000.0) as i16;
        w.write_sample(s).unwrap();
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();

    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &path).unwrap();
    wait_ready(&mut c);
    let asset = c.project().cart(cart).unwrap().asset.unwrap();
    let audio = c
        .asset_state(asset)
        .and_then(AssetState::audio)
        .unwrap()
        .clone();
    assert!(audio.is_streamed());
    // One 2 s head of 16-bit stereo, not 40 s of audio.
    assert_eq!(c.audio_memory().0, 2 * SR as u64 * 4);
    assert!((c.runtime()[&cart].duration_s - 40.0).abs() < 0.01);

    // A new In point gets its own head soon after the edit.
    c.edit_cart(cart, |x| {
        x.trim = Some(Trim {
            in_frames: SR as u64 * 10,
            out_frames: SR as u64 * 30,
        })
    });
    let t = Instant::now();
    loop {
        c.tick();
        let audio = c.asset_state(asset).and_then(AssetState::audio).unwrap();
        if audio.heads().iter().any(|h| h.start == SR as usize * 10) {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "no head at the new In"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(c.audio_memory().0, 2 * 2 * SR as u64 * 4);

    // Plays from the head, then from the disk, without underruns.
    c.trigger(cart, TriggerSource::Ui, None);
    let mut loud_late = false;
    for i in 0..(3 * SR as usize / 1024) {
        std::thread::sleep(Duration::from_millis(2));
        let out = run(&mut c, &mut m, 1024);
        if i * 1024 > SR as usize * 5 / 2 {
            // A −6 dBFS tone under the default −10 dB master.
            loud_late |= out.iter().any(|x| x.abs() > 0.14);
        }
    }
    assert!(loud_late, "audible past the head");
    assert_eq!(state(&c, cart), CartState::Playing);
    let d = c.engine().unwrap().status().diagnostics();
    assert_eq!(d.stream_underruns, 0);

    // The waveform overview is computed in the background.
    let t = Instant::now();
    let o = loop {
        c.tick();
        if let Some(o) = c.asset_overview(asset) {
            break o;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "no overview");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!((o.duration_s - 40.0).abs() < 1e-6);
    let (a, b) = o.audio_bounds().unwrap();
    assert!(a < 0.01 && (b - 40.0).abs() < 0.01, "{a} {b}");
    assert!(o.max.iter().all(|x| *x > 0.4));
}

#[test]
fn hotkey_follows_on_retrigger_restart() {
    // A learned key on a cart left at Restart: a second press restarts it.
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    c.edit_cart(cart, |x| x.retrigger = Some(Retrigger::Restart));
    wait_ready(&mut c);
    c.start_learn(cart, c.default_trigger_action());
    c.handle_input(&key("KeyR", true, false));
    for _ in 0..3 {
        c.handle_input(&key("KeyR", true, false));
        run(&mut c, &mut m, 480);
        c.handle_input(&key("KeyR", false, false));
        run(&mut c, &mut m, 480);
        assert_eq!(state(&c, cart), CartState::Playing);
    }
}

#[test]
fn several_files_carry_on_into_the_next_pages_free_cells() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..5)
        .map(|i| {
            let p = dir.path().join(format!("f{i}.wav"));
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: SR,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&p, spec).unwrap();
            for _ in 0..480 {
                w.write_sample(0i16).unwrap();
            }
            w.finalize().unwrap();
            p
        })
        .collect();
    let mut c = Controller::new(Controller::new_project("Test"), None);
    // Page 1: 1 × 3 with the middle cell taken; page 2: 1 × 2.
    c.resize_page(0, 1, 3).unwrap();
    c.assign_file(0, 0, 1, &files[0]).unwrap();
    c.add_page("Page 2", 1, 2);
    let done = c.assign_files(0, 0, 0, &files);
    assert!(done.iter().all(|r| r.is_ok()));
    let at = |p: usize, col: u16| {
        c.project().pages[p]
            .cell(0, col)
            .map(|x| x.cart.label.clone())
            .unwrap_or_default()
    };
    // Cell 1, the taken cell 2 skipped, cell 3, then page 2, then a page added.
    assert_eq!(
        (at(0, 0), at(0, 1), at(0, 2)),
        ("f0".into(), "f0".into(), "f1".into())
    );
    assert_eq!((at(1, 0), at(1, 1)), ("f2".into(), "f3".into()));
    assert_eq!(c.project().pages.len(), 3);
    assert_eq!(c.project().pages[2].name, "Page 3");
    assert_eq!(at(2, 0), "f4");
}

#[test]
fn file_names_become_labels_with_spaces() {
    use bubble_control::controller::label_from_file_name as label;
    assert_eq!(
        label("ABAC_ABAC_0010_00201_Prepared_to_Misbehave_Inst_APM"),
        "ABAC ABAC 0010 00201 Prepared to Misbehave Inst APM"
    );
    assert_eq!(label("_a__b_ c"), "a b c");
    assert_eq!(label("No underscores - here"), "No underscores - here");
}

#[test]
fn a_save_in_the_background_keeps_later_edits_and_failures_unsaved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.bubble");
    let (mut c, _m) = setup();
    c.replace_project(Controller::new_project("S"), Some(path.clone()));
    c.set_dirty();

    // Saved once the bytes are taken; the disk has not been touched.
    let (to, bytes) = c.begin_save().unwrap();
    assert_eq!(to, path);
    assert!(!bytes.is_empty() && !path.exists());
    assert!(!c.is_dirty());

    // An edit while it is being written stays unsaved when the write succeeds.
    c.set_dirty();
    c.save_finished(&path, true);
    assert!(c.is_dirty());

    // A write that fails leaves the session unsaved.
    c.begin_save().unwrap();
    assert!(!c.is_dirty());
    c.save_finished(&path, false);
    assert!(c.is_dirty());
}

/// A cart of a quiet 1 s tone in sections: Intro 0–0.1 s, Main 0.1–0.2 s, Outro
/// 0.5–0.6 s, restarting on a repeated hotkey (KeyR).
fn sections_cart(dir: &Path, own_trigger: bool) -> (Controller, Mixer, Uuid) {
    let p = dir.join("tone.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&p, spec).unwrap();
    for n in 0..SR {
        w.write_sample(((n as f32 * 0.06).sin() * 3000.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
    let (mut c, m) = setup();
    let cart = c.assign_file(0, 0, 0, &p).unwrap();
    let part = |a: u32, b: u32| Section {
        in_frames: a as u64,
        out_frames: b as u64,
        on: true,
    };
    c.edit_cart(cart, |x| {
        x.retrigger = Some(Retrigger::Restart);
        x.sections = Some(Sections {
            on: true,
            intro: Some(part(0, 4_800)),
            main: Trim {
                in_frames: 4_800,
                out_frames: 9_600,
            },
            outro: Some(part(24_000, 28_800)),
            outro_starts: OutroStart::EndOfMain,
            outro_trigger: own_trigger,
        });
    });
    wait_ready(&mut c);
    c.start_learn(cart, Action::Play);
    c.handle_input(&key("KeyR", true, false));
    c.handle_input(&key("KeyR", false, false));
    (c, m, cart)
}

fn section(c: &Controller, cart: Uuid) -> VoiceSection {
    c.runtime()[&cart].section
}

fn press(c: &mut Controller, code: &str) {
    c.handle_input(&key(code, true, false));
    c.handle_input(&key(code, false, false));
}

#[test]
fn sections_play_intro_then_main_and_a_press_in_main_starts_the_outro() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m, cart) = sections_cart(dir.path(), false);
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 480);
    assert_eq!(section(&c, cart), VoiceSection::Intro);
    // A press during the Intro follows On retrigger (Restart): the Intro again.
    run(&mut c, &mut m, 3_000);
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 480);
    assert_eq!(section(&c, cart), VoiceSection::Intro);
    // Into Main, which repeats.
    run(&mut c, &mut m, 15_000);
    assert_eq!(section(&c, cart), VoiceSection::Main);
    assert_eq!(state(&c, cart), CartState::Playing);
    // A press during Main: the Outro follows at Main's end, then the cart stops.
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 256);
    assert_eq!(section(&c, cart), VoiceSection::MainThenOutro);
    run(&mut c, &mut m, 5_000);
    assert_eq!(section(&c, cart), VoiceSection::Outro);
    run(&mut c, &mut m, 5_000);
    assert_ne!(state(&c, cart), CartState::Playing);
}

#[test]
fn a_click_stops_a_cart_in_sections_except_in_main() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m, cart) = sections_cart(dir.path(), false);
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 480);
    assert_eq!(section(&c, cart), VoiceSection::Intro);
    // During the Intro a click stops it (with its fade).
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 480);
    assert_ne!(state(&c, cart), CartState::Playing);
    // During Main a click starts the Outro instead.
    run(&mut c, &mut m, SR as usize * 4);
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 15_000);
    assert_eq!(section(&c, cart), VoiceSection::Main);
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 256);
    assert_eq!(section(&c, cart), VoiceSection::MainThenOutro);
}

#[test]
fn an_outro_with_its_own_trigger_leaves_the_carts_trigger_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m, cart) = sections_cart(dir.path(), true);
    c.edit_cart(cart, |x| {
        if let Some(s) = x.sections.as_mut() {
            s.outro_starts = OutroStart::Instantly;
        }
    });
    c.start_learn(cart, Action::Outro);
    press(&mut c, "KeyO");
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 15_000);
    assert_eq!(section(&c, cart), VoiceSection::Main);
    // In Main the Outro's own key starts the Outro at once.
    press(&mut c, "KeyO");
    run(&mut c, &mut m, 480);
    assert_eq!(section(&c, cart), VoiceSection::Outro);
    // After the Outro the cart has stopped, and its key plays it again.
    run(&mut c, &mut m, 15_000);
    assert_ne!(state(&c, cart), CartState::Playing);
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 15_000);
    // In Main the cart's key follows On retrigger (Restart), not the Outro.
    assert_eq!(section(&c, cart), VoiceSection::Main);
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 480);
    assert_eq!(section(&c, cart), VoiceSection::Intro);
}

#[test]
fn a_file_with_marked_sections_puts_its_cart_in_sections() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("marked.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&p, spec).unwrap();
    for _ in 0..9_600 {
        w.write_sample(0i16).unwrap();
    }
    w.finalize().unwrap();
    // Append a cue list and a play list (Intro once, Main 999 times), as an editor does.
    let mut bytes = std::fs::read(&p).unwrap();
    let mut add = |id: &[u8; 4], words: &[u32]| {
        bytes.extend(id);
        bytes.extend(((words.len() * 4) as u32).to_le_bytes());
        for x in words {
            bytes.extend(x.to_le_bytes());
        }
    };
    let data = u32::from_le_bytes(*b"data");
    add(
        b"cue ",
        &[2, 1, 0, data, 0, 0, 0, 2, 4_800, data, 0, 0, 4_800],
    );
    add(b"plst", &[2, 1, 4_800, 1, 2, 4_800, 999]);
    let riff = (bytes.len() - 8) as u32;
    bytes[4..8].copy_from_slice(&riff.to_le_bytes());
    std::fs::write(&p, bytes).unwrap();

    let (mut c, _m) = setup();
    let cart = c.assign_file(0, 0, 0, &p).unwrap();
    wait_ready(&mut c);
    let s = c.project().cart(cart).unwrap().sections.unwrap();
    assert!(s.on);
    assert_eq!(
        s.intro.map(|x| (x.in_frames, x.out_frames)),
        Some((0, 4_800))
    );
    assert_eq!((s.main.in_frames, s.main.out_frames), (4_800, 9_600));
    assert!(s.outro.is_none());
    // Switched off, they stay off when the file loads again.
    c.edit_cart(cart, |x| x.sections.as_mut().unwrap().on = false);
    c.refresh_assets();
    wait_ready(&mut c);
    assert!(!c.project().cart(cart).unwrap().sections.unwrap().on);
}

#[test]
fn a_long_file_being_edited_is_held_whole_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("long.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&p, spec).unwrap();
    // Long enough to stream (30 s or more).
    for _ in 0..SR * 32 {
        w.write_sample(0i16).unwrap();
    }
    w.finalize().unwrap();
    let (mut c, _m) = setup();
    let cart = c.assign_file(0, 0, 0, &p).unwrap();
    wait_ready(&mut c);
    let asset = c.project().cart(cart).unwrap().asset.unwrap();
    assert!(!c.editing_in_memory(asset));
    let t = Instant::now();
    while !c.editing_in_memory(asset) {
        c.edit_in_memory(Some(asset));
        assert!(t.elapsed() < Duration::from_secs(20), "never loaded");
        std::thread::sleep(Duration::from_millis(10));
    }
    c.edit_in_memory(None);
    assert!(!c.editing_in_memory(asset));
}

#[test]
fn an_outro_added_while_the_cart_plays_starts_on_the_next_press() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut m, cart) = sections_cart(dir.path(), false);
    // Playing without an Outro…
    c.edit_cart(cart, |x| x.sections.as_mut().unwrap().outro = None);
    press(&mut c, "KeyR");
    run(&mut c, &mut m, 15_000);
    assert_eq!(section(&c, cart), VoiceSection::Main);
    // …one is added (Cart Setup's OK), and a press starts it.
    c.edit_cart(cart, |x| {
        x.sections.as_mut().unwrap().outro = Some(Section {
            in_frames: 24_000,
            out_frames: 28_800,
            on: true,
        })
    });
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 256);
    assert_eq!(section(&c, cart), VoiceSection::MainThenOutro);
    run(&mut c, &mut m, 5_000);
    assert_eq!(section(&c, cart), VoiceSection::Outro);
}

#[test]
fn a_learned_hotkey_and_midi_note_can_be_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _m, cart) = sections_cart(dir.path(), false);
    c.start_learn(cart, Action::Play);
    c.handle_input(&note_on(60));
    let kinds = |c: &Controller| {
        c.bindings_for(cart)
            .iter()
            .map(|b| matches!(b.source, BindingSource::Key { .. }))
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds(&c).len(), 2, "KeyR and the note");
    c.clear_bindings(cart, Some(true), false);
    assert_eq!(kinds(&c), vec![false], "the key is gone");
    c.clear_bindings(cart, Some(false), false);
    assert!(kinds(&c).is_empty(), "and the note");
}

#[test]
fn tile_setups_cancel_puts_back_learned_and_cleared_triggers() {
    // B-108: Learn and the clear buttons change the session at once; Cancel restores.
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _m, cart) = sections_cart(dir.path(), false);
    let names = |c: &Controller| {
        let mut v: Vec<String> = c.bindings_for(cart).iter().map(|b| describe(&b.source)).collect();
        v.sort();
        v
    };
    let saved: Vec<bubble_project::Binding> = c.bindings_for(cart).into_iter().cloned().collect();
    let before = names(&c);
    assert!(!before.is_empty(), "the cart starts with a key");
    // A new key, the note cleared, a note learned: all taken back.
    c.start_learn(cart, Action::Play);
    c.handle_input(&key("KeyG", true, false));
    c.start_learn(cart, Action::Play);
    c.handle_input(&note_on(61));
    assert_ne!(names(&c), before);
    c.restore_bindings(cart, &saved);
    assert_eq!(names(&c), before, "back as it was");
    // Cleared everything, then restored.
    c.clear_bindings(cart, None, false);
    assert!(c.bindings_for(cart).is_empty());
    c.restore_bindings(cart, &saved);
    assert_eq!(names(&c), before);
    // Nothing changed: no undo step.
    let undo = c.undo_len();
    c.restore_bindings(cart, &saved);
    assert_eq!(c.undo_len(), undo);
    // And the restore is itself undoable.
    c.clear_bindings(cart, None, false);
    c.restore_bindings(cart, &saved);
    assert!(c.undo());
    assert!(c.bindings_for(cart).is_empty());
    c.restore_bindings(cart, &saved);
    // An Outro learned then cancelled leaves nothing behind to take its key.
    c.start_learn(cart, Action::Outro);
    c.handle_input(&key("F7", true, false));
    c.restore_bindings(cart, &saved);
    assert!(
        !c.project().bindings.iter().any(|b| describe(&b.source) == describe(&BindingSource::Key {
            key: "F7".into(),
            modifiers: vec![],
        })),
        "no Outro binding left with no tile"
    );
    // A cart no longer in the session is left alone.
    let other = Uuid::new_v4();
    let n = c.project().bindings.len();
    c.restore_bindings(other, &saved);
    assert_eq!(c.project().bindings.len(), n);
}

#[test]
fn a_trigger_shared_by_several_carts_is_cleared_for_one_only() {
    // As an import makes it: one F1 binding for two carts.
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _m, a) = sections_cart(dir.path(), false);
    let p = dir.path().join("tone.wav");
    let b = c.assign_file(0, 0, 1, &p).unwrap();
    c.clear_bindings(a, None, false);
    let mut project = c.project().clone();
    project.bindings.push(bubble_project::Binding {
        id: Uuid::new_v4(),
        source: BindingSource::Key {
            key: "F1".into(),
            modifiers: vec![],
        },
        action: Action::Play,
        targets: vec![a, b],
        policy: None,
        scope: None,
        velocity_to_gain: false,
        extra: Default::default(),
    });
    c.replace_project(project, None);
    c.clear_bindings(a, Some(true), false);
    assert!(c.bindings_for(a).is_empty(), "gone from this cart");
    assert_eq!(c.bindings_for(b).len(), 1, "the other keeps it");
    // Learning a new key for the other replaces its share too.
    c.start_learn(b, Action::Play);
    c.handle_input(&key("KeyG", true, false));
    let keys: Vec<String> = c
        .bindings_for(b)
        .iter()
        .map(|x| describe(&x.source))
        .collect();
    assert_eq!(keys, vec!["G".to_string()]);
}

#[test]
fn midi_notes_are_named_as_spoton_names_them() {
    use bubble_project::{BindingSource, MidiChannel, MidiMessage};
    let note = |number, channel| BindingSource::Midi {
        device: "*".into(),
        channel: MidiChannel(channel),
        message: MidiMessage::NoteOn,
        number,
        threshold: None,
    };
    assert_eq!(describe(&note(0, Some(1))), "C0");
    assert_eq!(describe(&note(13, Some(1))), "C#1");
    assert_eq!(describe(&note(27, None)), "D#2");
    assert_eq!(describe(&note(60, Some(1))), "C5");
    assert_eq!(describe(&note(127, Some(1))), "G10");
    // Only a channel other than 1 is named.
    assert_eq!(describe(&note(60, Some(2))), "C5 ch2");
}

#[test]
fn the_right_button_stops_only_in_left_plays_right_stops() {
    let (mut c, mut m) = setup();
    let cart = c
        .assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav"))
        .unwrap();
    wait_ready(&mut c);
    // Toggle (the default): a click plays and stops; the right button does nothing.
    c.pointer_down(cart, MouseButton::Primary);
    run(&mut c, &mut m, 480);
    c.pointer_down(cart, MouseButton::Secondary);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Playing);
    // Left plays, right stops.
    c.set_machine(Machine {
        mouse_mode: bubble_project::MouseMode::LeftPlayRightStop,
        ..c.machine()
    });
    c.pointer_down(cart, MouseButton::Secondary);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Stopping);
}

// ---- the engine's command ring running full ----

/// A generated 16-bit mono tone of `seconds`, written with hound: no fixture file, so
/// this runs from a cross-built test executable on any machine.
fn tone_wav(path: &Path, seconds: f32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for n in 0..(SR as f32 * seconds) as usize {
        let s = ((n as f32 * 440.0 / SR as f32 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

#[test]
fn a_fade_out_changed_while_a_cart_plays_is_heard_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    tone_wav(&path, 1.0);
    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &path).unwrap();
    wait_ready(&mut c);
    let peak = |s: &[f32]| s.iter().fold(0.0f32, |a, x| a.max(x.abs()));
    c.trigger(cart, TriggerSource::Ui, None);
    let full = peak(&run(&mut c, &mut m, 9600));
    // As quick edit does: a 0.9 s fade-out with 0.8 s to go. The cart is inside it
    // from now on, so it is already quieter half way through what is left (with the
    // old 0.1 s fade it would still be at full level there).
    c.edit_cart(cart, |x| x.fade_out = Some(bubble_project::FadeSpec::ms(900)));
    run(&mut c, &mut m, 14_400);
    let later = peak(&run(&mut c, &mut m, 4800));
    assert!(later < full * 0.75, "{later} against {full}");
    assert!(later > 0.0, "still playing");
}

#[test]
fn in_edit_mode_a_left_click_plays_and_stops_whatever_the_mouse_setting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    tone_wav(&path, 4.0);
    let (mut c, mut m) = setup();
    let cart = c.assign_file(0, 0, 0, &path).unwrap();
    wait_ready(&mut c);
    // There the right button opens quick edit, so the left one has to stop too.
    c.set_machine(Machine {
        mouse_mode: bubble_project::MouseMode::LeftPlayRightStop,
        ..c.machine()
    });
    c.pointer_down_editing(cart);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Playing);
    c.pointer_down_editing(cart);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, cart), CartState::Stopping);
}

#[test]
fn a_session_has_at_most_twelve_pages_and_grids_of_twenty_by_ten() {
    use bubble_project::validate::{MAX_COLS, MAX_PAGES, MAX_ROWS};
    let mut c = Controller::new(Controller::new_project("Test"), None);
    while c.project().pages.len() < MAX_PAGES {
        assert!(c.add_page("More", 4, 6).is_some());
    }
    assert!(!c.can_add_page());
    assert_eq!(c.add_page("Thirteenth", 4, 6), None);
    assert_eq!(c.project().pages.len(), 12);

    // Up to 20 columns by 10 rows, and no further.
    assert!(c.resize_page(0, MAX_ROWS, MAX_COLS).is_ok());
    assert!(c.resize_page(0, MAX_ROWS + 1, MAX_COLS).is_err());
    assert!(c.resize_page(0, MAX_ROWS, MAX_COLS + 1).is_err());
    // A page from an older session, taller than that, may shrink but not grow, in
    // either direction.
    let mut p = c.project().clone();
    p.pages[1].rows = 16;
    c.replace_project(p, None);
    assert!(c.resize_page(1, 16, 6).is_ok());
    assert!(c.resize_page(1, 17, 6).is_err());
    assert!(c.resize_page(1, 16, 7).is_err());
    assert!(c.resize_page(1, 12, 5).is_ok());
    assert!(c.resize_page(1, 13, 5).is_err());
}

#[test]
fn files_past_the_last_page_are_refused_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Controller::new_project("Test"), None);
    c.resize_page(0, 1, 1).unwrap();
    while c.can_add_page() {
        c.add_page("More", 1, 1);
    }
    // Twelve one-cart pages, so the thirteenth and fourteenth files have no room.
    let files: Vec<PathBuf> = (0..14)
        .map(|i| {
            let f = dir.path().join(format!("{i}.wav"));
            tone_wav(&f, 0.1);
            f
        })
        .collect();
    let out = c.assign_files(0, 0, 0, &files);
    assert_eq!(out.len(), 14);
    assert_eq!(out.iter().filter(|r| r.is_ok()).count(), 12);
    assert!(out[12].as_ref().is_err_and(|e| e.contains("at most 12 pages")));
    assert_eq!(c.project().pages.len(), 12);
}

/// How many "engine busy" rejections the playout log holds.
fn busy_count(c: &Controller) -> usize {
    c.log()
        .iter()
        .filter(|e| e.kind == LogKind::Rejected("engine busy".into()))
        .count()
}

/// A controller whose command ring holds only `capacity` commands, with a mixer the test
/// runs by hand: while the mixer is not run, nothing leaves the ring, so it can be filled.
fn setup_small_ring(capacity: usize) -> (Controller, Mixer) {
    let mut config = EngineConfig::new(SR, 2);
    config.command_capacity = capacity;
    let (h, m) = Engine::new(config);
    let mut c = Controller::new(Controller::new_project("Test"), None);
    c.attach_engine(h);
    (c, m)
}

#[test]
fn a_full_command_ring_rejects_loudly_keeps_state_and_lets_a_later_stop_through() {
    let dir = tempfile::tempdir().unwrap();
    let (pa, pb) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    tone_wav(&pa, 2.0);
    tone_wav(&pb, 2.0);
    let (mut c, mut m) = setup_small_ring(8);
    let a = c.assign_file(0, 0, 0, &pa).unwrap();
    let b = c.assign_file(0, 0, 1, &pb).unwrap();
    wait_ready(&mut c);
    // Whatever attaching sent has gone to the mixer: the ring starts empty.
    run(&mut c, &mut m, 64);

    // A is playing.
    assert!(c.trigger(a, TriggerSource::Ui, None));
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Playing);
    assert_eq!(busy_count(&c), 0);

    // Fill the ring with stops of an empty page (they change nothing), without running
    // the mixer, until a command is turned away. The ring holds 8 and every send is
    // counted, so it must fill within a few more than that.
    let mut sends = 0;
    while busy_count(&c) == 0 {
        c.stop_page(5);
        sends += 1;
        assert!(sends <= 64, "the ring never filled");
    }
    assert!(sends > 1 && sends <= 9, "{sends} sends before the ring was full");
    let busy = busy_count(&c);

    // A trigger now is refused and said so; B is left exactly as it was.
    assert!(!c.trigger(b, TriggerSource::Key, None), "a Play was sent into a full ring");
    assert!(busy_count(&c) > busy, "the refusal was not logged");
    assert_eq!(state(&c, b), CartState::Ready);
    assert!(
        !c.log()
            .iter()
            .any(|e| e.cart == Some(b) && matches!(e.kind, LogKind::Started(_))),
        "B is logged as started, but its Play never reached the engine"
    );

    // A Stop for A is refused too, and said so: the person is told, not left guessing.
    let busy = busy_count(&c);
    c.stop_cart(a, true);
    assert!(busy_count(&c) > busy, "a dropped Stop was not logged");

    // The audio thread catches up: what was in the ring is run. A is untouched (the
    // refused Stop never arrived, so it is neither stopping nor ended) and B never started.
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Playing);
    assert_eq!(state(&c, b), CartState::Ready);

    // With room again, the same Stop gets through and A ends; and B can start.
    c.stop_cart(a, true);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Stopping);
    run(&mut c, &mut m, 9600);
    assert_eq!(state(&c, a), CartState::Ready);
    assert!(c.trigger(b, TriggerSource::Key, None));
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, b), CartState::Playing);
}

#[test]
fn a_burst_bigger_than_the_ring_is_accounted_for_trigger_by_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("t.wav");
    tone_wav(&wav, 1.0);
    let (mut c, mut m) = setup_small_ring(8);
    // 24 carts (the whole page), all ready.
    let carts: Vec<Uuid> = (0..24)
        .map(|i| c.assign_file(0, i / 6, i % 6, &wav).unwrap())
        .collect();
    wait_ready(&mut c);
    run(&mut c, &mut m, 64);

    // The mixer does not run during the burst, so only what fits in the ring is taken.
    let taken: Vec<bool> = carts
        .iter()
        .map(|id| c.trigger(*id, TriggerSource::Midi, None))
        .collect();
    let accepted = taken.iter().filter(|t| **t).count();
    assert!((1..=8).contains(&accepted), "{accepted} accepted by a ring of 8");
    // The ring takes the first ones and refuses the rest (no gaps that look like luck).
    assert!(taken[..accepted].iter().all(|t| *t) && taken[accepted..].iter().all(|t| !*t));
    // Every refusal is in the log, and every start that is logged was accepted.
    assert_eq!(busy_count(&c), carts.len() - accepted);
    let started: Vec<Uuid> = c
        .log()
        .iter()
        .filter(|e| matches!(e.kind, LogKind::Started(_)))
        .filter_map(|e| e.cart)
        .collect();
    assert_eq!(started, carts[..accepted], "the log started carts in the order triggered");

    // After the audio thread catches up, exactly the accepted ones play.
    run(&mut c, &mut m, 480);
    for (i, id) in carts.iter().enumerate() {
        let want = if i < accepted { CartState::Playing } else { CartState::Ready };
        assert_eq!(state(&c, *id), want, "cart {i}");
    }
}

// ---- undo and redo (audit T-006) --------------------------------------------------

/// A small deterministic random source (xorshift), so a failing sequence is replayed
/// from its seed. (The workspace's `proptest` is not a dev-dependency of this crate.)
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A random cell on a random existing page.
fn random_cell(c: &Controller, rng: &mut Rng) -> (usize, u16, u16) {
    let pages = &c.project().pages;
    let p = rng.below(pages.len());
    (p, rng.below(pages[p].rows as usize) as u16, rng.below(pages[p].cols as usize) as u16)
}

/// One random edit, described for the failure message. Anything the controller offers
/// that changes the session: assign, clear, label, colour, gain, mute, pan, loop, trim,
/// move (swap), duplicate, add and rename a page.
fn random_edit(c: &mut Controller, rng: &mut Rng, files: &[PathBuf]) -> String {
    let carts: Vec<Uuid> = c.project().carts().map(|(_, cell)| cell.cart.id).collect();
    // Nothing to edit yet: assign.
    let op = if carts.is_empty() { 0 } else { rng.below(13) };
    let pick = |rng: &mut Rng| carts[rng.below(carts.len())];
    match op {
        0 => {
            let (p, r, col) = random_cell(c, rng);
            let f = &files[rng.below(files.len())];
            let res = c.assign_file(p, r, col, f).map(|_| ());
            format!("assign {p},{r},{col} {f:?} -> {res:?}")
        }
        1 => {
            let (p, r, col) = random_cell(c, rng);
            c.clear_cell(p, r, col);
            format!("clear {p},{r},{col}")
        }
        2 => {
            let (id, l) = (pick(rng), format!("label {}", rng.below(5)));
            c.edit_cart(id, |x| x.label = l.clone());
            format!("{id} {l}")
        }
        3 => {
            let id = pick(rng);
            let col = (rng.below(2) == 0).then(|| format!("#{:06x}", rng.below(0x100_0000)));
            c.edit_cart(id, |x| x.color = col.clone());
            format!("{id} colour {col:?}")
        }
        4 => {
            let (id, g) = (pick(rng), rng.below(27) as f32 - 20.0);
            c.edit_cart(id, |x| x.gain_db = g);
            format!("{id} gain {g}")
        }
        5 => {
            let id = pick(rng);
            c.edit_cart(id, |x| x.looping = !x.looping);
            format!("{id} loop toggle")
        }
        6 => {
            let id = pick(rng);
            let (a, b) = (rng.below(2000) as u64, 2000 + rng.below(2000) as u64);
            let trim = (rng.below(4) != 0).then_some(Trim { in_frames: a, out_frames: b });
            c.edit_cart(id, |x| x.trim = trim);
            format!("{id} trim {trim:?}")
        }
        7 => {
            let (from, to) = (random_cell(c, rng), random_cell(c, rng));
            c.move_cell(from, to);
            format!("move {from:?} -> {to:?}")
        }
        8 => {
            let id = pick(rng);
            let (p, r, col) = random_cell(c, rng);
            let clip = c.copy_cart(id).unwrap();
            c.paste_cart(p, r, col, &clip);
            format!("duplicate {id} to {p},{r},{col}")
        }
        9 => {
            let id = pick(rng);
            c.edit_cart(id, |x| {
                x.muted = !x.muted;
                x.pan = 0.5;
            });
            format!("{id} mute toggle and pan")
        }
        10 => {
            c.add_page("Extra", 3, 4);
            "add page".into()
        }
        11 => {
            let p = rng.below(c.project().pages.len());
            let n = format!("Page {}", rng.below(4));
            c.rename_page(p, &n);
            format!("rename page {p} {n}")
        }
        _ => {
            let n = format!("Show {}", rng.below(3));
            c.rename_project(&n);
            format!("rename project {n}")
        }
    }
}

#[test]
fn random_edits_undo_to_the_original_and_redo_to_the_final() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..3)
        .map(|i| {
            let p = dir.path().join(format!("t{i}.wav"));
            tone_wav(&p, 0.1 + i as f32 * 0.05);
            p
        })
        .collect();
    // Each case is a few dozen edits; the history keeps 100 steps.
    for seed in 0..64u64 {
        let mut rng = Rng::new(seed);
        let (mut c, _m) = setup();
        let original = c.project().clone();
        let mut log = Vec::new();
        for _ in 0..(5 + rng.below(30)) {
            log.push(random_edit(&mut c, &mut rng, &files));
        }
        let ctx = || format!("seed {seed}; edits:\n  {}", log.join("\n  "));
        wait_ready(&mut c);
        let last = c.project().clone();

        // Undo all the way, remembering each step on the way down.
        let mut down = vec![last.clone()];
        while c.undo() {
            down.push(c.project().clone());
        }
        assert!(!c.can_undo(), "{}", ctx());
        assert_eq!(*c.project(), original, "undo all != original\n{}", ctx());

        // Redo all the way: every step is the one undo passed, in reverse.
        let mut steps = 0;
        while c.redo() {
            steps += 1;
            let want = &down[down.len() - 1 - steps];
            assert_eq!(c.project(), want, "redo step {steps} differs\n{}", ctx());
        }
        assert_eq!(steps, down.len() - 1, "{}", ctx());
        assert!(!c.can_redo(), "{}", ctx());
        assert_eq!(*c.project(), last, "redo all != final\n{}", ctx());
        // Everything is still where it can be played from.
        wait_ready(&mut c);
        assert!(c.missing_assets().is_empty(), "{}", ctx());
    }
}

#[test]
fn undo_while_carts_play_resends_gain_and_loop_only_to_the_playing_ones() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("long.wav");
    tone_wav(&wav, 3.0);
    // A ring of 16 commands. Two per cart for the whole page of 24 would be 48 and
    // `Controller::undo` would be refused ("engine busy"); for one playing cart it is 2
    // (plus the master level and limiter).
    let (mut c, mut m) = setup_small_ring(16);
    let carts: Vec<Uuid> = (0..24)
        .map(|i| c.assign_file(0, i / 6, i % 6, &wav).unwrap())
        .collect();
    wait_ready(&mut c);
    run(&mut c, &mut m, 64);
    let a = carts[0];
    let peak = |c: &mut Controller, m: &mut Mixer| {
        run(c, m, 4800); // the ramp to a new gain settles
        run(c, m, 480).iter().fold(0.0f32, |p, s| p.max(s.abs()))
    };

    assert!(c.trigger(a, TriggerSource::Ui, None));
    let normal = peak(&mut c, &mut m);
    assert!(normal > 0.05, "the tone is audible: {normal}");
    // One edit (one undo step): quieter by 12 dB, and looping. Both reach the voice now.
    c.edit_cart(a, |x| {
        x.gain_db = -12.0;
        x.looping = true;
    });
    let quiet = peak(&mut c, &mut m);
    assert!((normal / quiet - 3.98).abs() < 0.4, "-12 dB: {normal} -> {quiet}");
    // Past the end of the 3 s file, twice over: it loops, so it still plays.
    run(&mut c, &mut m, 6 * SR as usize);
    assert_eq!(state(&c, a), CartState::Playing);
    assert!(c.runtime()[&a].looping);
    assert_eq!(busy_count(&c), 0);

    // Undo: the playing cart gets its old gain and loop back; no other cart is sent
    // anything (that would fill the ring and be logged), and none starts.
    assert!(c.undo());
    assert_eq!(c.project().cart(a).unwrap().gain_db, 0.0);
    assert_eq!(busy_count(&c), 0, "undo sent commands for carts that are not playing");
    let again = peak(&mut c, &mut m);
    assert!((again / quiet - 3.98).abs() < 0.4, "gain back to 0 dB: {quiet} -> {again}");
    assert!(!c.runtime()[&a].looping, "loop off again");
    for id in &carts[1..] {
        assert_eq!(state(&c, *id), CartState::Ready);
    }
    // Looping is off, so the voice runs to the end of the file and stops.
    run(&mut c, &mut m, 4 * SR as usize);
    assert_eq!(state(&c, a), CartState::Ready);

    // Redo with nothing playing: the project changes, and still no command is refused.
    assert!(c.redo());
    assert_eq!(c.project().cart(a).unwrap().gain_db, -12.0);
    assert_eq!(busy_count(&c), 0);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Ready);
    // The cart picks up what redo restored the next time it starts.
    assert!(c.trigger(a, TriggerSource::Ui, None));
    let started = peak(&mut c, &mut m);
    assert!((started / normal - 0.251).abs() < 0.03, "{started} vs {normal}");
}

#[test]
fn a_stop_a_full_ring_turned_away_is_kept_and_sent_when_there_is_room_but_a_trigger_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let (pa, pb, pc) = (
        dir.path().join("a.wav"),
        dir.path().join("b.wav"),
        dir.path().join("c.wav"),
    );
    for p in [&pa, &pb, &pc] {
        tone_wav(p, 4.0);
    }
    let (mut c, mut m) = setup_small_ring(8);
    let a = c.assign_file(0, 0, 0, &pa).unwrap();
    let b = c.assign_file(0, 0, 1, &pb).unwrap();
    let late = c.assign_file(0, 0, 2, &pc).unwrap();
    wait_ready(&mut c);
    run(&mut c, &mut m, 64);

    // A and B are playing.
    assert!(c.trigger(a, TriggerSource::Ui, None));
    assert!(c.trigger(b, TriggerSource::Ui, None));
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Playing);
    assert_eq!(state(&c, b), CartState::Playing);

    // Fill the ring without running the mixer, until a command is turned away.
    let mut sends = 0;
    while busy_count(&c) == 0 {
        c.stop_page(5);
        sends += 1;
        assert!(sends <= 64, "the ring never filled");
    }
    // Keep it full: a few more turned-away page stops (the same one, kept once).
    for _ in 0..3 {
        c.stop_page(5);
    }

    // A trigger is refused and must never start late. Stop A, then Stop All, are turned
    // away too, but kept: the later Stop All takes the place of the cart stop.
    assert!(!c.trigger(late, TriggerSource::Key, None));
    let busy = busy_count(&c);
    c.stop_cart(a, true);
    c.stop_all(true);
    assert!(busy_count(&c) > busy, "a deferred stop was not logged");
    let infos = |c: &Controller| {
        c.log()
            .iter()
            .filter(|e| matches!(&e.kind, LogKind::Info(t) if t.contains("engine busy")))
            .count()
    };
    // The page stop, the cart stop and the Stop All were each said once; the repeats
    // of the page stop were not.
    assert_eq!(infos(&c), 3, "{:?}", c.log());

    // While the ring stays full nothing gets through: tick does not block or spin.
    c.tick();
    assert_eq!(state(&c, a), CartState::Playing);
    assert_eq!(state(&c, b), CartState::Playing);

    // The audio thread catches up. The tick sends what was kept (the mixer has not run
    // it yet), and the next block carries it out: both carts stop, the refused trigger
    // never starts.
    run(&mut c, &mut m, 480);
    run(&mut c, &mut m, 480);
    assert_eq!(infos(&c), 4, "the delivery was not logged once");
    assert_eq!(state(&c, a), CartState::Stopping);
    assert_eq!(state(&c, b), CartState::Stopping);
    run(&mut c, &mut m, 19200);
    assert_eq!(state(&c, a), CartState::Ready);
    assert_eq!(state(&c, b), CartState::Ready);
    assert_eq!(state(&c, late), CartState::Ready);
    assert!(
        !c.log()
            .iter()
            .any(|e| e.cart == Some(late) && matches!(e.kind, LogKind::Started(_))),
        "the refused trigger was replayed"
    );
}

// ---- relinking and moving files, worked out off the lock (T-007) ----

/// A short mono 16-bit WAV of its own: `seed` changes the tone, so no two differ.
fn relink_wav(path: &Path, seed: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for n in 0..2400u32 {
        let f = 220.0 + 110.0 * seed as f32;
        let s = ((n as f32 * f / SR as f32 * std::f32::consts::TAU).sin() * 9_000.0) as i16;
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

/// A saved session in `<root>/Show` with three carts on files in `<root>/Audio`, then the
/// audio folder moved to `<root>/Moved/Sounds` and the session reopened (so the assets
/// are missing). Returns the controller, the asset ids in order and the session file.
fn session_with_moved_audio(root: &Path) -> (Controller, Vec<Uuid>, PathBuf) {
    let audio = root.join("Audio");
    for (i, n) in ["a.wav", "b.wav", "c.wav"].iter().enumerate() {
        relink_wav(&audio.join(n), i as u32);
    }
    let path = root.join("Show").join("Show.bubble");
    let (mut c, _m) = setup();
    c.save_as(&path).unwrap();
    for (i, n) in ["a.wav", "b.wav", "c.wav"].iter().enumerate() {
        c.assign_file(0, 0, i as u16, &audio.join(n)).unwrap();
    }
    c.save().unwrap();
    let ids: Vec<Uuid> = c.project().assets.iter().map(|a| a.id).collect();
    std::fs::create_dir_all(root.join("Moved")).unwrap();
    std::fs::rename(&audio, root.join("Moved/Sounds")).unwrap();
    let mut p = c.project().clone();
    p.assets.iter_mut().for_each(|a| a.absolute_hint = None);
    c.replace_project(p, Some(path.clone()));
    wait_ready(&mut c);
    assert_eq!(c.missing_assets().len(), 3);
    (c, ids, path)
}

#[test]
fn a_relink_is_worked_out_off_the_session_and_applied_in_one_quick_step() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, ids, _) = session_with_moved_audio(dir.path());
    let before = c.project().clone();
    let chosen = dir.path().join("Moved/Sounds/a.wav");

    // Worked out from a shared copy, with no lock on the controller: the session itself
    // is not touched until the result is applied.
    let prepared =
        Controller::prepare_relink(&c.project_shared(), c.project_dir().as_deref(), ids[0], &chosen)
            .unwrap();
    assert_eq!(*c.project(), before, "preparing changed the session");
    assert!(!c.is_dirty());

    let n = c.relink_prepared(prepared).unwrap();
    assert_eq!(n, 3, "the rest of the moved folder is relinked with it");
    assert!(c.is_dirty());
    assert_eq!(c.project().assets[0].path, "../Moved/Sounds/a.wav");
    assert_eq!(c.project().assets[2].path, "../Moved/Sounds/c.wav");
    // Only the file chosen was fingerprinted again; the others kept theirs.
    for (now, then) in c.project().assets.iter().zip(&before.assets).take(3) {
        assert_eq!(now.fingerprint, then.fingerprint);
    }
    wait_ready(&mut c);
    assert!(c.missing_assets().is_empty());
    assert_eq!(c.asset_files().len(), 3);
}

#[test]
fn a_relink_to_a_file_that_is_not_there_is_refused_and_leaves_the_session_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, ids, _) = session_with_moved_audio(dir.path());
    let before = c.project().clone();
    let nowhere = dir.path().join("Moved/Sounds/not-there.wav");
    assert!(
        Controller::prepare_relink(&c.project_shared(), c.project_dir().as_deref(), ids[0], &nowhere)
            .is_err()
    );
    assert!(c.relink(ids[0], &nowhere).is_err());
    assert_eq!(*c.project(), before);
    assert_eq!(c.missing_assets().len(), 3);
}

#[test]
fn a_relink_leaves_a_same_named_file_of_other_content_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, ids, _) = session_with_moved_audio(dir.path());
    // b.wav in the moved folder is a different recording from the one the session has.
    relink_wav(&dir.path().join("Moved/Sounds/b.wav"), 7);
    let n = c
        .relink(ids[0], &dir.path().join("Moved/Sounds/a.wav"))
        .unwrap();
    assert_eq!(n, 2, "a and c only");
    wait_ready(&mut c);
    assert_eq!(c.missing_assets(), vec![ids[1]], "b was taken though it differs");
}

#[test]
fn a_relink_worked_out_for_another_session_folder_is_worked_out_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, ids, _) = session_with_moved_audio(dir.path());
    let chosen = dir.path().join("Moved/Sounds/a.wav");
    let prepared =
        Controller::prepare_relink(&c.project_shared(), c.project_dir().as_deref(), ids[0], &chosen)
            .unwrap();
    // Meanwhile the session is saved somewhere deeper: its relative paths change.
    let deeper = dir.path().join("Deeper/Still/Show.bubble");
    std::fs::create_dir_all(deeper.parent().unwrap()).unwrap();
    let p = c.project().clone();
    c.replace_project(p, Some(deeper.clone()));
    assert_eq!(c.relink_prepared(prepared).unwrap(), 3);
    assert_eq!(c.project().assets[0].path, "../../Moved/Sounds/a.wav");
    assert_eq!(c.asset_files().len(), 3, "paths made for the old folder were kept");
}

#[test]
fn files_assets_are_to_move_to_are_looked_at_off_the_session_and_then_applied() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("Show/Show.bubble");
    let external = root.join("Elsewhere");
    for (i, n) in ["a.wav", "b.wav", "c.wav"].iter().enumerate() {
        relink_wav(&external.join(n), i as u32);
    }
    let (mut c, _m) = setup();
    c.save_as(&path).unwrap();
    for (i, n) in ["a.wav", "b.wav", "c.wav"].iter().enumerate() {
        c.assign_file(0, 0, i as u16, &external.join(n)).unwrap();
    }
    c.save().unwrap();
    wait_ready(&mut c);
    let ids: Vec<Uuid> = c.project().assets.iter().map(|a| a.id).collect();
    assert_eq!(c.external_assets().len(), 3);
    let before = c.project().clone();

    // Copies of a and b are made inside the session; c's copy is never made.
    let audio = root.join("Show/Audio");
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::copy(external.join("a.wav"), audio.join("a.wav")).unwrap();
    std::fs::copy(external.join("b.wav"), audio.join("b.wav")).unwrap();
    let moves = vec![
        (ids[0], audio.join("a.wav")),
        (ids[1], audio.join("b.wav")),
        (ids[2], audio.join("c.wav")),
    ];
    let prepared = Controller::prepare_moves(c.project_dir().as_deref(), &moves);
    assert_eq!(*c.project(), before, "preparing changed the session");
    assert!(!c.is_dirty());

    c.retarget_prepared(prepared);
    assert!(c.is_dirty());
    assert_eq!(c.project().assets[0].path, "Audio/a.wav");
    assert_eq!(c.project().assets[1].path, "Audio/b.wav");
    // The copy that does not exist is not followed: that asset stays where it was.
    assert_eq!(c.project().assets[2], before.assets[2]);
    // Same audio, so the fingerprints are those the assets already had.
    assert_eq!(c.project().assets[0].fingerprint, before.assets[0].fingerprint);
    assert_eq!(c.external_assets().len(), 1);

    // Moving to where they already are changes nothing and is not an edit.
    c.save().unwrap();
    let again = Controller::prepare_moves(c.project_dir().as_deref(), &moves[..2]);
    c.retarget_prepared(again);
    assert!(!c.is_dirty());
}

#[test]
fn moves_looked_at_for_another_session_folder_are_looked_at_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let external = root.join("Elsewhere");
    relink_wav(&external.join("a.wav"), 1);
    let path = root.join("Show/Show.bubble");
    let (mut c, _m) = setup();
    c.save_as(&path).unwrap();
    let cart = c.assign_file(0, 0, 0, &external.join("a.wav")).unwrap();
    let id = c.project().cart(cart).unwrap().asset.unwrap();
    let copy = root.join("Show/Audio/a.wav");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(external.join("a.wav"), &copy).unwrap();

    let prepared = Controller::prepare_moves(c.project_dir().as_deref(), &[(id, copy.clone())]);
    // The session is saved elsewhere before the result is applied.
    let other = root.join("Other/Deep/Show.bubble");
    let p = c.project().clone();
    c.replace_project(p, Some(other));
    c.retarget_prepared(prepared);
    assert_eq!(c.project().assets[0].path, "../../Show/Audio/a.wav");
    assert!(c.asset_files().iter().any(|(a, f)| *a == id && f.ends_with("a.wav")));
}

/// A cart with a hot key, from a control button (no audio file needed).
fn keyed_cart(c: &mut Controller, col: u16, key: &str) -> (Uuid, BindingSource) {
    let id = c
        .create_control(0, 0, col, bubble_project::Control::StopAll, None)
        .unwrap();
    let src = BindingSource::Key {
        key: key.into(),
        modifiers: vec![],
    };
    c.set_binding(id, src.clone(), Action::Toggle);
    (id, src)
}

fn fires(c: &Controller, src: &BindingSource) -> Vec<Uuid> {
    c.project()
        .bindings
        .iter()
        .filter(|b| b.source == *src)
        .flat_map(|b| b.targets.clone())
        .collect()
}

#[test]
fn cut_and_paste_keeps_the_hot_key_but_copy_and_paste_does_not_take_it() {
    let mut c = Controller::new(Controller::new_project("x"), None);
    let (a, src) = keyed_cart(&mut c, 0, "F5");
    // Cut, then paste elsewhere: the pasted cart has the key.
    let clip = c.cut_cart(a).unwrap();
    c.clear_cell(0, 0, 0);
    assert!(fires(&c, &src).is_empty(), "the cut cart's key goes with it");
    let pasted = c.paste_cart(0, 1, 1, &clip).unwrap();
    assert_eq!(fires(&c, &src), vec![pasted]);
    // A copy pasted: the key stays with the original only.
    let copy = c.copy_cart(pasted).unwrap();
    let second = c.paste_cart(0, 1, 2, &copy).unwrap();
    assert_eq!(fires(&c, &src), vec![pasted]);
    assert_ne!(second, pasted);
    // Undo the pastes (one step or two, as the clock merges them) and the cut: A is
    // back with its key.
    while c.project().cart(pasted).is_some() {
        assert!(c.undo());
    }
    assert!(fires(&c, &src).is_empty(), "the pastes are undone");
    assert!(c.undo());
    assert_eq!(fires(&c, &src), vec![a], "the cut is undone, key and all");
    // Pasting the cut cart now is a copy: A keeps F5, the paste has none.
    let again = c.paste_cart(0, 2, 2, &clip).unwrap();
    assert_eq!(fires(&c, &src), vec![a]);
    assert_ne!(again, a);
}

#[test]
fn pasting_over_a_cart_removes_its_hot_key() {
    let mut c = Controller::new(Controller::new_project("x"), None);
    let (a, _) = keyed_cart(&mut c, 0, "F7");
    let (_, src_b) = keyed_cart(&mut c, 1, "F8");
    let copy = c.copy_cart(a).unwrap();
    c.paste_cart(0, 0, 1, &copy).unwrap();
    assert!(fires(&c, &src_b).is_empty(), "F8 no longer points at a cart that is gone");
}

#[test]
fn a_cut_cart_does_not_take_back_a_key_given_to_another_cart_meanwhile() {
    let mut c = Controller::new(Controller::new_project("x"), None);
    let (a, src) = keyed_cart(&mut c, 0, "F6");
    let clip = c.cut_cart(a).unwrap();
    c.clear_cell(0, 0, 0);
    let (b, _) = keyed_cart(&mut c, 3, "F6");
    c.paste_cart(0, 1, 1, &clip).unwrap();
    assert_eq!(fires(&c, &src), vec![b], "F6 stays with the cart it was given to");
}

#[test]
fn rearming_twice_in_a_row_still_prepares_every_file() {
    let (mut c, _m) = setup();
    let a = c.assign_file(0, 0, 0, &test_file("1kHz_16_48_AB_M18.wav")).unwrap();
    let b = c.assign_file(0, 0, 1, &test_file("ding_16_48_AB.wav")).unwrap();
    // The first arming's jobs are left behind by the second; the loaders skip them.
    c.refresh_assets();
    c.refresh_assets();
    wait_ready(&mut c);
    for id in [a, b] {
        assert_eq!(state(&c, id), CartState::Ready, "every file ends ready");
    }
}

#[test]
fn a_cart_on_an_output_with_nowhere_safe_to_play_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    tone_wav(&path, 4.0);
    let (h, mut m) = Engine::new(EngineConfig::new(SR, 2));
    let mut c = Controller::new(Controller::new_project("Test"), None);
    // Output A plays; Output B's device is missing and the only stand-in would be
    // Output A's channels, so B is silent.
    c.attach_outputs(
        vec![h],
        vec![
            Route {
                engine: 0,
                offset: 0,
                channels: 2,
            },
            Route::SILENT,
        ],
    );
    let a = c.assign_file(0, 0, 0, &path).unwrap();
    let b = c.assign_file(0, 0, 1, &path).unwrap();
    c.edit_cart(b, |x| x.output = "B".into());
    wait_ready(&mut c);
    assert!(!c.trigger(b, TriggerSource::Mouse, None));
    assert!(c.log().iter().any(|e| e.cart == Some(b)
        && e.kind == LogKind::Rejected("output not available".into())));
    assert!(c.trigger(a, TriggerSource::Mouse, None));
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Playing);
    assert_ne!(state(&c, b), CartState::Playing);
}

#[test]
fn changing_an_output_stops_only_what_plays_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    tone_wav(&path, 4.0);
    let (h, mut m) = Engine::new(EngineConfig::new(SR, 4));
    let mut c = Controller::new(Controller::new_project("Test"), None);
    let route = |offset| Route {
        engine: 0,
        offset,
        channels: 2,
    };
    c.attach_outputs(vec![h], vec![route(0), route(2)]);
    let a = c.assign_file(0, 0, 0, &path).unwrap();
    let b = c.assign_file(0, 0, 1, &path).unwrap();
    c.edit_cart(b, |x| x.output = "B".into());
    wait_ready(&mut c);
    c.trigger(a, TriggerSource::Mouse, None);
    c.trigger(b, TriggerSource::Mouse, None);
    run(&mut c, &mut m, 480);
    assert_eq!((state(&c, a), state(&c, b)), (CartState::Playing, CartState::Playing));
    // Output B's settings change: what plays on it stops at once, A plays on.
    assert_eq!(c.kill_outputs(&[1]), 1);
    run(&mut c, &mut m, 480);
    assert_eq!(state(&c, a), CartState::Playing);
    assert_ne!(state(&c, b), CartState::Playing);
}

#[test]
fn adding_a_session_past_twelve_pages_adds_nothing_and_says_why() {
    let mut c = Controller::new(Controller::new_project("Test"), None);
    while c.project().pages.len() < 10 {
        assert!(c.add_page("More", 4, 6).is_some());
    }
    let mut other = Controller::new_project("Other");
    while other.pages.len() < 3 {
        other.pages.push(bubble_project::Page::new("Added", 4, 6));
    }
    let e = c.append_project(other.clone()).unwrap_err();
    assert!(e.contains("more than 12 pages"), "{e}");
    assert_eq!(c.project().pages.len(), 10);
    other.pages.truncate(2);
    assert_eq!(c.append_project(other), Ok(10));
    assert_eq!(c.project().pages.len(), 12);
}
