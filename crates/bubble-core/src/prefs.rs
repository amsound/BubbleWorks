//! Per-machine preferences, stored as JSON in the
//! platform config directory. Never part of a project.

use std::path::PathBuf;

use bubble_control::Machine;
use bubble_project::MouseMode;
use serde::{Deserialize, Serialize};

/// One enabled output, in letter order (the first is Output A).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputPref {
    /// Device name as listed; empty = the system default device.
    pub device: String,
    /// First channel, 0-based.
    pub first_channel: u16,
    /// 1 (mono), 2 (stereo) or 6 (5.1).
    pub channels: u16,
    /// Optional name shown after the letter ("Output A - PA").
    #[serde(default)]
    pub alias: String,
}

/// [`Prefs::playing_outputs`] for any list (a draft in Settings). Output A on the test
/// device (only by hand-editing: Settings never offers it) plays on the system default.
pub fn playing_outputs(list: &[OutputPref]) -> Vec<OutputPref> {
    let a = list
        .first()
        .filter(|o| !o.is_test_device() && !o.is_not_set_up())
        .cloned()
        .unwrap_or_else(OutputPref::system_default);
    list.iter()
        .enumerate()
        .map(|(i, o)| {
            if i == 0 || o.is_test_device() || o.is_not_set_up() {
                OutputPref {
                    alias: o.alias.clone(),
                    ..a.clone()
                }
            } else {
                o.clone()
            }
        })
        .collect()
}

impl OutputPref {
    /// The device name of the test device (B-085): an output with no real device yet,
    /// for building a show without its interface. Every output on it is planned on one
    /// pretend 16-channel interface, and plays where Output A plays. A name no real
    /// device has; an older build reads it as a device that is not connected.
    pub const TEST_DEVICE: &'static str = "(test device)";
    /// The test device's channels.
    pub const TEST_DEVICE_CHANNELS: u16 = 16;

    /// The device of a deleted output that had outputs after it (B-085): the letter
    /// stays, not set up, so the letters after it never change. Its tiles play where
    /// Output A plays until they are moved. Never at the end of the saved list. A
    /// name no real device has.
    pub const NOT_SET_UP: &'static str = "(not set up)";

    /// A letter kept with no output (see [`Self::NOT_SET_UP`]).
    pub fn not_set_up() -> Self {
        OutputPref {
            device: Self::NOT_SET_UP.into(),
            first_channel: 0,
            channels: 2,
            alias: String::new(),
        }
    }

    /// Whether this letter is kept with no output.
    pub fn is_not_set_up(&self) -> bool {
        self.device == Self::NOT_SET_UP
    }

    /// Whether this output is on the test device.
    pub fn is_test_device(&self) -> bool {
        self.device == Self::TEST_DEVICE
    }

    /// The test device's name as shown.
    pub fn test_device_name() -> &'static str {
        if cfg!(target_os = "macos") {
            "Test Device (16 Channels)"
        } else {
            "Test device (16 channels)"
        }
    }

    pub fn system_default() -> Self {
        OutputPref {
            device: String::new(),
            first_channel: 0,
            channels: 2,
            alias: String::new(),
        }
    }

    /// "Ch 1", "Ch 1+2" or "Ch 1-6 (5.1)", as Settings shows them (ranges with a
    /// plain hyphen, owner 2026-12-19).
    pub fn channel_text(&self) -> String {
        let a = self.first_channel + 1;
        match self.channels {
            1 => format!("Ch {a}"),
            2 => format!("Ch {a}+{}", a + 1),
            6 => format!("Ch {a}-{} (5.1)", a + 5),
            n => format!("Ch {a}-{}", a + n - 1),
        }
    }
}

/// Light or dark interface, or whatever the system uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// The main window's last place: outer position and inner size in logical points
/// (zoom-independent), and whether it was maximised. When maximised, the position and
/// size are those it returns to when un-maximised.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlace {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowPlace {
    /// Plausible enough to restore (not a size or place from a broken save).
    pub fn usable(&self) -> bool {
        let ok = |v: f32| v.is_finite() && v.abs() < 20_000.0;
        ok(self.x) && ok(self.y) && ok(self.w) && ok(self.h) && self.w >= 640.0 && self.h >= 420.0
    }
}

