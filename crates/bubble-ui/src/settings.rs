//! The Settings window (this computer: `Prefs`) and Session Settings (this session:
//! `ProjectSettings`, its groups and pages), each in its own window (ui/settings.slint).
//!
//! Both change things as they are edited, except the outputs, sample rate and buffer
//! size: applying those stops whatever plays on the outputs that change (everything,
//! for a new rate or buffer), so they are a draft until Apply. Text fields are only refilled from Rust when what they show changed
//! from outside (an undo, the menus), so typing in them is never interrupted.

use std::time::{Duration, Instant};

use bubble_core::Intent;
use bubble_core::Snapshot;
use bubble_core::app::Core;
use bubble_core::menu::{self, Cmd};
use bubble_core::outputs;
use bubble_core::prefs::{Appearance, OutputPref};
use bubble_project::{DuplicatePolicy, MouseMode, Retrigger, Scope};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    GroupRow, OutputRow, OutputUse, PageRow, PopupRow, PortRow, SettingsWindow, StatusLine,
};

/// A label in this platform's style: Title Case on a Mac, sentence case on Windows.
fn name(mac: &str, other: &str) -> String {
    if cfg!(target_os = "macos") {
        mac
    } else {
        other
    }
    .to_string()
}

fn rows(list: Vec<(String, bool, bool)>) -> ModelRc<PopupRow> {
    let rows: Vec<PopupRow> = list
        .into_iter()
        .enumerate()
        .map(|(i, (text, enabled, checked))| PopupRow {
            id: i as i32,
            text: text.into(),
            enabled,
            checked,
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// The device of an output just added in Settings, before one is chosen: shown blank,
/// and Apply waits for a choice. Never saved.
const UNCHOSEN: &str = "(no device chosen)";

/// Replaces a model only when what it shows changed (a new model rebuilds its rows,
/// text fields included).
fn refresh<T: Clone + PartialEq + 'static>(
    shown: &mut Vec<T>,
    new: Vec<T>,
    set: impl FnOnce(ModelRc<T>),
) {
    if *shown != new {
        *shown = new.clone();
        set(ModelRc::new(VecModel::from(new)));
    }
}

/// Audio status: the summary, whether there are dropouts, and the details (the open
/// devices first, each "Output A, B").
fn status(core: &Core, details: bool) -> (String, bool, Vec<StatusLine>) {
    let line = |label: String, value: String, bad: bool| StatusLine {
        label: label.into(),
        value: value.into(),
        bad,
    };
    let c = core.lock();
    let diags: Vec<_> = c
        .engines()
        .iter()
        .map(|e| e.status().diagnostics())
        .collect();
    let (used, limit) = c.audio_memory();
    drop(c);
    let xruns: u64 = diags.iter().map(|d| d.xruns).sum();
    let late: u64 = diags.iter().map(|d| d.stream_underruns).sum();
    let lost: u64 = diags.iter().map(|d| d.stream_underrun_frames).sum();
    let count = |n: u64| {
        if n == 1 {
            "1 dropout".to_string()
        } else {
            format!("{n} dropouts")
        }
    };
    let total = xruns + late;
    let summary = match (xruns, late) {
        (0, 0) => "All well · 0 dropouts this run".to_string(),
        (x, 0) => format!("{} this run: {x} device short", count(total)),
        (0, l) => format!(
            "{} this run: {l} late disk read{}",
            count(total),
            if l == 1 { "" } else { "s" }
        ),
        (x, l) => format!(
            "{} this run: {x} device short, {l} late disk read{}",
            count(total),
            if l == 1 { "" } else { "s" }
        ),
    };
    if !details {
        return (summary, total > 0, Vec::new());
    }
    let mut lines = Vec::new();
    // As played: outputs on the test device are named with Output A's stream.
    let outputs = core.prefs.playing_outputs();
    for (i, (a, key)) in core.audio.iter().zip(&core.audio_keys).enumerate() {
        let letters: Vec<String> = outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| &o.device == key)
            .map(|(n, _)| bubble_project::output_letter(n))
            .collect();
        let label = if letters.len() > 1 {
            format!("Outputs {}", letters.join(", "))
        } else {
            format!(
                "Output {}",
                letters.first().cloned().unwrap_or_else(|| "A".into())
            )
        };
        let latency = diags
            .get(i)
            .map(|d| d.output_latency_us)
            .filter(|us| *us > 0)
            .map_or(String::new(), |us| {
                format!(" · {:.1} ms", us as f32 / 1000.0)
            });
        lines.push(line(
            label,
            format!(
                "{} · {} kHz · {} ch · {}{latency}",
                a.device_name,
                a.sample_rate as f32 / 1000.0,
                a.channels,
                a.sample_format
            ),
            false,
        ));
    }
    let rate = diags.first().map_or(48_000, |d| d.sample_rate.max(1));
    let ms = |frames: u64| frames as f32 * 1000.0 / rate as f32;
    let asked = match core.prefs.buffer_frames {
        Some(f) => format!("{f} frames ({:.1} ms)", ms(f as u64)),
        None => name("Device Default", "Device default"),
    };
    lines.push(line(
        name("Buffer Asked For", "Buffer asked for"),
        asked,
        false,
    ));
    let (lo, hi) = diags.iter().fold((u32::MAX, 0), |a, d| {
        (
            a.0.min(d.min_callback_frames.max(1)),
            a.1.max(d.max_callback_frames),
        )
    });
    lines.push(line(
        name("Buffer Used", "Buffer used"),
        if hi == 0 {
            "–".into()
        } else if lo == hi {
            format!("{hi} frames")
        } else {
            format!("{lo} to {hi} frames")
        },
        false,
    ));
    let busiest = diags.iter().map(|d| d.max_process_ns).max().unwrap_or(0);
    let budget = diags
        .iter()
        .map(|d| d.last_callback_frames)
        .max()
        .unwrap_or(0);
    lines.push(line(
        name("Busiest Callback", "Busiest callback"),
        format!("{} µs of {:.1} ms", busiest / 1000, ms(budget as u64)),
        false,
    ));
    let (playing, capacity, stolen) = core.lock().engines().iter().fold((0, 0, 0), |a, e| {
        let d = e.status().diagnostics();
        (
            a.0 + d.active_voices,
            a.1 + e.status().voice_capacity(),
            a.2 + d.voices_stolen,
        )
    });
    // Plays at once (an overlapping cart can have several), out of the most there
    // can be, and how many were cut short to make room.
    lines.push(line(
        "Playing".into(),
        format!("{playing} of {capacity} at once · {stolen} cut short"),
        false,
    ));
    lines.push(line(
        name("Device Ran Short", "Device ran short"),
        if xruns == 0 {
            "None".into()
        } else {
            count(xruns)
        },
        xruns > 0,
    ));
    lines.push(line(
        name("File Read Late", "File read late"),
        if late == 0 {
            "None".into()
        } else {
            format!("{} · {:.0} ms lost", count(late), ms(lost))
        },
        late > 0,
    ));
    let mb = |b: u64| (b as f64 / 1_048_576.0).round() as u64;
    lines.push(line(
        name("Audio Memory", "Audio memory"),
        format!("{} MB of {} MB", mb(used), mb(limit)),
        false,
    ));
    let wait = core
        .midi
        .max_lock_wait_us
        .load(std::sync::atomic::Ordering::Relaxed);
    let open = core.midi.open_ports().len();
    let found = core.midi_ports.len();
    lines.push(line(
        "MIDI".into(),
        if open == 0 {
            "Off".to_string()
        } else {
            format!(
                "{open} of {found} {} · {:.1} ms wait",
                if found == 1 { "device" } else { "devices" },
                wait as f32 / 1000.0
            )
        },
        false,
    ));
    (summary, total > 0, lines)
}

pub fn appearance_text(a: Appearance) -> String {
    menu::APPEARANCES
        .iter()
        .find(|(_, x)| *x == a)
        .map_or("Follow System", |(n, _)| n)
        .to_string()
}

fn mouse_text(m: MouseMode) -> String {
    match m {
        MouseMode::Toggle => name("Left Click Plays and Stops", "Left click plays and stops"),
        MouseMode::LeftPlayRightStop => name(
            "Left Click Plays, Right Click Stops",
            "Left click plays, right click stops",
        ),
    }
}

fn bar_position_text(top: bool) -> String {
    if top { "Top" } else { "Bottom" }.into()
}

fn rate_text(r: u32) -> String {
    let khz = format!("{} kHz", r as f32 / 1000.0);
    if r == bubble_core::prefs::DEFAULT_SAMPLE_RATE {
        format!("{khz} (default)")
    } else {
        khz
    }
}

/// An output's format as the Audio page shows it: "Mono (Ch 1)", "Stereo (Ch 1+2)",
/// "5.1 (Ch 1-6)".
fn format_text(first: u16, width: u16) -> String {
    format!("{} ({})", width_text(width), range_text(first, width))
}

/// An output's format: "Mono", "Stereo", "5.1".
fn width_text(width: u16) -> String {
    match width {
        1 => "Mono".into(),
        2 => "Stereo".into(),
        6 => "5.1".into(),
        n => format!("{n} channels"),
    }
}

/// An output's channels: "Ch 3", "Ch 3+4", "Ch 1-6" (a plain hyphen, owner 2026-12-19).
fn range_text(first: u16, width: u16) -> String {
    let a = first + 1;
    match width {
        1 => format!("Ch {a}"),
        2 => format!("Ch {a}+{}", a + 1),
        n => format!("Ch {a}-{}", a + n - 1),
    }
}

/// The formats a device with `channels` channels can carry: mono from 1 channel,
/// stereo from 2, 5.1 from 6.
fn widths_for(channels: u16) -> Vec<u16> {
    [1, 2, 6].into_iter().filter(|w| channels >= *w).collect()
}

fn level_text(db: f32) -> String {
    if db.abs() < 0.05 {
        "0 dB".into()
    } else {
        format!("{:.1} dB", db).replace('-', "−")
    }
}

// ---------------------------------------------------------------------------------
// Settings (this computer)
// ---------------------------------------------------------------------------------

/// What a Settings pop-up choice does.
#[derive(Clone)]
enum Pick {
    Appearance(Appearance),
    Bar(u8),
    BarTop(bool),
    TileProgress(u8),
    Warning(f32),
    Mouse(MouseMode),
    Rate(u32),
    /// Output (row) to a device ("" = the system default), on its first free channels.
    Device(usize, String),
    /// A line between menu items: does nothing.
    Separator,
    /// Output (row) to a format (1, 2 or 6 channels), on the first free channels.
    Width(usize, u16),
    Channels(usize, u16, u16),
}

pub struct Settings {
    pub win: SettingsWindow,
    /// The outputs and sample rate as edited (applied by Apply).
    outputs: Vec<OutputPref>,
    /// For each row, its place in the outputs in use (None: added here), so carts stay
    /// with their output when its device or channels change.
    origins: Vec<Option<usize>>,
    /// The test's mutes as last shown.
    shown_mutes: Vec<bool>,
    rate: u32,
    picks: Vec<Pick>,
    shown_outputs: Vec<OutputRow>,
    shown_ports: Vec<PortRow>,
    shown_level: Option<f32>,
    shown_status: (Vec<StatusLine>, Vec<StatusLine>, Vec<StatusLine>),
    /// The output level moves with the slider; it is saved once it rests.
    save_at: Option<Instant>,
}

impl Settings {
    pub fn new(win: SettingsWindow, core: &Core) -> Self {
        let mut s = Settings {
            win,
            outputs: Vec::new(),
            origins: Vec::new(),
            shown_mutes: Vec::new(),
            rate: 0,
            picks: Vec::new(),
            shown_outputs: Vec::new(),
            shown_ports: Vec::new(),
            shown_level: None,
            shown_status: Default::default(),
            save_at: None,
        };
        s.revert(core);
        s
    }

    /// Back to the outputs and rate in use.
    pub fn revert(&mut self, core: &Core) {
        self.outputs = core.prefs.effective_outputs();
        self.origins = (0..self.outputs.len()).map(Some).collect();
        self.rate = core.prefs.rate();
        // Rows may have changed: none stays open.
        self.win.set_open_output(-1);
    }

    /// What the Move tiles dialog may move tiles to: `outputs` (those in use) with
    /// every letter not set up in this draft marked so (a deleted output, a new one
    /// with no device yet), so tiles never go to a letter that is about to have no
    /// output (owner, 2026-12-19).
    pub fn mark_unset(&self, outputs: &mut [OutputPref]) {
        for (i, o) in outputs.iter_mut().enumerate() {
            if self.outputs.get(i).is_none_or(|d| d.is_not_set_up() || d.device == UNCHOSEN) {
                *o = OutputPref::not_set_up();
            }
        }
    }

    /// Whether Apply can go ahead: Output A must have a real device, so the outputs on
    /// the test device and the letters not set up have somewhere to play (deleting A
    /// leaves it not set up).
    fn can_apply(&self) -> bool {
        !self.outputs.first().is_some_and(|o| o.is_test_device() || o.is_not_set_up())
            && !self.outputs.iter().any(|o| o.device == UNCHOSEN)
    }

    /// What Apply will stop, said above the Apply button.
    fn apply_note(&self, core: &Core) -> String {
        use bubble_core::outputs::ApplyEffect;
        if let Some(i) = self.outputs.iter().position(|o| o.device == UNCHOSEN) {
            return format!("Choose a device for Output {}.", bubble_project::output_letter(i));
        }
        if self.outputs.first().is_some_and(|o| o.is_not_set_up()) {
            return "Choose a device for Output A.".into();
        }
        if !self.can_apply() {
            return "Output A needs a real device.".into();
        }
        match core.apply_effect(&self.outputs, &self.origins, self.rate, None) {
            ApplyEffect::StopsAll => "Applying restarts audio: anything playing stops.".into(),
            ApplyEffect::Stops(outs) => format!(
                "Applying stops anything playing on {}.",
                bubble_core::app::audio_out::outputs_text(&outs)
            ),
            ApplyEffect::StopsNothing => "Applying stops nothing that is playing.".into(),
        }
    }

    /// Outputs or rate differ from what plays now (names apply at once).
    pub fn audio_changed(&self, core: &Core) -> bool {
        !self.outputs_as_in_use(core)
            || self.origins.iter().enumerate().any(|(i, o)| *o != Some(i))
            || self.rate != core.prefs.rate()
    }

    /// Whether the draft's outputs are the ones in use, row for row.
    fn outputs_as_in_use(&self, core: &Core) -> bool {
        let key = |l: &[OutputPref]| -> Vec<(String, u16, u16)> {
            l.iter()
                .map(|o| (o.device.clone(), o.first_channel, o.channels))
                .collect()
        };
        key(&self.outputs) == key(&core.prefs.effective_outputs())
    }

    /// Rows edited back to the outputs in use are those outputs again (a removed row
    /// added back as it was keeps its letter and carts), not a removal and an addition
    /// still waiting for a later Apply.
    fn settle_origins(&mut self, core: &Core) {
        if self.outputs_as_in_use(core) {
            self.origins = (0..self.outputs.len()).map(Some).collect();
        }
    }

    /// The devices to offer: (id, shown name, channels), the system default first.
    fn devices(core: &Core) -> Vec<(String, String, u16)> {
        let default = core.devices.iter().find(|d| d.is_default);
        let mut list = vec![(
            String::new(),
            match default {
                Some(d) => format!("System Default ({})", d.name),
                None => "System Default".into(),
            },
            default.map_or(2, |d| d.max_channels.max(1)),
        )];
        list.extend(
            core.devices
                .iter()
                .map(|d| (d.name.clone(), d.name.clone(), d.max_channels.max(1))),
        );
        // A device set up here but not connected now keeps its row.
        // It has at least the channels its outputs here use, all of them.
        let outputs = core.prefs.effective_outputs();
        for o in &outputs {
            if !o.is_test_device() && !o.is_not_set_up() && !list.iter().any(|d| d.0 == o.device) {
                let used = outputs
                    .iter()
                    .filter(|p| p.device == o.device)
                    .map(|p| p.first_channel + p.channels)
                    .max()
                    .unwrap_or(2);
                list.push((o.device.clone(), format!("{} (not connected)", o.device), used));
            }
        }
        // The test device last (its menu shows it below a line).
        list.push((
            OutputPref::TEST_DEVICE.to_string(),
            OutputPref::test_device_name().to_string(),
            OutputPref::TEST_DEVICE_CHANNELS,
        ));
        list
    }

    pub fn show(&mut self, core: &Core, snap: &Snapshot) {
        let w = &self.win;
        let p = &core.prefs;
        let m = p.machine();
        w.set_appearance(appearance_text(p.appearance).into());
        w.set_bar_size(
            menu::BAR_SIZES
                .get(p.bar_size as usize)
                .copied()
                .unwrap_or("Small")
                .into(),
        );
        w.set_bar_position(bar_position_text(p.bar_top).into());
        w.set_tile_progress(
            menu::t(menu::TILE_PROGRESS[usize::from(p.tile_progress.min(2))]).into(),
        );
        w.set_warning(warning_text(p.ending_warning()).into());
        w.set_mouse(mouse_text(m.mouse_mode).into());
        w.set_session_folder(core.session_root().display().to_string().into());

        if self.shown_level != Some(m.output_level_db) {
            self.shown_level = Some(m.output_level_db);
            w.set_level(m.output_level_db);
        }
        w.set_level_text(level_text(m.output_level_db).into());
        w.set_limiter(m.limiter);
        w.set_volume_check(!p.skip_volume_check);
        let devices = Self::devices(core);
        let in_use = p.effective_outputs();
        let rows: Vec<OutputRow> = self
            .outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let letter = bubble_project::output_letter(i);
                // No device yet: a new output, or a deleted output's place (a gap).
                let gap = o.is_not_set_up();
                let unchosen = o.device == UNCHOSEN || gap;
                let device = if unchosen {
                    String::new()
                } else {
                    devices
                        .iter()
                        .find(|d| d.0 == o.device)
                        .map_or_else(|| o.device.clone(), |d| d.1.clone())
                };
                let applied = in_use.get(i).is_some_and(|u| {
                    (&u.device, u.first_channel, u.channels)
                        == (&o.device, o.first_channel, o.channels)
                });
                let mismatch = core
                    .rate_mismatches()
                    .into_iter()
                    .find(|(k, _, _)| *k == o.device);
                // A gap in use says nothing; one made here waits for Apply.
                let note = if gap && applied {
                    String::new()
                } else if !applied {
                    "Not applied yet.".to_string()
                } else if let Some(n) = core.reroute_note(i) {
                    n
                } else if let Some(e) = core
                    .output_errors
                    .iter()
                    .find(|e| e.starts_with(&format!("Output {letter}")))
                {
                    e.clone()
                } else if let Some((_, _, rate)) = mismatch {
                    // Bubble could not set it: the user must, or the system converts again.
                    if cfg!(target_os = "macos") {
                        format!(
                            "macOS runs this device at {}. Set it to {} in Audio MIDI Setup \
                             (the device's Format).",
                            bubble_core::view::khz(rate),
                            bubble_core::view::khz(core.prefs.rate())
                        )
                    } else {
                        format!(
                            "Windows runs this device at {}. Set it to {} in Sound settings \
                             (the device's Properties > Advanced > Default format).",
                            bubble_core::view::khz(rate),
                            bubble_core::view::khz(core.prefs.rate())
                        )
                    }
                } else {
                    String::new()
                };
                let tiles = tiles_on_origin(self.origins.get(i).copied().flatten(), snap);
                OutputRow {
                    letter: letter.into(),
                    alias: o.alias.clone().into(),
                    device: device.into(),
                    channels: if unchosen {
                        String::new()
                    } else {
                        format_text(o.first_channel, o.channels)
                    }
                    .into(),
                    format: if unchosen { String::new() } else { width_text(o.channels) }.into(),
                    range: if unchosen {
                        String::new()
                    } else {
                        range_text(o.first_channel, o.channels)
                    }
                    .into(),
                    tiles: tiles.to_string().into(),
                    width: o.channels as i32,
                    // Tested as it plays now: applied, and still at its own letter. Not
                    // on the test device: it would play on Output A and stop A's tiles.
                    can_test: applied
                        && self.origins.get(i).copied().flatten() == Some(i)
                        && !o.is_test_device()
                        && !unchosen,
                    gap,
                    note: note.into(),
                }
            })
            .collect();
        refresh(&mut self.shown_outputs, rows, |m| w.set_outputs(m));
        let test = core.lock().output_test().cloned();
        // The row showing the tested output.
        let row = test
            .as_ref()
            .and_then(|t| self.origins.iter().position(|o| *o == Some(t.output)))
            .map_or(-1, |r| r as i32);
        if w.get_test_row() != row {
            // Every test starts as Tone (D-75): once one ends, Tone is chosen again.
            if row < 0 {
                w.set_test_signal(0);
            }
            w.set_test_row(row);
        }
        if let Some(t) = &test {
            let sig = (t.signal == bubble_engine::TestSignal::Ident) as i32;
            if w.get_test_signal() != sig {
                w.set_test_signal(sig);
            }
            if self.shown_mutes != t.muted {
                self.shown_mutes = t.muted.clone();
                w.set_test_muted(std::rc::Rc::new(slint::VecModel::from(t.muted.clone())).into());
            }
        }
        // A new output starts with no device (chosen afterwards in its row).
        w.set_can_add_output(self.outputs.len() < bubble_project::MAX_OUTPUTS);
        w.set_rate(rate_text(self.rate).into());
        w.set_file_link(!p.no_file_link);
        w.set_audio_changed(self.audio_changed(core));
        w.set_apply_note(self.apply_note(core).into());
        w.set_can_apply(self.can_apply());
        w.set_audio_problem(core.audio_error.clone().unwrap_or_default().into());
        // Only while there is no list yet: the regular look every few seconds is quiet.
        w.set_scanning(core.devices_scan.is_some() && core.devices.is_empty());

        let ports: Vec<PortRow> = p
            .midi_rows(&core.midi_ports)
            .into_iter()
            .map(|(n, on, connected)| PortRow {
                active: connected && core.midi.port_active_recently(&n, 150),
                name: n.into(),
                on,
                connected,
            })
            .collect();
        refresh(&mut self.shown_ports, ports, |m| w.set_ports(m));
        self.show_status(core);
    }

    /// The choices for a pop-up button, set on the window for its native menu.
    pub fn choices(&mut self, field: &str, row: usize, core: &Core) {
        let p = &core.prefs;
        let m = p.machine();
        let mut list = Vec::new();
        self.picks.clear();
        let mut add = |pick: Pick, text: String, enabled: bool, checked: bool| {
            self.picks.push(pick);
            list.push((text, enabled, checked));
        };
        match field {
            "appearance" => {
                for (n, a) in menu::APPEARANCES {
                    add(Pick::Appearance(a), n.into(), true, p.appearance == a);
                }
            }
            "bar" => {
                for (i, n) in menu::BAR_SIZES.into_iter().enumerate() {
                    add(Pick::Bar(i as u8), n.into(), true, p.bar_size == i as u8);
                }
            }
            "tile-progress" => {
                for (i, n) in menu::TILE_PROGRESS.into_iter().enumerate() {
                    add(
                        Pick::TileProgress(i as u8),
                        menu::t(n),
                        true,
                        p.tile_progress == i as u8,
                    );
                }
            }
            "warning" => {
                let now = p.ending_warning();
                let mut all = WARNINGS.to_vec();
                if !all.iter().any(|w| (w - now).abs() < 0.05) {
                    all.push(now);
                    all.sort_by(f32::total_cmp);
                }
                for w in all {
                    add(
                        Pick::Warning(w),
                        warning_text(w),
                        true,
                        (w - now).abs() < 0.05,
                    );
                }
            }
            "bar-position" => {
                for top in [false, true] {
                    add(
                        Pick::BarTop(top),
                        bar_position_text(top),
                        true,
                        p.bar_top == top,
                    );
                }
            }
            "mouse" => {
                for mm in [MouseMode::Toggle, MouseMode::LeftPlayRightStop] {
                    add(Pick::Mouse(mm), mouse_text(mm), true, m.mouse_mode == mm);
                }
            }
            "rate" => {
                for r in menu::SAMPLE_RATES {
                    add(Pick::Rate(r), rate_text(r), true, self.rate == r);
                }
            }
            "device" => {
                let current = self.outputs.get(row).map(|o| o.device.clone());
                let mut devices = Self::devices(core);
                // The test device last, below a line; never for Output A, which the
                // outputs on it play through.
                let test = devices.pop().filter(|_| row > 0);
                let item = |id: String, shown: String, n: u16, add: &mut dyn FnMut(Pick, String, bool, bool)| {
                    // A device with no channel left for this output is shown greyed.
                    let free = outputs::channel_choices(&self.outputs, row, &id, n)
                        .iter()
                        .any(|c| c.2);
                    let on = current.as_deref() == Some(id.as_str());
                    add(Pick::Device(row, id), shown, free || on, on);
                };
                for (id, shown, n) in devices {
                    item(id, shown, n, &mut add);
                }
                if let Some((id, shown, n)) = test {
                    add(Pick::Separator, crate::menu::SEPARATOR.into(), false, false);
                    item(id, shown, n, &mut add);
                }
            }
            "format" | "channels" => {
                if let Some(o) = self.outputs.get(row).cloned() {
                    let n = Self::devices(core)
                        .into_iter()
                        .find(|d| d.0 == o.device)
                        .map_or(o.first_channel + o.channels, |d| d.2);
                    let list = outputs::channel_choices(&self.outputs, row, &o.device, n);
                    if field == "format" {
                        // Only the formats the device has channels for; one with no
                        // free run left is greyed.
                        for w in widths_for(n) {
                            let free = list.iter().any(|c| c.1 == w && c.2);
                            let on = w == o.channels;
                            add(Pick::Width(row, w), width_text(w), free || on, on);
                        }
                    } else {
                        // This format's channels; those another output here uses are
                        // greyed.
                        for (first, width, free) in list.into_iter().filter(|c| c.1 == o.channels) {
                            let on = first == o.first_channel;
                            let text = range_text(first, width);
                            add(Pick::Channels(row, first, width), text, free || on, on);
                        }
                    }
                }
            }
            _ => {}
        }
        self.win.set_popup_session(false);
        self.win.set_popup_rows(rows(list));
    }

    /// A pop-up choice. Appearance, page bar and mouse are menu commands (the app runs
    /// them, `Some`); outputs, rate and buffer change the draft.
    pub fn chosen(&mut self, id: i32, core: &Core) -> Option<Cmd> {
        let pick = self.picks.get(usize::try_from(id).ok()?)?.clone();
        match pick {
            Pick::Appearance(a) => return Some(Cmd::Appearance(a)),
            Pick::Bar(b) => return Some(Cmd::BarSize(b)),
            Pick::BarTop(top) => return Some(Cmd::BarTop(top)),
            Pick::TileProgress(t) => return Some(Cmd::TileProgress(t)),
            Pick::Warning(w) => return Some(Cmd::EndingWarning((w * 10.0).round() as u32)),
            Pick::Mouse(MouseMode::Toggle) => return Some(Cmd::MouseToggle),
            Pick::Mouse(MouseMode::LeftPlayRightStop) => return Some(Cmd::MouseLeftRight),
            Pick::Rate(r) => self.rate = r,
            Pick::Device(row, device) => {
                let n = Self::devices(core)
                    .into_iter()
                    .find(|d| d.0 == device)
                    .map_or(2, |d| d.2);
                let choices = outputs::channel_choices(&self.outputs, row, &device, n);
                // Keep the same channels where they are free (an output planned on the
                // test device moving to the real one), else the same width, else the
                // first free stereo or mono.
                let (first, width) = self
                    .outputs
                    .get(row)
                    .map_or((0, 2), |o| (o.first_channel, o.channels));
                let pick = choices
                    .iter()
                    .find(|c| c.2 && (c.0, c.1) == (first, width))
                    .or_else(|| choices.iter().find(|c| c.2 && c.1 == width))
                    .or_else(|| choices.iter().find(|c| c.2));
                if let (Some(&(first, w, _)), Some(o)) = (pick, self.outputs.get_mut(row)) {
                    o.device = device;
                    o.first_channel = first;
                    o.channels = w;
                }
            }
            Pick::Separator => {}
            Pick::Width(row, width) => {
                // The format it already has: its channels stay as they are.
                if let Some(o) = self.outputs.get(row).cloned().filter(|o| o.channels != width) {
                    let n = Self::devices(core)
                        .into_iter()
                        .find(|d| d.0 == o.device)
                        .map_or(o.first_channel + o.channels, |d| d.2);
                    // The first free run of that format (its own channels count as free).
                    let first = outputs::channel_choices(&self.outputs, row, &o.device, n)
                        .into_iter()
                        .find(|c| c.1 == width && c.2)
                        .map(|c| c.0);
                    if let (Some(first), Some(o)) = (first, self.outputs.get_mut(row)) {
                        o.first_channel = first;
                        o.channels = width;
                    }
                }
            }
            Pick::Channels(row, first, width) => {
                if let Some(o) = self.outputs.get_mut(row) {
                    o.first_channel = first;
                    o.channels = width;
                }
            }
        }
        self.settle_origins(core);
        None
    }

    pub fn alias(&mut self, row: usize, text: &str, core: &mut Core) {
        let Some(o) = self.outputs.get_mut(row) else {
            return;
        };
        o.alias = text.to_string();
        if let Some(s) = self.shown_outputs.get_mut(row) {
            s.alias = text.into();
        }
        // A name never needs audio restarted: it applies at once when this output is
        // the one in use at that letter.
        // The output this row was when the window opened. Not a letter not set up: it
        // has nothing to name until it is set up (and Apply).
        if o.is_not_set_up() {
            return;
        }
        let mut in_use = core.prefs.effective_outputs();
        if let Some(u) = self.origins.get(row).copied().flatten().and_then(|i| in_use.get_mut(i))
            && (&u.device, u.first_channel, u.channels) == (&o.device, o.first_channel, o.channels)
            && u.alias != o.alias
        {
            u.alias = o.alias.clone();
            core.prefs.outputs = in_use;
            core.save_prefs();
        }
    }

    pub fn level(&mut self, db: f32, core: &mut Core) {
        let db = (db * 2.0).round() / 2.0;
        self.shown_level = Some(db);
        core.prefs.output_level_db = Some(db);
        core.apply_machine();
        self.save_at = Some(Instant::now() + Duration::from_millis(400));
    }

    /// Saves the output level once the slider has rested.
    pub fn poll_save(&mut self, core: &mut Core) {
        if self.save_at.is_some_and(|t| Instant::now() >= t) {
            self.save_at = None;
            core.save_prefs();
        }
    }

    /// Buttons. Returns a menu command for the app to run, if any.
    pub fn action(&mut self, what: &str, row: usize, core: &mut Core) -> Option<Cmd> {
        use bubble_engine::TestSignal;
        let signal = if self.win.get_test_signal() == 1 { TestSignal::Ident } else { TestSignal::Tone };
        let name = |s: TestSignal| if s == TestSignal::Ident { "ident" } else { "tone" };
        match what {
            // Output tests (D-75), written in the log, not the Playout Log.
            "test-start" | "test-signal" => {
                // A test moving to another output starts as Tone again.
                let other = core.lock().output_test().is_some_and(|t| t.output != row);
                let signal = if other && what == "test-start" { TestSignal::Tone } else { signal };
                self.win.set_test_signal((signal == TestSignal::Ident) as i32);
                let letter = bubble_project::output_letter(row);
                // The buffers are built with the lock let go: MIDI never waits on them.
                let shape = core.lock().output_test_shape(row);
                if let Some((channels, rate)) = shape {
                    let buffers = bubble_engine::test_buffers(signal, channels, rate);
                    if core.lock().start_output_test_with(row, signal, buffers) {
                        bubble_core::log::info(&format!("Output {letter} test: {}", name(signal)));
                    }
                }
            }
            "test-stop" => {
                if let Some(t) = core.lock().output_test() {
                    let letter = bubble_project::output_letter(t.output);
                    bubble_core::log::info(&format!("Output {letter} test stopped"));
                }
                core.lock().stop_output_test();
                self.win.set_test_signal(0);
            }
            "test-mute" => {
                let mut c = core.lock();
                if let Some(m) = c.output_test().and_then(|t| t.muted.get(row).copied()) {
                    c.mute_test_channel(row, !m);
                }
            }
            "add-output" => {
                // No device chosen yet (blank): the user picks one, nothing is assumed.
                // The first letter not set up in the list is taken first (no A and C
                // without B), keeping its place; else a new letter at the end.
                let blank = OutputPref {
                    device: UNCHOSEN.into(),
                    first_channel: 0,
                    channels: 2,
                    alias: String::new(),
                };
                let at = match self.outputs.iter().position(|o| o.is_not_set_up()) {
                    Some(i) => {
                        self.outputs[i] = blank;
                        i
                    }
                    None => {
                        self.outputs.push(blank);
                        self.origins.push(None);
                        self.outputs.len() - 1
                    }
                };
                self.settle_origins(core);
                self.win.set_open_output(at as i32);
            }
            // A letter the session uses but not set up here, opened: it and any letter
            // before it become new outputs with no device yet (letters are places).
            "setup-letter" => {
                while self.outputs.len() <= row && self.outputs.len() < bubble_project::MAX_OUTPUTS {
                    self.outputs.push(OutputPref {
                        device: UNCHOSEN.into(),
                        first_channel: 0,
                        channels: 2,
                        alias: String::new(),
                    });
                    self.origins.push(None);
                }
                self.settle_origins(core);
            }
            // A deleted output leaves its letter not set up, so the letters after it
            // never change; its tiles stay on it (playing on Output A) until moved with
            // Move tiles (owner, 2026-12-19). The last one, and any gaps then at the end,
            // go.
            "remove-output" => {
                if row + 1 < self.outputs.len() {
                    self.outputs[row] = OutputPref::not_set_up();
                } else if row < self.outputs.len() {
                    self.outputs.remove(row);
                    self.origins.remove(row);
                }
                while self.outputs.len() > 1 && self.outputs.last().is_some_and(|o| o.is_not_set_up()) {
                    self.outputs.pop();
                    self.origins.pop();
                }
                self.settle_origins(core);
            }
            "rescan" => core.scan_devices(),
            "revert" => self.revert(core),
            "apply" if !self.can_apply() => {}
            "apply" => {
                // A running Ident stops first: Apply can move its output (onto the test
                // device, or elsewhere), and the test would play on with no Stop.
                if let Some(t) = core.lock().output_test() {
                    let letter = bubble_project::output_letter(t.output);
                    bubble_core::log::info(&format!("Output {letter} test stopped by Apply"));
                }
                core.lock().stop_output_test();
                self.win.set_test_signal(0);
                // A new rate reopens every device; otherwise only the devices whose
                // outputs changed, so carts elsewhere carry on.
                let restart_all = self.rate != core.prefs.rate();
                core.prefs.sample_rate = self.rate;
                // Letters stay as shown here (no sorting by device).
                core.set_outputs(self.outputs.clone(), &self.origins, true, restart_all);
                self.revert(core);
            }
            // Asks the system for its audio and MIDI devices again.
            "refresh" => {
                core.scan_devices();
                return Some(Cmd::RescanMidi);
            }
            "status-toggle" => {
                core.prefs.audio_status_open = !core.prefs.audio_status_open;
                core.save_prefs();
            }
            "reopen" => core.open_audio(),
            "copy-status" => {
                let (summary, _, lines) = status(core, true);
                let text: Vec<String> = std::iter::once(format!("Audio status: {summary}"))
                    .chain(lines.iter().map(|l| format!("{}: {}", l.label, l.value)))
                    .collect();
                if let Ok(mut c) = arboard::Clipboard::new() {
                    let _ = c.set_text(text.join("\n"));
                }
            }
            _ => {}
        }
        None
    }

    /// Settings ▸ Audio's status section.
    fn show_status(&mut self, core: &Core) {
        let w = &self.win;
        let open = core.prefs.audio_status_open;
        // Closed, only the dropout counts are read for the summary.
        let (summary, bad, lines) = status(core, open);
        w.set_status_open(open);
        w.set_status_bad(bad);
        w.set_status_summary(summary.into());
        // Devices across the whole width; the rest in two columns.
        let (mut devices, rest): (Vec<_>, Vec<_>) = lines
            .into_iter()
            .partition(|l| l.label.starts_with("Output"));
        // Each device beside its letters ("A", "A, B").
        for d in &mut devices {
            let letters = d.label.trim_start_matches("Outputs ").trim_start_matches("Output ");
            d.label = letters.to_string().into();
        }
        let half = rest.len().div_ceil(2);
        let right = rest[half..].to_vec();
        let left = rest[..half].to_vec();
        let new = (devices, left, right);
        if self.shown_status != new {
            w.set_status_devices(ModelRc::new(VecModel::from(new.0.clone())));
            w.set_status_left(ModelRc::new(VecModel::from(new.1.clone())));
            w.set_status_right(ModelRc::new(VecModel::from(new.2.clone())));
            self.shown_status = new;
        }
    }

    pub fn toggle(&self, what: &str, row: usize, core: &Core) -> Option<Cmd> {
        match what {
            "limiter" => Some(Cmd::Limiter),
            "volume-check" => Some(Cmd::VolumeCheck),
            "file-link" => Some(Cmd::OpenBubbleFiles),
            "port" => core
                .prefs
                .midi_rows(&core.midi_ports)
                .get(row)
                .map(|(n, _, _)| Cmd::MidiPort(n.clone())),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------
// Session Settings
// ---------------------------------------------------------------------------------

#[derive(Clone)]
enum SessionPick {
    AudioFiles(bool),
    Fade(u32),
    Retrigger(Retrigger),
    Duplicates(DuplicatePolicy),
    Scope(Scope),
    Typeface(Option<String>),
    MoveFrom(String),
    MoveGroup(uuid::Uuid),
    MoveTo(String),
    GroupFrom(uuid::Uuid),
    GroupTo(uuid::Uuid),
}

/// Groups ▸ Move tiles…: every tile of one group into another (D-78).
struct GroupMove {
    from: uuid::Uuid,
    to: uuid::Uuid,
}

/// Audio ▸ Move tiles…: from which letter, which carts (0 all, 1 this page, 2 a group),
/// the group, and to which letter.
struct Move {
    from: String,
    scope: i32,
    group: Option<uuid::Uuid>,
    to: String,
}

/// Typefaces offered for tile labels, by family name: only the typefaces built into
/// Bubble (ui/fonts), so a session looks the same on every machine, Windows or Mac. The
/// default is the system's own face ("System": San Francisco on a Mac, Segoe UI Variable
/// on Windows 11), or Selawik, also built in, where Windows does not have that (D-70,
/// D-83). A session naming another face keeps it and shows it in the list.
const TYPEFACES: &[&str] = &[
    "Atkinson Hyperlegible Next",
    "Inter",
    "Noto Sans",
    "Selawik",
    "Source Sans 3",
];

/// The name of the face a session with no typeface of its own draws in.
fn default_typeface() -> &'static str {
    #[cfg(target_os = "macos")]
    return "System";
    #[cfg(not(target_os = "macos"))]
    if crate::fonts::segoe_variable() {
        "Segoe UI Variable"
    } else {
        "Selawik"
    }
}

/// A typeface as Settings names it: the system's own face (Segoe UI Variable on
/// Windows 11) is "System"; elsewhere a session naming that face keeps its name.
fn typeface_label(name: &str) -> String {
    if name == "Segoe UI Variable" && default_typeface() == name {
        "System".into()
    } else {
        name.into()
    }
}

/// Ending warnings offered (seconds; 0 = off).
const WARNINGS: [f32; 9] = [0.0, 1.0, 2.0, 3.0, 5.0, 10.0, 15.0, 20.0, 30.0];

fn warning_text(s: f32) -> String {
    if s <= 0.0 {
        "Off".into()
    } else if (s - s.round()).abs() < 0.05 {
        format!("{s:.0} s before the end")
    } else {
        format!("{s:.1} s before the end")
    }
}

fn duplicates_text(d: DuplicatePolicy) -> String {
    match d {
        DuplicatePolicy::Ganged => "Ganged".into(),
        DuplicatePolicy::Overlapped => "Overlapped".into(),
    }
}

fn scope_text(s: Scope) -> String {
    match s {
        Scope::Global => "Global".into(),
        Scope::CurrentPage => name("Current Page", "Current page"),
    }
}

fn audio_files_text(wav: bool) -> String {
    if wav {
        "Convert to WAV".into()
    } else {
        "Keep as Imported".into()
    }
}

fn percent(v: f32) -> String {
    format!("{:.0}%", v * 100.0)
}

pub struct SessionSettings {
    pub win: SettingsWindow,
    picks: Vec<SessionPick>,
    shown_label: Option<f32>,
    shown_small: Option<f32>,
    shown_groups: Vec<GroupRow>,
    shown_pages: Vec<PageRow>,
    shown_uses: Vec<OutputUse>,
    moving: Option<Move>,
    /// Step to next's From and To as last written to their fields.
    shown_step_range: (u32, u32),
    group_moving: Option<GroupMove>,
    /// This computer's outputs (from Settings ▸ Audio), for where each letter plays.
    outputs: Vec<OutputPref>,
}

/// The tiles that play on the output in use at `origin` (its letter before any edit
/// here): those that stay on its letter, not set up, when it is deleted.
fn tiles_on_origin(origin: Option<usize>, snap: &Snapshot) -> usize {
    origin.map_or(0, |i| {
        let letter = bubble_project::output_letter(i);
        audio_carts(&snap.project).filter(|(_, c)| c.output == letter).count()
    })
}

/// The carts (not control buttons) that play audio.
fn audio_carts(
    p: &bubble_project::Project,
) -> impl Iterator<Item = (usize, &bubble_project::Cart)> {
    p.pages.iter().enumerate().flat_map(|(pi, page)| {
        page.cells
            .iter()
            .map(move |c| (pi, &c.cart))
            .filter(|(_, c)| c.control.is_none() && c.asset.is_some())
    })
}

fn carts_text(n: usize) -> String {
    if n == 1 {
        "1 tile".into()
    } else {
        format!("{n} tiles")
    }
}

impl SessionSettings {
    pub fn new(win: SettingsWindow) -> Self {
        SessionSettings {
            win,
            picks: Vec::new(),
            shown_label: None,
            shown_small: None,
            shown_groups: Vec::new(),
            shown_pages: Vec::new(),
            shown_uses: Vec::new(),
            moving: None,
            shown_step_range: (u32::MAX, u32::MAX),
            group_moving: None,
            outputs: Vec::new(),
        }
    }

    /// The Outputs tab and Move….
    fn show_outputs(&mut self, snap: &Snapshot) {
        let p = &snap.project;
        // Every letter up to the last the session's tiles use (letters are places, so
        // those between count too); Audio shows those past the outputs set up here.
        let last = audio_carts(p)
            .filter_map(|(_, c)| bubble_project::output_index(&c.output))
            .max()
            .map_or(0, |i| (i + 1).min(bubble_project::MAX_OUTPUTS));
        let uses: Vec<OutputUse> = (0..last)
            .map(|i| OutputUse {
                letter: bubble_project::output_letter(i).into(),
                index: i as i32,
            })
            .collect();
        refresh(&mut self.shown_uses, uses, |m| self.win.set_output_uses(m));

        let w = &self.win;
        // A group deleted meanwhile ends the move, so an undo never reopens it.
        let at = |id| p.groups.iter().position(|g| g.id == id);
        if self.group_moving.as_ref().is_some_and(|m| at(m.from).is_none() || at(m.to).is_none()) {
            self.group_moving = None;
        }
        let gm = self.group_moving.as_ref().and_then(|m| Some((m, at(m.from)?, at(m.to)?)));
        if let Some((m, fi, ti)) = gm {
            let n = p.carts().filter(|(_, c)| c.cart.group == Some(m.from)).count();
            let (from, to) = (p.groups[fi].display_name(fi), p.groups[ti].display_name(ti));
            w.set_gmove_from(from.clone().into());
            w.set_gmove_to(to.into());
            w.set_gmove_summary(
                if fi == ti {
                    "Choose another group to move them to.".to_string()
                } else if n == 0 {
                    format!("{from} has no tiles to move.")
                } else {
                    String::new()
                }
                .into(),
            );
            // A button: Title Case on a Mac ("Move 13 Tiles"), as the outputs' Move is.
            let carts = if n == 1 { name("Tile", "tile") } else { name("Tiles", "tiles") };
            w.set_gmove_button(format!("Move {n} {carts}").into());
            w.set_gmove_enabled(n > 0 && fi != ti);
        }
        w.set_gmove_open(gm.is_some());
        // A To that is no longer set up (Settings' draft changed) becomes the first that
        // is, so the dialog never shows a move it would refuse.
        let targets = self.moving.as_ref().map(|m| self.targets(snap, &m.from));
        if let (Some(m), Some(t)) = (&mut self.moving, targets)
            && !t.contains(&m.to)
        {
            m.to = t.into_iter().next().unwrap_or_default();
        }
        let w = &self.win;
        let Some(m) = &self.moving else {
            w.set_move_open(false);
            return;
        };
        let from = |c: &&bubble_project::Cart| c.output == m.from;
        let all = audio_carts(p).filter(|(_, c)| from(c)).count();
        let page = audio_carts(p)
            .filter(|(pi, c)| *pi == snap.page && from(c))
            .count();
        let group = m.group.map_or(0, |g| {
            audio_carts(p)
                .filter(|(_, c)| from(c) && c.group == Some(g))
                .count()
        });
        let n = match m.scope {
            1 => page,
            2 => group,
            _ => all,
        };
        let gi = m
            .group
            .and_then(|g| p.groups.iter().position(|x| x.id == g));
        w.set_move_open(true);
        w.set_move_from(m.from.clone().into());
        w.set_move_scope(m.scope);
        w.set_move_all(carts_text(all).into());
        w.set_move_page(
            p.pages
                .get(snap.page)
                .map(|x| x.name.clone())
                .unwrap_or_default()
                .into(),
        );
        w.set_move_page_count(carts_text(page).into());
        w.set_has_groups(!p.groups.is_empty());
        w.set_move_group(
            gi.map_or_else(crate::model::no_group, |i| p.groups[i].display_name(i))
                .into(),
        );
        w.set_move_group_count(
            if m.group.is_some() {
                carts_text(group)
            } else {
                String::new()
            }
            .into(),
        );
        w.set_move_to(
            if m.to.is_empty() {
                String::new()
            } else {
                format!("Output {}", m.to)
            }
            .into(),
        );
        w.set_move_summary(
            if m.to.is_empty() {
                "There is no other output to move them to.".into()
            } else if n == 0 {
                "No tiles to move.".into()
            } else {
                // The button says what will move; only why nothing can is written out.
                String::new()
            }
            .into(),
        );
        let carts = if n == 1 {
            name("Tile", "tile")
        } else {
            name("Tiles", "tiles")
        };
        w.set_move_button(format!("Move {n} {carts}").into());
        w.set_move_enabled(n > 0 && !m.to.is_empty() && m.to != m.from);
    }

    /// Letters to move from: those the session's tiles play on, in letter order.
    fn sources(&self, snap: &Snapshot) -> Vec<String> {
        let mut v: Vec<String> = audio_carts(&snap.project).map(|(_, c)| c.output.clone()).collect();
        v.sort_by_key(|l| bubble_project::output_index(l).unwrap_or(usize::MAX));
        v.dedup();
        v
    }

    /// Letters to move to: this computer's outputs, but not `from`. Never a letter
    /// not set up here (owner, 2026-12-19): tiles are moved off those, not onto them.
    fn targets(&self, _snap: &Snapshot, from: &str) -> Vec<String> {
        (0..self.outputs.len())
            .filter(|&i| !self.outputs[i].is_not_set_up())
            .map(bubble_project::output_letter)
            .filter(|l| l != from)
            .collect()
    }

    /// What a running conversion to WAV has done ("" when none runs).
    pub fn set_converting(&self, text: String) {
        if self.win.get_converting() != text.as_str() {
            self.win.set_converting(text.into());
        }
    }

    /// The unused audio files row: what it says, and whether Clean up… is offered.
    pub fn set_unused(&self, text: &str, can: bool) {
        if self.win.get_unused() != text {
            self.win.set_unused(text.into());
        }
        if self.win.get_can_clean_up() != can {
            self.win.set_can_clean_up(can);
        }
    }

    pub fn set_outputs(&mut self, outputs: Vec<OutputPref>) {
        self.outputs = outputs;
    }

    pub fn show(&mut self, snap: &Snapshot) {
        self.show_outputs(snap);
        let w = &self.win;
        let p = &snap.project;
        let s = &p.settings;
        w.set_audio_files(audio_files_text(s.convert_to_wav).into());
        w.set_fade(crate::model::fade_text(s.default_fade_out_ms).into());
        w.set_retrigger(crate::cartsetup::retrigger_text(s.default_retrigger).into());
        w.set_duplicates(duplicates_text(s.duplicate_binding_policy).into());
        w.set_scope(scope_text(s.binding_scope).into());

        let d = &s.display;
        w.set_typeface(typeface_label(d.font.as_deref().unwrap_or(default_typeface())).into());
        if self.shown_label != Some(d.label_size) {
            self.shown_label = Some(d.label_size);
            w.set_label_size(d.label_size);
        }
        if self.shown_small != Some(d.small_size) {
            self.shown_small = Some(d.small_size);
            w.set_small_size(d.small_size);
        }
        w.set_label_size_text(percent(d.label_size).into());
        w.set_small_size_text(percent(d.small_size).into());
        let align = |i: usize| i as i32;
        w.set_h_align(align(d.h_align as usize));
        w.set_v_align(align(d.v_align as usize));

        let groups: Vec<GroupRow> = p
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let n = p
                    .carts()
                    .filter(|(_, c)| c.cart.group == Some(g.id))
                    .count();
                GroupRow {
                    label: format!("Group {}", i + 1).into(),
                    name: g.name.clone().into(),
                    carts: match n {
                        0 => "0 tiles".into(),
                        1 => "1 tile".into(),
                        n => format!("{n} tiles"),
                    }
                    .into(),
                }
            })
            .collect();
        refresh(&mut self.shown_groups, groups, |m| w.set_groups(m));
        let pages: Vec<PageRow> = p
            .pages
            .iter()
            .enumerate()
            .map(|(i, pg)| {
                let first = p.cell_number(i, 0, 0);
                let last = first + (pg.rows as u32 * pg.cols as u32).saturating_sub(1);
                PageRow {
                    name: pg.name.clone().into(),
                    rows: pg.rows as i32,
                    cols: pg.cols as i32,
                    fewer_rows: pg.rows > 1 && menu::grid_fits(snap, i, pg.rows - 1, pg.cols),
                    fewer_cols: pg.cols > 1 && menu::grid_fits(snap, i, pg.rows, pg.cols - 1),
                    more_rows: pg.rows < bubble_project::validate::grid_limit(pg.rows, pg.cols).0,
                    more_cols: pg.cols < bubble_project::validate::grid_limit(pg.rows, pg.cols).1,
                    numbers: format!("{first}–{last}").into(),
                }
            })
            .collect();
        refresh(&mut self.shown_pages, pages, |m| w.set_pages(m));
        w.set_can_delete_page(p.pages.len() > 1);
        w.set_can_add_page(p.pages.len() < bubble_project::validate::MAX_PAGES);
    }

    pub fn choices(&mut self, field: &str, _row: usize, snap: &Snapshot) {
        let s = &snap.project.settings;
        // Move…'s choices of output, and the one chosen.
        let (targets, cur_to) = self
            .moving
            .as_ref()
            .map(|m| (self.targets(snap, &m.from), m.to.clone()))
            .unwrap_or_default();
        let cur_group = self.moving.as_ref().and_then(|m| m.group);
        let sources = self.sources(snap);
        let mut list = Vec::new();
        self.picks.clear();
        let mut add = |pick: SessionPick, text: String, enabled: bool, checked: bool| {
            self.picks.push(pick);
            list.push((text, enabled, checked));
        };
        match field {
            "audio-files" => {
                for wav in [false, true] {
                    add(
                        SessionPick::AudioFiles(wav),
                        audio_files_text(wav),
                        true,
                        s.convert_to_wav == wav,
                    );
                }
            }
            "fade" => {
                let mut all: Vec<u32> = crate::model::FADE_PRESETS_MS.to_vec();
                if !all.contains(&s.default_fade_out_ms) {
                    all.push(s.default_fade_out_ms);
                    all.sort();
                }
                for ms in all {
                    add(
                        SessionPick::Fade(ms),
                        crate::model::fade_text(ms),
                        true,
                        ms == s.default_fade_out_ms,
                    );
                }
            }
            "retrigger" => {
                for r in [
                    Retrigger::Restart,
                    Retrigger::ToggleStop,
                    Retrigger::Overlap,
                    Retrigger::Ignore,
                ] {
                    add(
                        SessionPick::Retrigger(r),
                        crate::cartsetup::retrigger_text(r).into(),
                        true,
                        s.default_retrigger == r,
                    );
                }
            }
            "duplicates" => {
                for d in [DuplicatePolicy::Ganged, DuplicatePolicy::Overlapped] {
                    add(
                        SessionPick::Duplicates(d),
                        duplicates_text(d),
                        true,
                        s.duplicate_binding_policy == d,
                    );
                }
            }
            "scope" => {
                for sc in [Scope::Global, Scope::CurrentPage] {
                    add(
                        SessionPick::Scope(sc),
                        scope_text(sc),
                        true,
                        s.binding_scope == sc,
                    );
                }
            }
            "move-from" => {
                let cur = self.moving.as_ref().map(|m| m.from.clone()).unwrap_or_default();
                for l in sources {
                    let on = l == cur;
                    add(SessionPick::MoveFrom(l.clone()), format!("Output {l}"), true, on);
                }
            }
            "move-group" => {
                for (i, g) in snap.project.groups.iter().enumerate() {
                    let on = cur_group == Some(g.id);
                    add(SessionPick::MoveGroup(g.id), g.display_name(i), true, on);
                }
            }
            "gmove-from" | "gmove-to" => {
                let cur = self.group_moving.as_ref().map(|m| {
                    if field == "gmove-from" { m.from } else { m.to }
                });
                for (i, g) in snap.project.groups.iter().enumerate() {
                    let pick = if field == "gmove-from" {
                        SessionPick::GroupFrom(g.id)
                    } else {
                        SessionPick::GroupTo(g.id)
                    };
                    add(pick, g.display_name(i), true, cur == Some(g.id));
                }
            }
            "move-to" => {
                for l in targets {
                    let on = l == cur_to;
                    add(
                        SessionPick::MoveTo(l.clone()),
                        format!("Output {l}"),
                        true,
                        on,
                    );
                }
            }
            "typeface" => {
                let current = s.display.font.clone();
                // The default, named after the face it draws; a session naming that
                // same face (saved where it was not the default) ticks it too.
                // When the default is itself a built-in face (Selawik on Windows 10),
                // its one row names it, so picking it keeps that face on every machine
                // rather than whatever another machine's default is.
                let default = default_typeface();
                if !TYPEFACES.contains(&default) {
                    add(
                        SessionPick::Typeface(None),
                        typeface_label(default),
                        true,
                        current.as_deref().is_none_or(|c| c == default),
                    );
                }
                for f in TYPEFACES {
                    add(
                        SessionPick::Typeface(Some(f.to_string())),
                        f.to_string(),
                        true,
                        current.as_deref() == Some(*f)
                            || (*f == default && current.is_none()),
                    );
                }
                if let Some(c) = current.filter(|c| !TYPEFACES.contains(&c.as_str()) && c != default) {
                    add(SessionPick::Typeface(Some(c.clone())), typeface_label(&c), true, true);
                }
            }
            _ => {}
        }
        self.win.set_popup_session(true);
        self.win.set_popup_rows(rows(list));
    }

    pub fn chosen(&mut self, id: i32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some(pick) = usize::try_from(id)
            .ok()
            .and_then(|i| self.picks.get(i))
            .cloned()
        else {
            return;
        };
        match &pick {
            SessionPick::MoveFrom(l) => {
                let to = self.targets(snap, l).into_iter().next().unwrap_or_default();
                if let Some(m) = &mut self.moving {
                    m.from = l.clone();
                    if m.to == *l || m.to.is_empty() {
                        m.to = to;
                    }
                }
                return;
            }
            SessionPick::MoveGroup(g) => {
                if let Some(m) = &mut self.moving {
                    m.group = Some(*g);
                    m.scope = 2;
                }
                return;
            }
            SessionPick::MoveTo(l) => {
                if let Some(m) = &mut self.moving {
                    m.to = l.clone();
                }
                return;
            }
            SessionPick::GroupFrom(g) => {
                if let Some(m) = &mut self.group_moving {
                    m.from = *g;
                }
                return;
            }
            SessionPick::GroupTo(g) => {
                if let Some(m) = &mut self.group_moving {
                    m.to = *g;
                }
                return;
            }
            _ => {}
        }
        let mut st = snap.project.settings.clone();
        match pick {
            SessionPick::MoveFrom(_)
            | SessionPick::MoveGroup(_)
            | SessionPick::MoveTo(_)
            | SessionPick::GroupFrom(_)
            | SessionPick::GroupTo(_) => {}
            SessionPick::AudioFiles(w) => st.convert_to_wav = w,
            SessionPick::Fade(ms) => st.default_fade_out_ms = ms,
            SessionPick::Retrigger(r) => st.default_retrigger = r,
            SessionPick::Duplicates(d) => st.duplicate_binding_policy = d,
            SessionPick::Scope(s) => st.binding_scope = s,
            SessionPick::Typeface(f) => st.display.font = f,
        }
        if st != snap.project.settings {
            intents.push(Intent::Settings(st));
        }
    }

    pub fn edited(
        &mut self,
        field: &str,
        row: usize,
        text: &str,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) {
        match field {
            "group" => {
                let mut groups = snap.project.groups.clone();
                if let Some(g) = groups.get_mut(row) {
                    g.name = text.to_string();
                    if let Some(s) = self.shown_groups.get_mut(row) {
                        s.name = text.into();
                    }
                    intents.push(Intent::SetGroups(groups));
                }
            }
            // A number as typed; anything else is left until it is one.
            "step-from" | "step-to" => {
                if let Ok(n) = text.trim().parse::<u32>() {
                    let mut s = snap.project.settings.clone();
                    if field == "step-from" {
                        s.step_to_next.from = n;
                    } else {
                        s.step_to_next.to = n;
                    }
                    self.shown_step_range = (s.step_to_next.from, s.step_to_next.to);
                    intents.push(Intent::Settings(s));
                }
            }
            "page" => {
                if let Some(s) = self.shown_pages.get_mut(row) {
                    s.name = text.into();
                }
                intents.push(Intent::RenamePage(row, text.to_string()));
            }
            _ => {}
        }
    }

    pub fn slider(&mut self, field: &str, v: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let v = ((v * 20.0).round() / 20.0).clamp(0.5, 3.0);
        let mut st = snap.project.settings.clone();
        match field {
            "label-size" => {
                st.display.label_size = v;
                self.shown_label = Some(v);
            }
            "small-size" => {
                st.display.small_size = v;
                self.shown_small = Some(v);
            }
            _ => return,
        }
        if st != snap.project.settings {
            intents.push(Intent::Settings(st));
        }
    }

    pub fn reset(&mut self, field: &str, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.slider(field, 1.0, snap, intents);
        // The knob moves back too.
        match field {
            "label-size" => self.win.set_label_size(1.0),
            "small-size" => self.win.set_small_size(1.0),
            _ => {}
        }
    }

    pub fn chose(&mut self, field: &str, i: i32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        use bubble_project::{HAlign, VAlign};
        let mut st = snap.project.settings.clone();
        match field {
            "h-align" => {
                st.display.h_align =
                    [HAlign::Left, HAlign::Center, HAlign::Right][i.clamp(0, 2) as usize]
            }
            "v-align" => {
                st.display.v_align =
                    [VAlign::Top, VAlign::Center, VAlign::Bottom][i.clamp(0, 2) as usize]
            }
            _ => return,
        }
        if st != snap.project.settings {
            intents.push(Intent::Settings(st));
        }
    }

    /// Step to next's section (D-77): its settings, whether the range can be used,
    /// Learn waiting, and a Learn refused (kept on show until the next Learn).
    pub fn show_step(
        &mut self,
        st: &bubble_project::StepToNext,
        valid: bool,
        learning: Option<bubble_control::StepTrigger>,
        refused: Option<String>,
    ) {
        use bubble_control::StepTrigger;
        let w = &self.win;
        w.set_step_on(st.enabled);
        w.set_step_scope((st.scope == bubble_project::StepScope::Range) as i32);
        // The numbers as typed stay while a field has them (an edit rewrites them).
        let (from, to) = (st.from.to_string(), st.to.to_string());
        if self.shown_step_range != (st.from, st.to) {
            self.shown_step_range = (st.from, st.to);
            w.set_step_from(from.into());
            w.set_step_to(to.into());
        }
        w.set_step_bad(st.scope == bubble_project::StepScope::Range && !valid);
        w.set_step_loop(st.looping);
        let pick = |list: &[bubble_project::BindingSource], key: bool| {
            list.iter()
                .find(|s| matches!(s, bubble_project::BindingSource::Key { .. }) == key)
                .map(bubble_control::describe)
                .unwrap_or_default()
        };
        w.set_step_play_key(pick(&st.play, true).into());
        w.set_step_play_midi(pick(&st.play, false).into());
        w.set_step_reset_key(pick(&st.reset, true).into());
        w.set_step_reset_midi(pick(&st.reset, false).into());
        w.set_step_learning(match learning {
            Some(StepTrigger::Play) => 0,
            Some(StepTrigger::Reset) => 1,
            None => -1,
        });
        if learning.is_some() {
            w.set_step_refused("".into());
        }
        if let Some(r) = refused {
            w.set_step_refused(r.into());
        }
    }

    /// Buttons that are intents; Delete Page… asks first, so the app handles it.
    pub fn action(&mut self, what: &str, row: usize, snap: &Snapshot, intents: &mut Vec<Intent>) {
        use bubble_control::StepTrigger;
        let step = |f: &dyn Fn(&mut bubble_project::StepToNext)| {
            let mut s = snap.project.settings.clone();
            f(&mut s.step_to_next);
            Intent::Settings(s)
        };
        let learning = self.win.get_step_learning();
        // A new Learn or Clear takes away the last refusal.
        if what.starts_with("step-learn-") || what.starts_with("step-clear-") {
            self.win.set_step_refused("".into());
        }
        match what {
            "step-on" => intents.push(step(&|s| s.enabled = !s.enabled)),
            "step-loop" => intents.push(step(&|s| s.looping = !s.looping)),
            "step-scope" => {
                // A first range: every tile of every page.
                let last: u32 = snap.project.pages.iter().map(|p| p.rows as u32 * p.cols as u32).sum();
                intents.push(step(&|s| {
                    s.scope = if row == 1 { bubble_project::StepScope::Range } else { bubble_project::StepScope::ActivePage };
                    if row == 1 && s.from == 0 && s.to == 0 {
                        s.from = 1;
                        s.to = last;
                    }
                }));
            }
            "step-learn-play" => intents.push(Intent::LearnStep((learning != 0).then_some(StepTrigger::Play))),
            "step-learn-reset" => intents.push(Intent::LearnStep((learning != 1).then_some(StepTrigger::Reset))),
            "step-clear-play-key" => intents.push(Intent::ClearStep(StepTrigger::Play, true)),
            "step-clear-play-midi" => intents.push(Intent::ClearStep(StepTrigger::Play, false)),
            "step-clear-reset-key" => intents.push(Intent::ClearStep(StepTrigger::Reset, true)),
            "step-clear-reset-midi" => intents.push(Intent::ClearStep(StepTrigger::Reset, false)),
            "move-open" => {
                // From the first letter that has tiles (A when none has).
                if let Some(from) = self.sources(snap).into_iter().next().or(Some("A".into())) {
                    let to = self
                        .targets(snap, &from)
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                    self.moving = Some(Move {
                        from,
                        scope: 0,
                        group: snap.project.groups.first().map(|g| g.id),
                        to,
                    });
                }
            }
            "move-scope" => {
                if let Some(m) = &mut self.moving {
                    m.scope = row as i32;
                }
            }
            "move-cancel" => self.moving = None,
            // From the first group that has tiles, to the next group after it.
            "gmove-open" => {
                let g = &snap.project.groups;
                let has = |id| snap.project.carts().any(|(_, c)| c.cart.group == Some(id));
                let fi = g.iter().position(|x| has(x.id)).unwrap_or(0);
                if g.len() > 1 {
                    self.group_moving = Some(GroupMove {
                        from: g[fi].id,
                        to: g[(fi + 1) % g.len()].id,
                    });
                }
            }
            "gmove-cancel" => self.group_moving = None,
            "gmove-confirm" => {
                if let Some(m) = self.group_moving.take() {
                    intents.push(Intent::MoveGroup(m.from, m.to));
                }
            }
            "move-confirm" => {
                // Only to a letter set up here (it may have stopped being one since).
                if let Some(m) = self.moving.take().filter(|m| self.targets(snap, &m.from).contains(&m.to)) {
                    let scope = match (m.scope, m.group) {
                        (1, _) => bubble_control::ReassignScope::Page(snap.page),
                        (2, Some(g)) => bubble_control::ReassignScope::Group(g),
                        _ => bubble_control::ReassignScope::All,
                    };
                    intents.push(Intent::ReassignOutputs(Some(m.from), m.to, scope));
                }
            }
            "add-group" => intents.push(Intent::AddGroup),
            "remove-group" => {
                let mut groups = snap.project.groups.clone();
                if row < groups.len() {
                    groups.remove(row);
                    intents.push(Intent::SetGroups(groups));
                }
            }
            "add-page" => intents.push(Intent::AddPage),
            "rows-up" | "rows-down" | "cols-up" | "cols-down" => {
                if let Some(pg) = snap.project.pages.get(row) {
                    let (max_r, max_c) = bubble_project::validate::grid_limit(pg.rows, pg.cols);
                    let step = |v: u16, up: bool, max: u16| {
                        if up {
                            (v + 1).min(max)
                        } else {
                            v.saturating_sub(1).max(1)
                        }
                    };
                    let (r, c) = match what {
                        "rows-up" => (step(pg.rows, true, max_r), pg.cols),
                        "rows-down" => (step(pg.rows, false, max_r), pg.cols),
                        "cols-up" => (pg.rows, step(pg.cols, true, max_c)),
                        _ => (pg.rows, step(pg.cols, false, max_c)),
                    };
                    if (r, c) != (pg.rows, pg.cols) && menu::grid_fits(snap, row, r, c) {
                        intents.push(Intent::ResizePage(row, r, c));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Copies the main window's look onto a tool window, which has its own `Theme`.
macro_rules! share_theme {
    ($ui:expr, $win:expr) => {{
        let theme = $ui.global::<crate::Theme>();
        let t = $win.global::<crate::Theme>();
        if t.get_mac() != theme.get_mac() {
            t.set_mac(theme.get_mac());
        }
        if t.get_ui_font() != theme.get_ui_font() {
            t.set_ui_font(theme.get_ui_font());
        }
        if t.get_mono_font() != theme.get_mono_font() {
            t.set_mono_font(theme.get_mono_font());
        }
        if t.get_appearance() != theme.get_appearance() {
            t.set_appearance(theme.get_appearance());
        }
        if t.get_system_dark() != theme.get_system_dark() {
            t.set_system_dark(theme.get_system_dark());
        }
        if t.get_accent_base() != theme.get_accent_base() {
            t.set_accent_base(theme.get_accent_base());
            t.set_accent_light(theme.get_accent_light());
            t.set_accent_deep(theme.get_accent_deep());
        }
    }};
}
pub(crate) use share_theme;

/// Opens a native menu of the window's pop-up rows at (x, y), outside the handler
/// that asked (see `window::on_main`).
pub fn open_menu<C: ComponentHandle + 'static>(win: &C, x: f32, y: f32, open: fn(&C)) {
    let w = win.as_weak();
    crate::window::on_main(move || {
        if let Some(win) = w.upgrade() {
            crate::window::run_menu(x, y, || open(&win));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_offers_the_formats_its_device_has_channels_for() {
        // Mono from 1 channel, stereo from 2, 5.1 only from 6 (owner, 2026-12-19).
        assert_eq!(widths_for(1), vec![1]);
        assert_eq!(widths_for(2), vec![1, 2]);
        assert_eq!(widths_for(4), vec![1, 2]);
        assert_eq!(widths_for(16), vec![1, 2, 6]);
        // Ranges with a plain hyphen.
        assert_eq!(range_text(0, 6), "Ch 1-6");
        assert_eq!(range_text(2, 2), "Ch 3+4");
        assert_eq!(format_text(4, 1), "Mono (Ch 5)");
    }
}