/// Default engine rate: 48 kHz (broadcast standard).
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Output device name; `None` = system default.
    pub audio_device: Option<String>,
    /// Fixed callback size in frames; `None` = the device's default. No longer a
    /// setting (D-74): a size saved before is dropped when the preferences load.
    pub buffer_frames: Option<u32>,
    /// Before D-76: MIDI input port names to open (empty = all ports). Read once, to
    /// switch off the other devices, then cleared (`note_midi_ports`).
    pub midi_inputs: Vec<String>,
    /// Before D-76: MIDI input switched off. Read once like `midi_inputs`.
    pub midi_disabled: bool,
    /// MIDI devices switched off; any other device is open (a new one is on).
    pub midi_off: Vec<String>,
    /// Every MIDI device seen, in the order first seen, so one switched on but
    /// unplugged can still be listed.
    pub midi_seen: Vec<String>,
    pub last_project: Option<PathBuf>,
    /// Windows: not to link .bubble files to Bubble.
    pub no_file_link: bool,
    /// Settings ▸ Audio's status section left open.
    pub audio_status_open: bool,
    pub recent_projects: Vec<PathBuf>,
    pub ui_scale: Option<f32>,
    /// Bottom page/stop bar height: 0 small, 1 medium, 2 large (touch screens).
    pub bar_size: u8,
    /// The page bar at the top of the window instead of the bottom.
    pub bar_top: bool,
    /// The Settings and Session Settings windows' heights: as tall as the tallest
    /// section seen, so they open showing everything (Settings: not counting Audio
    /// status's details; renamed from `settings_height`, which counted them; Session
    /// Settings' from `session_settings_height`, which had no upper limit).
    pub settings_tallest: Option<f32>,
    pub session_settings_tallest: Option<f32>,
    /// Seconds before the end that a playing cart turns red; 0 is off, `None` 3 s.
    /// (Sessions saved before it moved here keep theirs in `settings.extra`, unused.)
    pub ending_warning_s: Option<f32>,
    /// Don't check that the system volume of each output device is at full when it
    /// opens (on by default).
    pub skip_volume_check: bool,
    /// How a playing cart shows its progress: 0 a bar along the bottom, 1 a dial by
    /// the time, 2 the countdown only.
    pub tile_progress: u8,
    /// Enabled outputs in letter order; empty = the system default device as Output A.
    pub outputs: Vec<OutputPref>,
    /// Engine sample rate for every output device; 0 = 48 kHz.
    pub sample_rate: u32,
    /// The outputs were reordered by hand (otherwise device/channel order).
    pub outputs_custom_order: bool,
    /// Folder new sessions are created in (default ~/Bubble).
    pub session_root: Option<PathBuf>,
    /// Light, dark, or follow the system.
    pub appearance: Appearance,
    /// Where the main window was, restored at launch.
    pub window: Option<WindowPlace>,
    /// Attenuation of everything Bubble plays on this machine, in dB (`None` = −10 dB).
    pub output_level_db: Option<f32>,
    /// The output safety limiter (`None` = on).
    pub limiter: Option<bool>,
    /// What a click on a cart does (`None` = click toggles play/stop).
    pub mouse_mode: Option<MouseMode>,
}

fn dir() -> Option<PathBuf> {
    crate::dirs::config_dir()
}

pub fn path() -> Option<PathBuf> {
    dir().map(|d| d.join("preferences.json"))
}

impl Prefs {
    pub fn load() -> Prefs {
        let mut p: Prefs = path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(frames) = p.buffer_frames.take() {
            crate::log::info(&format!(
                "audio buffer of {frames} frames saved before is no longer used: device default"
            ));
        }
        p
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(p) = path() else { return Ok(()) };
        let json = serde_json::to_string_pretty(self).expect("prefs serialise");
        bubble_project::io::write_atomic(&p, json.as_bytes(), false)
    }

    /// The file and bytes of a save, for the file writer.
    pub fn encoded(&self) -> Option<(PathBuf, Vec<u8>)> {
        let json = serde_json::to_string_pretty(self).expect("prefs serialise");
        Some((path()?, json.into_bytes()))
    }

    /// The devices among `ports` to leave closed. Until the settings from before
    /// D-76 are turned into switches, they decide: MIDI off closes every device, a
    /// chosen list closes the rest.
    pub fn midi_closed(&self, ports: &[String]) -> Vec<String> {
        ports
            .iter()
            .filter(|p| {
                self.midi_disabled
                    || self.midi_off.contains(p)
                    || !self.midi_inputs.is_empty() && !self.midi_inputs.contains(p)
            })
            .cloned()
            .collect()
    }

    /// Whether device `name` is switched on.
    pub fn midi_on(&self, name: &str) -> bool {
        self.midi_closed(&[name.to_string()]).is_empty()
    }

    /// Notes the devices found. The first time any is found, the settings from
    /// before D-76 become switches: each device they kept closed is switched off.
    /// Returns whether the preferences changed (to be saved).
    pub fn note_midi_ports(&mut self, ports: &[String]) -> bool {
        let mut changed = false;
        if !ports.is_empty() && (self.midi_disabled || !self.midi_inputs.is_empty()) {
            for p in self.midi_closed(ports) {
                if !self.midi_off.contains(&p) {
                    self.midi_off.push(p);
                }
            }
            self.midi_disabled = false;
            self.midi_inputs.clear();
            changed = true;
        }
        for p in ports {
            if !self.midi_seen.contains(p) {
                self.midi_seen.push(p.clone());
                changed = true;
            }
        }
        changed
    }

    /// Switches device `name` on or off.
    pub fn toggle_midi(&mut self, name: &str) {
        if self.midi_on(name) {
            self.midi_off.push(name.to_string());
        } else {
            self.midi_off.retain(|n| n != name);
            // A device still under the old chosen list joins it.
            if !self.midi_inputs.is_empty() && !self.midi_inputs.iter().any(|n| n == name) {
                self.midi_inputs.push(name.to_string());
            }
        }
    }

    /// Settings' MIDI rows: (device, on, connected). Every device found now, then
    /// those switched on but not connected, in the order first seen. A device never
    /// seen shows off: it waits for Rescan or its switch to open.
    pub fn midi_rows(&self, ports: &[String]) -> Vec<(String, bool, bool)> {
        let mut rows: Vec<(String, bool, bool)> = ports
            .iter()
            .map(|p| (p.clone(), self.midi_on(p) && self.midi_seen.contains(p), true))
            .collect();
        for p in &self.midi_seen {
            if !ports.contains(p) && self.midi_on(p) {
                rows.push((p.clone(), true, false));
            }
        }
        rows
    }

    /// Outputs in letter order (never empty).
    pub fn effective_outputs(&self) -> Vec<OutputPref> {
        if self.outputs.is_empty() {
            let mut o = OutputPref::system_default();
            if let Some(d) = &self.audio_device {
                o.device = d.clone();
            }
            vec![o]
        } else {
            self.outputs.clone()
        }
    }

    /// The outputs as audio plays them: one on the test device plays where Output A
    /// plays, so it is A's device and channels here (its own label kept). Opening,
    /// routing and the device watch read this, never the test device itself.
    pub fn playing_outputs(&self) -> Vec<OutputPref> {
        playing_outputs(&self.effective_outputs())
    }

    pub fn rate(&self) -> u32 {
        // 48 kHz, or 44.1 kHz; anything else (an older 96 kHz setting) is the default.
        if self.sample_rate == 44_100 {
            44_100
        } else {
            DEFAULT_SAMPLE_RATE
        }
    }

    /// Output level, limiter and mouse mode, as the controller takes them.
    pub fn ending_warning(&self) -> f32 {
        self.ending_warning_s.unwrap_or(3.0)
    }

    pub fn machine(&self) -> Machine {
        let d = Machine::default();
        Machine {
            output_level_db: self.output_level_db.unwrap_or(d.output_level_db),
            limiter: self.limiter.unwrap_or(d.limiter),
            mouse_mode: self.mouse_mode.unwrap_or(d.mouse_mode),
        }
    }

    /// Sessions saved before output level, limiter and mouse mode moved to the
    /// machine still carry them: the first session opened sets what this machine has
    /// not set yet, so nothing changes for whoever was using them. True if any were taken.
    pub fn adopt_from_session(&mut self, settings: &bubble_project::ProjectSettings) -> bool {
        let x = &settings.extra;
        let mut took = false;
        if self.output_level_db.is_none()
            && let Some(db) = x.get("master_gain_db").and_then(|v| v.as_f64())
        {
            self.output_level_db = Some((db as f32).clamp(-60.0, 12.0));
            took = true;
        }
        if self.limiter.is_none()
            && let Some(on) = x.get("limiter").and_then(|v| v.as_bool())
        {
            self.limiter = Some(on);
            took = true;
        }
        if self.mouse_mode.is_none()
            && let Some(m) = x
                .get("mouse_mode")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        {
            self.mouse_mode = Some(m);
            took = true;
        }
        took
    }

    pub fn add_recent(&mut self, p: PathBuf) {
        self.recent_projects.retain(|x| *x != p);
        self.recent_projects.insert(0, p.clone());
        self.recent_projects.truncate(10);
        self.last_project = Some(p);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn outputs_on_the_test_device_play_as_output_a() {
        let o = |device: &str, first: u16, alias: &str| OutputPref {
            device: device.into(),
            first_channel: first,
            channels: 2,
            alias: alias.into(),
        };
        let t = OutputPref::TEST_DEVICE;
        let played = playing_outputs(&[o("D", 2, ""), o(t, 6, "Stings"), o("E", 0, "")]);
        assert_eq!(played, vec![o("D", 2, ""), o("D", 2, "Stings"), o("E", 0, "")]);
        // So does a letter kept with no output (a deleted output's place).
        let gap = OutputPref::not_set_up();
        assert_eq!(playing_outputs(&[o("D", 2, ""), gap])[1], o("D", 2, ""));
        // A itself on the test device (never offered) plays on the system default.
        let played = playing_outputs(&[o(t, 0, ""), o(t, 2, "")]);
        assert!(played.iter().all(|p| p.device.is_empty() && p.first_channel == 0));
        // Kept across a save and load like any device name.
        let back: OutputPref = serde_json::from_str(&serde_json::to_string(&o(t, 4, "PA")).unwrap()).unwrap();
        assert!(back.is_test_device() && back.first_channel == 4);
    }
    use super::*;

    #[test]
    fn an_old_session_sets_only_what_the_machine_has_not() {
        let s: bubble_project::ProjectSettings = serde_json::from_str(
            r#"{"master_gain_db": 0.0, "limiter": false, "mouse_mode": "left_play_right_stop"}"#,
        )
        .unwrap();
        let mut p = Prefs {
            limiter: Some(true),
            ..Default::default()
        };
        assert!(p.adopt_from_session(&s));
        let m = p.machine();
        assert_eq!(m.output_level_db, 0.0);
        assert!(m.limiter, "already set on this machine");
        assert_eq!(m.mouse_mode, MouseMode::LeftPlayRightStop);
        // Once set, a session no longer changes them.
        assert!(!p.adopt_from_session(&s));
    }

    #[test]
    fn a_new_machine_defaults_to_minus_10_db_limiter_on() {
        let m = Prefs::default().machine();
        assert_eq!(m.output_level_db, -10.0);
        assert!(m.limiter);
        assert_eq!(m.mouse_mode, MouseMode::Toggle);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_midi_devices_are_on() {
        let mut p = Prefs::default();
        assert!(!p.note_midi_ports(&[]));
        assert!(p.note_midi_ports(&names(&["Pad", "Keys"])));
        assert!(p.midi_closed(&names(&["Pad", "Keys", "New"])).is_empty());
        assert_eq!(p.midi_seen, names(&["Pad", "Keys"]));
        assert!(!p.note_midi_ports(&names(&["Pad", "Keys"])), "nothing new: no save");
    }

    #[test]
    fn midi_switched_off_before_switches_each_device_off() {
        let mut p = Prefs { midi_disabled: true, ..Prefs::default() };
        // No device yet: everything stays closed, and the old setting is kept.
        assert!(!p.note_midi_ports(&[]));
        assert!(p.midi_disabled);
        assert_eq!(p.midi_closed(&names(&["Pad"])), names(&["Pad"]));
        assert!(p.note_midi_ports(&names(&["Pad", "Keys"])));
        assert!(!p.midi_disabled);
        assert_eq!(p.midi_off, names(&["Pad", "Keys"]));
        // A device seen for the first time later is on.
        assert_eq!(p.midi_closed(&names(&["Pad", "Keys", "New"])), names(&["Pad", "Keys"]));
    }

    #[test]
    fn chosen_ports_before_switch_the_others_off() {
        let mut p = Prefs { midi_inputs: names(&["Pad"]), ..Prefs::default() };
        assert!(p.note_midi_ports(&names(&["Pad", "Keys"])));
        assert!(p.midi_inputs.is_empty());
        assert_eq!(p.midi_off, names(&["Keys"]));
        assert!(p.midi_on("Pad"));
        assert!(!p.midi_on("Keys"));
    }

    #[test]
    fn midi_toggles_and_rows() {
        let mut p = Prefs::default();
        p.note_midi_ports(&names(&["Pad", "Keys", "Old"]));
        p.toggle_midi("Keys");
        assert!(!p.midi_on("Keys"));
        p.toggle_midi("Keys");
        assert!(p.midi_on("Keys"));
        p.toggle_midi("Old");
        p.toggle_midi("Keys");
        // Pad unplugged and on: listed, not connected. Old unplugged and off: not listed.
        let rows = p.midi_rows(&names(&["Keys"]));
        assert_eq!(
            rows,
            vec![("Keys".to_string(), false, true), ("Pad".to_string(), true, false)]
        );
    }

    #[test]
    fn toggling_under_the_old_list_opens_the_device() {
        let mut p = Prefs { midi_inputs: names(&["Pad"]), ..Prefs::default() };
        assert!(!p.midi_on("Keys"));
        p.toggle_midi("Keys");
        assert!(p.midi_on("Keys"));
        p.toggle_midi("Pad");
        assert!(!p.midi_on("Pad"));
    }
}
