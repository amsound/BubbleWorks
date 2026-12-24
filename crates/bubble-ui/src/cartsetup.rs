//! Cart Setup: one cart in detail, in its own window (`ui/cartsetup.slint`).
//!
//! Edits go to a draft: OK replaces the cart with it (one undo step), Cancel drops it,
//! and closing the window with unkept edits asks first (app.rs). While the cart is
//! auditioned, what you hear follows the draft at once (gain, mute, speed, loop,
//! trims). The waveform is drawn from paths made here for the part on screen, and every
//! press, drag, scroll, pinch and key in it comes here: only the IN and OUT handles
//! (or their tabs at the edge, when off screen) move In and Out; a click places the
//! cursor, a double-click plays from there, a drag elsewhere scrolls.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bubble_control::{AssetState, CartState as Cs, VoiceSection, describe, rescale_points};
use bubble_core::app::Core;
use bubble_core::meter::{Ppm, scale_pos, zone};
use bubble_core::{Intent, Snapshot};
use bubble_engine::Overview;
use bubble_project::{
    Action, AssetRef, BindingSource, Cart, FadeSpec, OutroStart, Retrigger, Section, Sections, StopScope,
    Trim,
};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};
use uuid::Uuid;

use crate::model;
use crate::{MeterBar, PopupRow, SetupInfo, WaveMark, WaveRegion};

/// Pixels either side of a handle (or the playhead) that grab it.
const GRAB: f32 = 12.0;
/// How near a finger must land to grab a line (a fingertip is about 40 pt across).
const GRAB_TOUCH: f32 = 24.0;
/// How far a finger may wobble and still count as a tap.
const TAP_TOUCH: f32 = 10.0;
/// The IN and OUT flags at the top of their lines also grab them.
const FLAG_H: f32 = 22.0;
const FLAG_W: f32 = 34.0;
/// Width of the edge strip that scrolls while a handle is dragged into it.
const EDGE: f32 = 32.0;
/// Shortest In–Out (seconds).
const MIN_LEN: f64 = 0.001;

/// The section whose In and Out the editor shows, with Sections on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Intro,
    Main,
    Outro,
}

impl Part {
    fn index(self) -> i32 {
        match self {
            Part::Intro => 0,
            Part::Main => 1,
            Part::Outro => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Part::Intro => "INTRO",
            Part::Main => "MAIN",
            Part::Outro => "OUTRO",
        }
    }

    /// The part a voice in sections is playing.
    fn of(s: VoiceSection) -> Option<Part> {
        match s {
            VoiceSection::Intro => Some(Part::Intro),
            VoiceSection::Main | VoiceSection::MainThenOutro => Some(Part::Main),
            VoiceSection::Outro => Some(Part::Outro),
            VoiceSection::Whole => None,
        }
    }
}

/// Section colours: Intro, Main, Outro.
const PART_RGB: [[u8; 3]; 3] = [[0xBF, 0x5A, 0xF2], [0x30, 0xD1, 0x58], [0xFF, 0x9F, 0x0A]];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Handle {
    In,
    Out,
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    Handle(Handle),
    /// The playhead while playing: dragging it moves the audition.
    Playhead,
    /// The cursor while not playing: dragging it moves where Play starts from.
    Cursor,
    /// Dragging the waveform itself scrolls it.
    Pan {
        x: f32,
        start: f64,
    },
}

/// A choice in one of the pop-up buttons' native menus.
#[derive(Clone, Debug)]
enum Pick {
    Output(usize),
    FadeIn(Option<u32>),
    FadeOut(Option<u32>),
    Retrigger(Option<Retrigger>),
    Group(Option<Uuid>),
}

pub struct Setup {
    pub win: crate::CartSetupWindow,
    pub id: Uuid,
    /// Why the play delay as typed cannot be used (OK waits until it is put right).
    pub delay_error: Option<&'static str>,
    pub draft: Cart,
    /// The cart as it is in the session (what OK compares against).
    pub base: Cart,
    /// The file the points of both are counted in, as the session had it.
    pub file: Option<AssetRef>,
    // The view: `start` and `span` in seconds of the file.
    start: f64,
    span: f64,
    dur: f64,
    rate: f64,
    frames: u64,
    channels: u16,
    overview: Option<Arc<Overview>>,
    cursor: Option<f64>,
    last: Handle,
    drag: Option<Drag>,
    press: f32,
    moved: bool,
    /// The press under way is a finger: a wider grab and a looser tap (a finger wobbles;
    /// with a 3 pt allowance a tap often counted as a small drag and placed nothing).
    by_touch: bool,
    /// Pointer x in the wave area, while it is over or dragging in it.
    pointer: Option<f32>,
    ppm: Ppm,
    /// The meter's bars, one per channel of the cart's output.
    meter: std::rc::Rc<VecModel<MeterBar>>,
    /// Peaks are thrown away until then: on opening (what the cart played before is
    /// still held) and when the output changes (the stopped audition's last block).
    meter_quiet_until: Instant,
    last_meter: Instant,
    wave_sig: (u64, u64, u32, u32, usize, u32),
    /// The first waveform image's time has been logged.
    wave_timed: bool,
    /// The ruler marks and section regions last sent to the window.
    ruler_last: Vec<WaveMark>,
    regions_last: Vec<WaveRegion>,
    popup: Vec<Pick>,
    /// Sliders and text to set from here on the next show (opening, a reset).
    push: bool,
    /// Two-finger pinch on a touch screen: the fingers and the last distance.
    touches: Vec<(u64, f64, f64)>,
    pinch: Option<f64>,
    /// What a touch asked for that the window sends on (`take_queued`): a pinch that
    /// began over the held playhead lets it go.
    queued: Vec<Intent>,
    /// The playhead was grabbed while playing: it carries on when let go.
    resume: bool,
    /// With Sections on: the section being edited and auditioned, and whether the
    /// audition loops it (the transport's loop; the cart's own Loop is not used).
    part: Part,
    audition_loop: bool,
    /// Scrubbing: when the held playhead last moved, and whether it is sounding.
    scrub_at: Option<Instant>,
    sounding: bool,
}

/// The readout's time: "00:00.00", minutes always two digits.
fn fmt_lcd(s: f64) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0).floor();
    format!("{:02}:{:05.2}", m as u32, s - m * 60.0)
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0).floor();
    format!("{}:{:05.2}", m as u32, s - m * 60.0)
}

/// A time typed or pasted into In or Out: "12.5", "0:12.50", "00:12.50" or
/// "1:02:03.40" (a comma for the point too). A leading "-", "−" or "@" from the
/// readouts is dropped. `None` when it is not a time.
fn parse_time(text: &str) -> Option<f64> {
    let t = text.trim().trim_start_matches(['-', '−', '@']).trim();
    let parts: Vec<&str> = t.split(':').collect();
    if t.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.trim().is_empty()) {
        return None;
    }
    let (last, rest) = parts.split_last()?;
    let secs: f64 = last.trim().replace(',', ".").parse().ok()?;
    if !secs.is_finite() || secs < 0.0 || (!rest.is_empty() && secs >= 60.0) {
        return None;
    }
    let mut total = 0.0;
    for (i, p) in rest.iter().enumerate() {
        let v: u32 = p.trim().parse().ok()?;
        // Minutes under an hour are under 60.
        if i > 0 && v >= 60 {
            return None;
        }
        total = total * 60.0 + v as f64;
    }
    Some(total * 60.0 + secs)
}

/// What [`trim_for`] works out: the points in seconds, in frames (`out_f` before it is
/// kept above `in_f`, as the "is this the whole file" check wants it), and the trim.
struct Trimmed {
    in_s: f64,
    out_s: f64,
    in_f: u64,
    out_f: u64,
    trim: Trim,
}

/// The In and Out points (seconds, as kept) and the trim in frames that a requested In
/// and Out become in a file of `dur` seconds and `frames` frames at `rate`: In inside the
/// file, Out at least `MIN_LEN` after it and no later than the end. `None` for a file
/// with no length (nothing to trim). Pure, so it can be tested on degenerate files.
fn trim_for(in_s: f64, out_s: f64, dur: f64, rate: f64, frames: u64) -> Option<Trimmed> {
    if dur <= 0.0 {
        return None;
    }
    let in_s = in_s.clamp(0.0, (dur - MIN_LEN).max(0.0));
    // Not `clamp`: that panics when its minimum is above its maximum, which happens
    // for a file shorter than MIN_LEN (in_s is 0 then, so the out point is the end).
    let out_s = out_s.max(in_s + MIN_LEN).min(dur);
    let in_f = (in_s * rate).round() as u64;
    let out_f = ((out_s * rate).round() as u64).min(frames);
    let t = Trim {
        in_frames: in_f,
        out_frames: out_f.max(in_f + 1),
    };
    Some(Trimmed {
        in_s,
        out_s,
        in_f,
        out_f,
        trim: t,
    })
}

/// The In and Out to ask for when a handle is moved to `t`, the points being `a` and `b`:
/// the moved handle stops `MIN_LEN` short of the other.
fn handle_to(h: Handle, t: f64, a: f64, b: f64) -> (f64, f64) {
    match h {
        Handle::In => (t.min(b - MIN_LEN), b),
        Handle::Out => (a, t.max(a + MIN_LEN)),
    }
}

/// The view's start and span (seconds) kept inside a file of `dur` seconds: as far in as
/// the fine envelope has detail, as far out as the whole file.
fn view_clamped(start: f64, span: f64, dur: f64) -> (f64, f64) {
    // As far in as the fine envelope has detail: 10 ms across the view for most
    // files (a few frames per pixel), more for very long ones.
    let min_span = (dur / 65_536.0).max(0.01).min(dur);
    let span = span.clamp(min_span, dur.max(min_span));
    let start = start.clamp(0.0, (dur - span).max(0.0));
    (start, span)
}

/// A file's length for the header: "00:20", "03:41", "1:02:05".
fn length_text(s: f64) -> String {
    let t = s.max(0.0).round() as u64;
    let (h, m, sec) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

/// "MAIN" as "Main".
fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_string() + &c.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// A colour's relative luminance (sRGB, 0 to 1).
fn luminance([r, g, b]: [u8; 3]) -> f32 {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// A play delay as shown: "" for none, else "12.3 s".
fn delay_text(ms: u32) -> String {
    if ms == 0 {
        String::new()
    } else {
        format!("{:.1} s", ms as f32 / 1000.0)
    }
}

/// A play delay as typed ("12.3", "12.3 s", "12,3"), to the tenth. Something that is
/// not a number, below zero or over 999.9 s is refused with the reason to show.
pub fn parse_delay(text: &str) -> Result<u32, &'static str> {
    let t = text
        .trim()
        .trim_end_matches(['s', 'S'])
        .trim()
        .replace(',', ".");
    if t.is_empty() {
        return Ok(0);
    }
    let v: f64 = t.parse().map_err(|_| "Type seconds, such as 2.5")?;
    if !v.is_finite() || v < 0.0 {
        return Err("Type seconds, such as 2.5");
    }
    let ms = (v * 10.0).round() as u64 * 100;
    if ms > bubble_project::validate::MAX_PLAY_DELAY_MS as u64 {
        return Err("At most 999.9 s");
    }
    Ok(ms as u32)
}

pub(crate) fn retrigger_text(r: Retrigger) -> &'static str {
    match r {
        Retrigger::Restart => "Restart",
        Retrigger::Overlap => "Overlap",
        Retrigger::ToggleStop => {
            if cfg!(target_os = "macos") {
                "Toggle Stop"
            } else {
                "Toggle stop"
            }
        }
        Retrigger::Ignore => "Ignore",
    }
}

fn pan_text(p: f32) -> String {
    if p.abs() < 0.005 {
        "Centre".into()
    } else if p < 0.0 {
        format!("L {:.0}", -p * 100.0)
    } else {
        format!("R {:.0}", p * 100.0)
    }
}

fn gain_text(db: f32) -> String {
    let v = (db * 10.0).round() / 10.0;
    if v == 0.0 {
        "0.0 dB".into()
    } else if v > 0.0 {
        format!("+{v:.1} dB")
    } else {
        format!("−{:.1} dB", -v)
    }
}

impl Setup {
    pub fn new(win: crate::CartSetupWindow, cart: Cart) -> Self {
        Setup {
            win,
            id: cart.id,
            delay_error: None,
            draft: cart.clone(),
            base: cart,
            file: None,
            start: 0.0,
            span: 0.0,
            dur: 0.0,
            rate: 1.0,
            frames: 0,
            channels: 0,
            overview: None,
            cursor: None,
            last: Handle::In,
            drag: None,
            press: 0.0,
            moved: false,
            by_touch: false,
            pointer: None,
            ppm: Ppm::default(),
            meter: std::rc::Rc::new(VecModel::default()),
            meter_quiet_until: Instant::now() + Duration::from_millis(150),
            last_meter: Instant::now(),
            wave_sig: (0, 0, 0, 0, 0, 0),
            wave_timed: false,
            ruler_last: Vec::new(),
            regions_last: Vec::new(),
            popup: Vec::new(),
            push: true,
            touches: Vec::new(),
            pinch: None,
            queued: Vec::new(),
            resume: false,
            part: Part::Main,
            audition_loop: false,
            scrub_at: None,
            sounding: false,
        }
    }

    /// The cart plays on after Cancel: as it was before this window's changes.
    pub fn restore_live(&self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let (d, b) = (&self.draft, &self.base);
        if !self.playing(snap) {
            return;
        }
        if d.gain_db != b.gain_db || d.muted != b.muted {
            intents.push(Intent::LiveGain(self.id, b.gain_db, b.muted));
        }
        if d.speed != b.speed {
            intents.push(Intent::LiveSpeedRamp(self.id, b.speed, 40));
        }
        if d.pan != b.pan {
            intents.push(Intent::LivePan(self.id, b.pan));
        }
        if d.looping != b.looping {
            intents.push(Intent::LiveLoop(self.id, b.looping));
        }
        if (d.fade_in, d.fade_out) != (b.fade_in, b.fade_out) {
            intents.push(Intent::LiveFades(self.id, b.fade_in, b.fade_out));
        }
        if self.trims_of(d) != self.trims_of(b) {
            let (start, end) = self.trims_of(b);
            intents.push(Intent::LiveTrim(self.id, start, end));
        }
    }

    /// Sections, while they are switched on.
    fn sections(&self) -> Option<&Sections> {
        self.draft.sections.as_ref().filter(|s| s.on)
    }

    /// The selected part's In and Out (source frames), if it exists.
    fn part_trim(&self, cart: &Cart, part: Part) -> Option<Trim> {
        let s = cart.sections.as_ref().filter(|s| s.on)?;
        match part {
            Part::Intro => s.intro.map(Section::trim),
            Part::Main => Some(s.main),
            Part::Outro => s.outro.map(Section::trim),
        }
    }

    /// What Play auditions: the cart, or with Sections on only the selected section
    /// (looped by the transport's loop).
    fn audition(&self) -> Cart {
        let mut c = self.draft.clone();
        // Heard at once here, without the cart's play delay.
        c.play_delay_ms = 0;
        if let Some(t) = self.part_trim(&self.draft, self.part) {
            c.sections = None;
            c.trim = Some(t);
        }
        // The transport's loop, never the cart's own Loop (owner, 2026-11-27).
        c.looping = self.audition_loop;
        c
    }

    /// The part a playing voice of this cart is in: the audition's own (`None`), or
    /// a section when the cart plays in sections.
    fn playing_part(&self, snap: &Snapshot) -> Option<Part> {
        snap.runtime.get(&self.id).and_then(|r| Part::of(r.section))
    }

    /// Whether a change to the selected part's points is heard now: the audition, or
    /// the cart playing that very section.
    fn hears_part(&self, snap: &Snapshot) -> bool {
        self.playing(snap) && self.playing_part(snap).is_none_or(|p| p == self.part)
    }

    pub fn changed(&self) -> bool {
        self.draft != self.base
    }

    fn playing(&self, snap: &Snapshot) -> bool {
        snap.runtime
            .get(&self.id)
            .is_some_and(|r| matches!(r.state, Cs::Playing | Cs::Stopping))
    }

    /// Paused here (held at speed 0): read from the cart itself, so it always matches.
    fn paused(&self, snap: &Snapshot) -> bool {
        snap.runtime
            .get(&self.id)
            .is_some_and(|r| matches!(r.state, Cs::Playing | Cs::Stopping) && r.speed < 0.005)
    }

    fn trims(&self) -> (f64, f64) {
        self.trims_of(&self.draft)
    }

    fn trims_of(&self, cart: &Cart) -> (f64, f64) {
        self.trims_of_part(cart, self.part)
    }

    fn trims_of_part(&self, cart: &Cart, part: Part) -> (f64, f64) {
        let t = match cart.sections.filter(|s| s.on) {
            Some(_) => self.part_trim(cart, part),
            None => cart.trim,
        };
        match t {
            Some(t) => (
                t.in_frames as f64 / self.rate,
                // Past the file's end (an imported trim, say), playback stops at the end.
                (t.out_frames as f64 / self.rate).min(self.dur),
            ),
            None => (0.0, self.dur),
        }
    }

    fn set_trims(&mut self, in_s: f64, out_s: f64, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some(Trimmed {
            in_s,
            out_s,
            in_f,
            out_f,
            trim: t,
        }) = trim_for(in_s, out_s, self.dur, self.rate, self.frames)
        else {
            return;
        };
        let part = self.part;
        match self.draft.sections.as_mut().filter(|s| s.on) {
            Some(s) => match part {
                Part::Main => s.main = t,
                Part::Intro => {
                    if let Some(x) = s.intro.as_mut() {
                        (x.in_frames, x.out_frames) = (t.in_frames, t.out_frames);
                    }
                }
                Part::Outro => {
                    if let Some(x) = s.outro.as_mut() {
                        (x.in_frames, x.out_frames) = (t.in_frames, t.out_frames);
                    }
                }
            },
            None => {
                self.draft.trim = (in_f != 0 || out_f < self.frames).then_some(t);
            }
        }
        // Heard straight away while auditioning.
        if self.hears_part(snap) {
            intents.push(Intent::LiveTrim(self.id, in_s, out_s));
        }
    }

    /// The Sections button: on (Main from the cart's In and Out the first time), or off
    /// (the points are kept).
    fn toggle_sections(&mut self) {
        match self.draft.sections.as_mut() {
            Some(s) => s.on = !s.on,
            None => {
                let main = self.draft.trim.unwrap_or(Trim {
                    in_frames: 0,
                    out_frames: self.frames.max(1),
                });
                self.draft.sections = Some(Sections {
                    on: true,
                    intro: None,
                    main,
                    outro: None,
                    outro_starts: OutroStart::EndOfMain,
                    outro_trigger: false,
                });
            }
        }
        self.part = Part::Main;
    }

    /// A chip: selects its section, adding the Intro or Outro the first time, switched
    /// on: the Intro from the file's start to Main's In, the Outro from Main's Out to the
    /// file's end, where there is room (a tenth of a second); otherwise the first or
    /// last five seconds.
    fn choose_part(&mut self, part: Part) {
        let (frames, rate) = (self.frames.max(1), self.rate);
        let room = (0.1 * rate) as u64;
        let few = ((5.0 * rate) as u64).min(frames);
        let Some(s) = self.draft.sections.as_mut().filter(|s| s.on) else {
            return;
        };
        let m = s.main;
        let make = |a: u64, b: u64| Section {
            in_frames: a,
            out_frames: b.max(a + 1),
            on: true,
        };
        match part {
            Part::Intro if s.intro.is_none() => {
                s.intro = Some(if m.in_frames >= room {
                    make(0, m.in_frames)
                } else {
                    make(0, few)
                });
            }
            Part::Outro if s.outro.is_none() => {
                s.outro = Some(if frames.saturating_sub(m.out_frames) >= room {
                    make(m.out_frames, frames)
                } else {
                    make(frames - few, frames)
                });
            }
            _ => {}
        }
        self.part = part;
    }

    /// The Intro's or Outro's switch. Off is the same as not there; switched on the
    /// first time, it is added (the whole file) and selected.
    fn switch_part(&mut self, part: Part) {
        let exists = self.draft.sections.as_ref().is_some_and(|s| match part {
            Part::Intro => s.intro.is_some(),
            Part::Outro => s.outro.is_some(),
            Part::Main => true,
        });
        if !exists {
            self.choose_part(part);
            return;
        }
        if let Some(s) = self.draft.sections.as_mut() {
            let x = match part {
                Part::Intro => s.intro.as_mut(),
                Part::Outro => s.outro.as_mut(),
                Part::Main => None,
            };
            if let Some(x) = x {
                x.on = !x.on;
            }
        }
    }

    fn move_handle(&mut self, h: Handle, t: f64, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let (a, b) = self.trims();
        let (in_s, out_s) = handle_to(h, t, a, b);
        self.set_trims(in_s, out_s, snap, intents);
        self.last = h;
    }

    // ---- the view ----

    fn width(&self) -> f32 {
        self.win.get_wave_width().max(1.0)
    }

    fn x_of(&self, t: f64) -> f32 {
        if self.span <= 0.0 {
            return -100.0;
        }
        ((t - self.start) / self.span * self.width() as f64) as f32
    }

    fn t_of(&self, x: f32) -> f64 {
        (self.start + x as f64 / self.width() as f64 * self.span).clamp(0.0, self.dur)
    }

    fn clamp_view(&mut self) {
        (self.start, self.span) = view_clamped(self.start, self.span, self.dur);
    }

    /// Zooms by `factor` (above 1 zooms in), keeping `anchor` (seconds) where it is.
    fn zoom(&mut self, factor: f64, anchor: f64) {
        if self.dur <= 0.0 {
            return;
        }
        let frac = (anchor - self.start) / self.span;
        self.span /= factor;
        self.clamp_view();
        self.start = anchor - frac * self.span;
        self.clamp_view();
    }

    fn zoom_fit(&mut self) {
        self.start = 0.0;
        self.span = self.dur;
    }

    fn anchor(&self) -> f64 {
        match self.pointer {
            Some(x) => self.t_of(x),
            None => self.start + self.span / 2.0,
        }
    }

    // ---- input from the window ----

    pub fn wave_down(
        &mut self,
        x: f32,
        y: f32,
        touch: bool,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) {
        self.pointer = Some(x);
        self.press = x;
        self.moved = false;
        self.by_touch = touch;
        let grab = if touch { GRAB_TOUCH } else { GRAB };
        if self.pinch.is_some() {
            return;
        }
        let w = self.width();
        let (a, b) = self.trims();
        let (in_x, out_x) = (self.x_of(a), self.x_of(b));
        let top = y < FLAG_H;
        let din = (x - in_x).abs();
        let dout = (x - out_x).abs();
        let dplay = self
            .playhead(snap)
            .map_or(f32::MAX, |t| (x - self.x_of(t)).abs());
        // Not playing: the cursor (where Play starts) can be dragged.
        let dcursor = match (self.playhead(snap), self.cursor) {
            (None, Some(t)) => (x - self.x_of(t)).abs(),
            _ => f32::MAX,
        };
        self.drag = Some(
            // A handle off screen is a tab pinned to its edge.
            if top && in_x < 0.0 && x < 120.0 {
                Drag::Handle(Handle::In)
            } else if top && out_x > w && x > w - 120.0 {
                Drag::Handle(Handle::Out)
            // The flags: IN's to the right of its line, OUT's to the left.
            } else if top && x >= in_x - 4.0 && x <= in_x + FLAG_W && (in_x - out_x).abs() > 1.0 {
                Drag::Handle(Handle::In)
            } else if top && x <= out_x + 4.0 && x >= out_x - FLAG_W {
                Drag::Handle(Handle::Out)
            } else if dplay <= grab && dplay < din.min(dout) {
                Drag::Playhead
            } else if dcursor <= grab && dcursor < din.min(dout) {
                Drag::Cursor
            } else if din <= grab && din <= dout {
                Drag::Handle(Handle::In)
            } else if dout <= grab {
                Drag::Handle(Handle::Out)
            } else {
                Drag::Pan {
                    x,
                    start: self.start,
                }
            },
        );
        match self.drag {
            Some(Drag::Handle(h)) => self.last = h,
            // Holding the playhead still holds the sound; moving it plays from
            // where it is (scrubbing); letting go carries on as before.
            Some(Drag::Playhead) => {
                if !self.paused(snap) {
                    intents.push(Intent::LiveSpeedRamp(self.id, 0.0, 5));
                    self.resume = true;
                }
                self.sounding = false;
            }
            _ => {}
        }
    }

    pub fn wave_move(&mut self, x: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.pointer = Some(x);
        if (x - self.press).abs() > if self.by_touch { TAP_TOUCH } else { 3.0 } {
            self.moved = true;
        }
        match self.drag {
            Some(Drag::Handle(h)) if self.moved => {
                let t = self.t_of(x);
                self.move_handle(h, t, snap, intents);
            }
            Some(Drag::Playhead) if self.moved && self.playing(snap) => {
                let (a, b) = self.trims();
                let t = self.t_of(x).clamp(a, (b - MIN_LEN).max(a));
                intents.push(Intent::Seek(self.id, t));
                if !self.sounding {
                    intents.push(Intent::LiveSpeedRamp(self.id, self.draft.speed, 5));
                    self.sounding = true;
                }
                self.scrub_at = Some(Instant::now());
            }
            Some(Drag::Cursor) if self.moved => {
                let t = self.t_of(x);
                self.cursor = Some(t);
                // Paused: the playhead goes with it, so Play carries on from there.
                if self.paused(snap) {
                    let (a, b) = self.trims();
                    intents.push(Intent::Seek(self.id, t.clamp(a, (b - MIN_LEN).max(a))));
                }
            }
            Some(Drag::Pan { x: x0, start }) => {
                self.start = start - (x - x0) as f64 / self.width() as f64 * self.span;
                self.clamp_view();
            }
            _ => {}
        }
    }

    pub fn wave_up(&mut self, x: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        // A click that did not drag places the cursor; paused, it moves the playhead
        // there too, so Play carries on from it.
        if !self.moved && matches!(self.drag, Some(Drag::Pan { .. })) {
            let t = self.t_of(x);
            self.cursor = Some(t);
            if self.paused(snap) {
                let (a, b) = self.trims();
                intents.push(Intent::Seek(self.id, t.clamp(a, (b - MIN_LEN).max(a))));
            }
        }
        if matches!(self.drag, Some(Drag::Playhead)) && self.playing(snap) {
            intents.extend(self.playhead_release());
        }
        self.sounding = false;
        self.scrub_at = None;
        self.drag = None;
    }

    /// Letting go of the playhead: it carries on as before it was held (playing, or
    /// paused if it was).
    fn playhead_release(&mut self) -> Option<Intent> {
        let resume = std::mem::take(&mut self.resume);
        if resume && !self.sounding {
            Some(Intent::LiveSpeedRamp(self.id, self.draft.speed, 5))
        } else if !resume && self.sounding {
            Some(Intent::LiveSpeedRamp(self.id, 0.0, 5))
        } else {
            None
        }
    }

    /// Stops the cart, logging why (B-111: a pinch was seen to stop playback, and the
    /// log could not say what did).
    fn kill(&self, why: &str, intents: &mut Vec<Intent>) {
        bubble_core::log::info(&format!("Tile setup stopped the cart: {why}"));
        intents.push(Intent::KillCart(self.id));
    }

    /// What touches asked for, for the window to send.
    pub fn take_queued(&mut self) -> Vec<Intent> {
        std::mem::take(&mut self.queued)
    }

    /// A double-click plays from there.
    pub fn wave_double(&mut self, x: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let t = self.t_of(x);
        self.cursor = Some(t);
        self.play_from(t, snap, intents);
    }

    /// Scrolling moves through time; with ⌘ (Ctrl on Windows) it zooms.
    pub fn wave_scroll(&mut self, dx: f32, dy: f32, zoom: bool, shift: bool) {
        if self.dur <= 0.0 {
            return;
        }
        if zoom {
            let anchor = self.anchor();
            self.zoom((dy as f64 * 0.01).exp(), anchor);
            return;
        }
        let d = if shift || dx.abs() > dy.abs() { dx } else { dy };
        self.start -= d as f64 / self.width() as f64 * self.span;
        self.clamp_view();
    }

    /// Trackpad pinch (macOS): `delta` above 0 zooms in.
    pub fn pinch(&mut self, delta: f64) {
        let anchor = self.anchor();
        self.zoom(1.0 + delta, anchor);
    }

    /// Touch screens: two fingers pinch to zoom. Returns true while pinching, so the
    /// first finger's drag is ignored.
    pub fn touch(&mut self, id: u64, x: f64, y: f64, down: bool) -> bool {
        self.touches.retain(|t| t.0 != id);
        if down {
            self.touches.push((id, x, y));
        }
        if self.touches.len() == 2 {
            let (a, b) = (self.touches[0], self.touches[1]);
            let d = ((a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt().max(1.0);
            if let Some(prev) = self.pinch {
                let anchor = self.start + self.span / 2.0;
                self.zoom(d / prev, anchor);
            }
            self.pinch = Some(d);
            // The first finger had taken the playhead, which holds the sound: the pinch
            // lets it go, or playback stayed held (it looked stopped).
            if matches!(self.drag, Some(Drag::Playhead)) {
                let release = self.playhead_release();
                self.queued.extend(release);
                self.sounding = false;
                self.scrub_at = None;
            }
            self.drag = None;
            true
        } else {
            self.pinch = None;
            false
        }
    }

    /// While a handle is dragged into either edge, the waveform scrolls that way.
    pub fn auto_scroll(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) -> bool {
        // A scrubbed playhead held still goes quiet again.
        if matches!(self.drag, Some(Drag::Playhead))
            && self.sounding
            && self
                .scrub_at
                .is_some_and(|t| t.elapsed() > Duration::from_millis(120))
        {
            intents.push(Intent::LiveSpeedRamp(self.id, 0.0, 5));
            self.sounding = false;
        }
        let (Some(Drag::Handle(h)), Some(x)) = (self.drag, self.pointer) else {
            return false;
        };
        let w = self.width();
        let push = if x < EDGE {
            -((EDGE - x) / EDGE).min(1.5)
        } else if x > w - EDGE {
            ((x - (w - EDGE)) / EDGE).min(1.5)
        } else {
            return false;
        };
        let before = self.start;
        self.start += push as f64 * self.span * 0.02;
        self.clamp_view();
        if self.start != before {
            let t = self.t_of(x.clamp(0.0, w));
            self.move_handle(h, t, snap, intents);
        }
        true
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    // ---- editing ----

    pub fn gain(&mut self, v: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let db = if v.abs() < 0.25 {
            0.0
        } else {
            (v * 10.0).round() / 10.0
        };
        self.draft.gain_db = db;
        if self.playing(snap) && !self.paused(snap) {
            intents.push(Intent::LiveGain(self.id, db, self.draft.muted));
        }
    }

    pub fn pan(&mut self, v: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.draft.pan = if v.abs() < 0.02 {
            0.0
        } else {
            (v * 100.0).round() / 100.0
        };
        // Heard at once while it plays, as gain is (saved with the cart on OK).
        if self.playing(snap) {
            intents.push(Intent::LivePan(self.id, self.draft.pan));
        }
    }

    pub fn speed(&mut self, v: f32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let v = if (v - 1.0).abs() < 0.02 {
            1.0
        } else {
            (v * 200.0).round() / 200.0
        };
        self.draft.speed = v;
        if self.playing(snap) && !self.paused(snap) {
            intents.push(Intent::LiveSpeedRamp(self.id, v, 40));
        }
    }

    pub fn reset(&mut self, what: &str, snap: &Snapshot, intents: &mut Vec<Intent>) {
        match what {
            "gain" => self.gain(0.0, snap, intents),
            "pan" => self.pan(0.0, snap, intents),
            _ => self.speed(1.0, snap, intents),
        }
        self.push = true;
    }

    pub fn toggle(&mut self, what: &str, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let playing = self.playing(snap);
        match what {
            // With Sections on, Main loops and the cart's Loop is not used.
            "loop" if self.sections().is_some() => {}
            "loop" => {
                self.draft.looping = !self.draft.looping;
                if playing {
                    intents.push(Intent::LiveLoop(self.id, self.draft.looping));
                }
            }
            "mute" => {
                self.draft.muted = !self.draft.muted;
                if playing && !self.paused(snap) {
                    intents.push(Intent::LiveGain(
                        self.id,
                        self.draft.gain_db,
                        self.draft.muted,
                    ));
                }
            }
            "next" => {
                self.draft.play_next = match self.draft.play_next {
                    Some(_) => None,
                    None => Some("next_cell".to_string()),
                }
            }
            // Stop Page and Stop All: one or the other, or neither (stop nothing).
            // On Play: Page stop, All stop, or neither (the active one pressed again).
            "stop-none" => self.draft.on_play.stop = StopScope::None,
            "stop-page" => self.draft.on_play.stop = StopScope::Page,
            "stop-all" => self.draft.on_play.stop = StopScope::All,
            _ => self.draft.hold_to_play = !self.draft.hold_to_play,
        }
    }

    pub fn set_colour(&mut self, rgb: Option<[u8; 3]>) {
        self.draft.color = rgb
            .filter(|c| *c != model::DEFAULT_CART_COLOR)
            .map(model::hex);
    }

    pub fn current_rgb(&self) -> [u8; 3] {
        model::parse_rgb(self.draft.color.as_deref()).unwrap_or(model::DEFAULT_CART_COLOR)
    }

    pub fn nudge(&mut self, which: &str, d: f64, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let (a, b) = self.trims();
        let h = if which == "in" {
            Handle::In
        } else {
            Handle::Out
        };
        let t = if h == Handle::In { a + d } else { b + d };
        self.move_handle(h, t, snap, intents);
    }

    /// In or Out typed or pasted: moves that handle there, kept inside the file and on
    /// its side of the other. False when the text is not a time.
    pub fn trim_typed(
        &mut self,
        which: &str,
        text: &str,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) -> bool {
        let Some(t) = parse_time(text) else {
            return false;
        };
        let h = if which == "in" {
            Handle::In
        } else {
            Handle::Out
        };
        self.move_handle(h, t.clamp(0.0, self.dur), snap, intents);
        true
    }

    /// Where Set, I and O put a handle: the playhead while playing, else the cursor.
    fn here(&self, snap: &Snapshot) -> Option<f64> {
        self.playhead(snap).or(self.cursor)
    }

    fn playhead(&self, snap: &Snapshot) -> Option<f64> {
        let rt = snap.runtime.get(&self.id)?;
        if !matches!(rt.state, Cs::Playing | Cs::Stopping) {
            return None;
        }
        // The cart playing in sections: within the section it is in.
        let (a, b) = match Part::of(rt.section) {
            Some(p) => self.trims_of_part(&self.draft, p),
            None => self.trims(),
        };
        Some(a + rt.progress as f64 * (b - a))
    }

    fn play_from(&mut self, t: f64, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let (a, b) = self.trims();
        let t = t.clamp(a, (b - MIN_LEN).max(a));
        if self.playing(snap) {
            intents.push(Intent::Seek(self.id, t));
            if self.paused(snap) {
                intents.push(Intent::LiveSpeedRamp(self.id, self.draft.speed, 5));
            }
        } else {
            intents.push(Intent::PreviewAt(self.audition(), t));
        }
    }

    fn play_pause(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if self.playing(snap) && !self.paused(snap) {
            intents.push(Intent::LiveSpeedRamp(self.id, 0.0, 5));
        } else if self.playing(snap) {
            intents.push(Intent::LiveSpeedRamp(self.id, self.draft.speed, 5));
        } else if let Some(t) = self.cursor {
            self.play_from(t, snap, intents);
        } else {
            intents.push(Intent::Preview(self.audition()));
        }
    }

    /// Buttons and keys. Returns what the app does next for the ones it handles itself
    /// (Learn, Replace…, OK…) as `false`.
    pub fn action(&mut self, what: &str, snap: &Snapshot, intents: &mut Vec<Intent>) -> bool {
        match what {
            "top-and-tail" => {
                if let Some((a, b)) = self.overview.as_ref().and_then(|o| o.audio_bounds()) {
                    self.set_trims(a, b, snap, intents);
                }
            }
            "zoom-fit" => self.zoom_fit(),
            "stop" => self.kill("its Stop button", intents),
            // Back to In: playing carries on from In (paused stays paused there);
            // stopped, the next Play starts at In.
            "to-in" => {
                let (a, _) = self.trims();
                if self.playing(snap) {
                    intents.push(Intent::Seek(self.id, a));
                }
                self.cursor = None;
                if a < self.start || a > self.start + self.span {
                    self.start = a - self.span * 0.1;
                    self.clamp_view();
                }
            }
            "in-clear" => {
                let (_, b) = self.trims();
                self.set_trims(0.0, b, snap, intents);
                self.last = Handle::In;
            }
            "out-clear" => {
                let (a, _) = self.trims();
                self.set_trims(a, self.dur, snap, intents);
                self.last = Handle::Out;
            }
            // The transport's loop: the audition's own, whatever the cart's Loop says
            // (that is Playback's Loop button), with Sections on or off.
            "loop" => {
                self.audition_loop = !self.audition_loop;
                if self.playing(snap) && self.playing_part(snap).is_none() {
                    intents.push(Intent::LiveLoop(self.id, self.audition_loop));
                }
            }
            "sections" => {
                // A different set of points from here on: the audition stops.
                if self.playing(snap) && self.playing_part(snap).is_none() {
                    self.kill("Sections switched", intents);
                }
                self.toggle_sections();
            }
            "part-intro" | "part-main" | "part-outro" => {
                let p = match what {
                    "part-intro" => Part::Intro,
                    "part-main" => Part::Main,
                    _ => Part::Outro,
                };
                if p != self.part && self.playing(snap) && self.playing_part(snap).is_none() {
                    self.kill("another section chosen", intents);
                }
                self.choose_part(p);
            }
            "switch-intro" => self.switch_part(Part::Intro),
            "switch-outro" => self.switch_part(Part::Outro),
            "outro-this" | "outro-new" | "outro-end" | "outro-instant" => {
                if let Some(s) = self.draft.sections.as_mut() {
                    match what {
                        "outro-this" => s.outro_trigger = false,
                        "outro-new" => s.outro_trigger = true,
                        "outro-end" => s.outro_starts = OutroStart::EndOfMain,
                        _ => s.outro_starts = OutroStart::Instantly,
                    }
                }
            }
            "play" | "space" => self.play_pause(snap, intents),
            "in-set" | "i" => {
                if let Some(t) = self.here(snap) {
                    self.move_handle(Handle::In, t, snap, intents);
                }
            }
            "out-set" | "o" => {
                if let Some(t) = self.here(snap) {
                    self.move_handle(Handle::Out, t, snap, intents);
                }
            }
            // The last 3 s before Out: with Loop on, it carries round into In.
            "p" => {
                let (a, b) = self.trims();
                self.play_from((b - 3.0).max(a), snap, intents);
            }
            "zoom-in" => {
                let anchor = self.anchor();
                self.zoom(1.5, anchor);
            }
            "zoom-out" => {
                let anchor = self.anchor();
                self.zoom(1.0 / 1.5, anchor);
            }
            _ => return false,
        }
        true
    }

    pub fn key(&mut self, name: &str, shift: bool, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let step = if shift { 0.1 } else { 0.01 };
        match name {
            "left" | "right" => {
                let d = if name == "left" { -step } else { step };
                let which = if self.last == Handle::In { "in" } else { "out" };
                self.nudge(which, d, snap, intents);
            }
            other => {
                self.action(other, snap, intents);
            }
        }
    }

    // ---- the pop-up buttons ----

    /// The choices for a pop-up button, as native menu rows.
    pub fn choices(&mut self, field: &str, core: &Core, snap: &Snapshot) -> Vec<PopupRow> {
        let c = &self.draft;
        let mut rows: Vec<(Pick, String, bool)> = Vec::new();
        match field {
            "output" => {
                let cur = bubble_project::output_index(&c.output).unwrap_or(0);
                for (i, l) in core.output_labels(&c.output).into_iter().enumerate() {
                    rows.push((Pick::Output(i), l, i == cur));
                }
            }
            "fade-in" => {
                let cur = c.fade_in.map(|f| f.ms).filter(|ms| *ms > 0);
                for ms in model::FADE_PRESETS_MS {
                    let v = (ms > 0).then_some(ms);
                    rows.push((Pick::FadeIn(v), model::fade_text(ms), v == cur));
                }
            }
            "fade-out" => {
                let (labels, values, cur) =
                    model::fade_choices(c, snap.project.settings.default_fade_out_ms);
                for (i, (l, v)) in labels.into_iter().zip(values).enumerate() {
                    rows.push((Pick::FadeOut(v), l, i == cur));
                }
            }
            "retrigger" => {
                // Default follows Session Settings; the others are this cart's own.
                let default = snap.project.settings.default_retrigger;
                rows.push((
                    Pick::Retrigger(None),
                    format!("Default ({})", retrigger_text(default)),
                    c.retrigger.is_none(),
                ));
                for r in [
                    Retrigger::Restart,
                    Retrigger::ToggleStop,
                    Retrigger::Overlap,
                    Retrigger::Ignore,
                ] {
                    rows.push((
                        Pick::Retrigger(Some(r)),
                        retrigger_text(r).to_string(),
                        c.retrigger == Some(r),
                    ));
                }
            }
            _ => {
                rows.push((Pick::Group(None), model::no_group(), c.group.is_none()));
                for (i, g) in snap.project.groups.iter().enumerate() {
                    rows.push((
                        Pick::Group(Some(g.id)),
                        g.display_name(i),
                        c.group == Some(g.id),
                    ));
                }
            }
        }
        self.popup = rows.iter().map(|r| r.0.clone()).collect();
        rows.into_iter()
            .enumerate()
            .map(|(i, (pick, text, on))| PopupRow {
                id: i as i32,
                text: text.into(),
                // A letter not set up here is never chosen (owner, 2026-12-19); the
                // tile's own stays shown, ticked.
                enabled: on || !matches!(pick, Pick::Output(o) if !core.output_set_up(o)),
                checked: on,
            })
            .collect()
    }

    pub fn chosen(&mut self, id: i32, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some(p) = usize::try_from(id)
            .ok()
            .and_then(|i| self.popup.get(i).cloned())
        else {
            return;
        };
        // A new output stops the audition at once (as Apply does for an output that
        // changes): the next play is on the new output, as the meter now shows.
        if let Pick::Output(i) = p
            && self.draft.output != bubble_project::output_letter(i)
            && self.playing(snap)
        {
            self.kill("its output changed", intents);
        }
        let playing = self.playing(snap);
        let c = &mut self.draft;
        match p {
            Pick::Output(i) => c.output = bubble_project::output_letter(i),
            Pick::FadeIn(v) => {
                let curve = c.fade_in.map(|f| f.curve).unwrap_or_default();
                c.fade_in = v.map(|ms| FadeSpec {
                    curve,
                    ..FadeSpec::ms(ms)
                });
            }
            Pick::FadeOut(v) => {
                let curve = c.fade_out.map(|f| f.curve).unwrap_or_default();
                c.fade_out = v.map(|ms| FadeSpec {
                    curve,
                    ..FadeSpec::ms(ms)
                });
            }
            Pick::Retrigger(r) => c.retrigger = r,
            Pick::Group(g) => c.group = g,
        }
        // A fade picked while the preview plays is heard now, as Loop and the trims are.
        if playing && matches!(p, Pick::FadeIn(_) | Pick::FadeOut(_)) {
            intents.push(Intent::LiveFades(self.id, self.draft.fade_in, self.draft.fade_out));
        }
    }

    // ---- showing it ----

    /// The cart in the session changed underneath (its audio replaced or relinked):
    /// the draft follows its file, trims and label (unless the label was edited here).
    fn follow(&mut self, cart: &Cart) {
        if cart.asset != self.base.asset {
            self.draft.asset = cart.asset;
            self.draft.trim = cart.trim;
            self.base.asset = cart.asset;
            self.base.trim = cart.trim;
            if self.draft.label == self.base.label && self.draft.label != cart.label {
                self.draft.label = cart.label.clone();
                self.push = true;
            }
            self.base.label = cart.label.clone();
            self.overview = None;
            self.dur = 0.0;
            self.cursor = None;
        }
        // Sections found in a new file arrive once it has loaded.
        if cart.sections != self.base.sections && self.draft.sections == self.base.sections {
            self.draft.sections = cart.sections;
            self.base.sections = cart.sections;
            self.part = Part::Main;
        }
        // Bindings live in the session, not the cart: nothing else to follow.
    }

    /// The file was converted to WAV at another sample rate meanwhile: the points here are
    /// counted anew, as those of the session were.
    fn follow_file(&mut self, now: Option<&AssetRef>, core: &Core) {
        if self.file.as_ref() == now {
            return;
        }
        if let (Some(file), Some(now)) = (&self.file, now)
            && file.id == now.id
        {
            for (from, to) in core.lock().rates_since(file, now) {
                rescale_points(&mut self.draft, from, to);
                rescale_points(&mut self.base, from, to);
                if self.dur > 0.0 {
                    self.rate = to as f64;
                    self.frames = (self.dur * self.rate).round() as u64;
                }
            }
        }
        self.file = now.cloned();
    }

    pub fn show(&mut self, core: &mut Core, snap: &Snapshot) {
        let Some(cart) = snap.project.cart(self.id).cloned() else {
            return;
        };
        self.follow_file(cart.asset.and_then(|a| snap.project.asset(a)), core);
        self.follow(&cart);
        let win = self.win.clone_strong();

        // The file: its length, and its overview once read.
        let mut message = String::new();
        let mut details = String::new();
        if let Some(a) = self.draft.asset {
            let mut ctl = core.lock();
            // The whole file in memory while it is edited here.
            ctl.edit_in_memory(Some(a));
            match ctl.asset_state(a) {
                Some(AssetState::Ready { source, .. }) => {
                    let (frames, rate, ch) = (source.frames, source.sample_rate, source.channels);
                    if self.dur <= 0.0 {
                        self.frames = frames;
                        self.rate = rate.max(1) as f64;
                        self.channels = ch;
                        self.dur = frames as f64 / self.rate;
                        self.zoom_fit();
                    } else if self.rate == rate as f64 && self.frames != frames {
                        // Converted: its length to the frame.
                        self.frames = frames;
                        self.dur = frames as f64 / self.rate;
                        self.clamp_view();
                    }
                    if self.overview.is_none() {
                        self.overview = ctl.asset_overview(a);
                    }
                }
                _ => {
                    message = snap
                        .asset_info
                        .get(&a)
                        .cloned()
                        .unwrap_or_else(|| "Loading the audio file…".into());
                }
            }
            // The file's format and length; its name is in the Label and title.
            if self.dur > 0.0 {
                details = format!(
                    "{} kHz · {} ch · {}",
                    self.rate / 1000.0,
                    self.channels,
                    length_text(self.dur)
                );
            }
        } else {
            message = "No audio file assigned.".into();
        }
        let has_audio = self.dur > 0.0;
        // While playing, the view turns the page to keep the playhead in sight.
        // Not while paused: the view is then the user's to scroll.
        if let Some(t) = self.playhead(snap).filter(|_| !self.paused(snap))
            && self.drag.is_none()
            && (t < self.start || t > self.start + self.span)
        {
            self.start = t - self.span * 0.05;
            self.clamp_view();
        }

        // The waveform for the part on screen.
        let (w, h) = (win.get_wave_width(), win.get_wave_height());
        let ov = self.overview.clone();
        let sig = (
            self.start.to_bits(),
            self.span.to_bits(),
            w.to_bits(),
            h.to_bits(),
            ov.as_ref().map_or(0, |o| Arc::as_ptr(o) as usize),
            win.window().scale_factor().to_bits(),
        );
        if has_audio && sig != self.wave_sig {
            self.wave_sig = sig;
            let scale = win.window().scale_factor();
            let began = Instant::now();
            win.set_wave_image(self.wave_image(ov.as_deref(), w, h, scale));
            // Measuring Cart Setup's opening (Go 2 ~0.4 s): what the waveform costs.
            if !self.wave_timed {
                self.wave_timed = true;
                bubble_core::log::info(&format!(
                    "Cart Setup opening: waveform image {} ms ({}×{} px)",
                    began.elapsed().as_millis(),
                    (w * scale).floor(),
                    (h * scale).floor()
                ));
            }
        }
        let (a, b) = self.trims();
        let (in_x, out_x) = (self.x_of(a), self.x_of(b));
        let mut fade = String::new();
        // Every fade is the S-curve (D-69), drawn as that curve, level by height, over the
        // part of the file between `t0` and `t1` (seconds) where it is heard. `level`
        // gives the fade's level at a time: a fade longer than the cart is drawn
        // starting part way, as it plays, not squeezed in whole. A step about every
        // 3 points (at least 24), so the curve leaves the top smoothly (B-104). Silence
        // and full level sit just inside the box's edges, and a line at the box's left
        // or right edge is drawn just inside it, so the fade meets the In and Out lines
        // there (B-116).
        let inset = fade_inset(win.window().scale_factor());
        let curve = |t0: f64, t1: f64, level: &dyn Fn(f64) -> f32| {
            let mut p = String::new();
            let n = (((self.x_of(t1) - self.x_of(t0)).abs() / 3.0) as usize).clamp(24, 400);
            for k in 0..=n {
                let t = t0 + (t1 - t0) * k as f64 / n as f64;
                let (x, y) = (edge_x(self.x_of(t), w, inset), fade_y(level(t), h, inset));
                p += &format!("{}{x:.1} {y:.1}", if k == 0 { "M" } else { "L" });
            }
            p
        };
        // The engine times a fade at the cart's own speed: at 2x a 1 s fade covers 2 s
        // of the file.
        let speed = self.draft.speed.clamp(0.05, bubble_engine::mixer::MAX_SPEED) as f64;
        if has_audio {
            // Where the cart really fades: in where it starts, out into where it ends.
            // In sections that is the start of the Intro (or Main) and the end of the
            // Outro; with no Outro, Main loops and never fades out by itself. Not the
            // edges of the section being edited (B-068).
            let secs = |t: Trim| (t.in_frames as f64 / self.rate, (t.out_frames as f64 / self.rate).min(self.dur));
            // `last`: where the cart's audio ends, which a long fade-in can run up to
            // (on into Main past a short Intro).
            let (start, end, last) = match self.sections() {
                Some(sec) => (
                    Some(secs(sec.intro_on().unwrap_or(sec.main))),
                    sec.outro_on().map(secs),
                    secs(sec.outro_on().unwrap_or(sec.main)).1,
                ),
                None => (Some((a, b)), (!self.draft.looping).then_some((a, b)), b),
            };
            // The fade-in runs on from where the cart starts, into Main if the Intro is
            // shorter, up to where the cart ends.
            if let (Some(f), Some((s0, _))) = (self.draft.fade_in.filter(|f| f.ms > 0), start) {
                let span = f.ms as f64 / 1000.0 * speed;
                let e = (s0 + span).min(last);
                if e > s0 {
                    fade += &curve(s0, e, &|t| log_fade(((t - s0) / span) as f32));
                }
            }
            let fo = self
                .draft
                .fade_out
                .map_or(snap.project.settings.default_fade_out_ms, |f| f.ms);
            // A cart fades out into its own end as when it is stopped (not a loop).
            if let (true, Some((e0, e1))) = (fo > 0, end) {
                let span = fo as f64 / 1000.0 * speed;
                let s = (e1 - span).max(e0);
                if e1 > s {
                    fade += &curve(s, e1, &|t| log_fade(((e1 - t) / span) as f32));
                }
            }
        }
        win.set_fade_path(fade.into());
        // Sections: each in its colour (hatched while switched off); the darker
        // shade goes outside all of them.
        let mut regions = Vec::new();
        let (mut shade_a, mut shade_b) = (in_x, out_x);
        if has_audio && let Some(sec) = self.sections() {
            let parts = [
                (Part::Intro, sec.intro.map(|x| (x.trim(), x.on))),
                (Part::Main, Some((sec.main, true))),
                (Part::Outro, sec.outro.map(|x| (x.trim(), x.on))),
            ];
            (shade_a, shade_b) = (f32::MAX, f32::MIN);
            for (p, t) in parts {
                // An Intro or Outro switched off is not drawn: off is as if not there.
                let Some((t, on)) = t.filter(|(_, on)| *on) else {
                    continue;
                };
                let a = t.in_frames as f64 / self.rate;
                let b = (t.out_frames as f64 / self.rate).min(self.dur);
                let (x0, x1) = (self.x_of(a), self.x_of(b));
                (shade_a, shade_b) = (shade_a.min(x0), shade_b.max(x1));
                let (x0, x1) = (x0.max(-2.0), x1.min(w + 2.0));
                if x1 <= x0 {
                    continue;
                }
                let rw = x1 - x0;
                let mut hatch = String::new();
                if !on {
                    let mut x = -h;
                    while x < rw {
                        hatch += &format!("M{x:.1} {h:.1}L{:.1} 0", x + h);
                        x += 7.0;
                    }
                }
                let [r, g, b] = PART_RGB[p.index() as usize];
                regions.push(WaveRegion {
                    x: x0,
                    w: rw,
                    colour: Color::from_rgb_u8(r, g, b),
                    on,
                    selected: p == self.part,
                    hatch: hatch.into(),
                });
            }
        }
        // The section being edited is drawn last, over the others (which may span the same
        // audio: an Intro or Outro starts as the whole file).
        regions.sort_by_key(|r| r.selected);
        // Only when they change: a new model makes Slint destroy and recreate every
        // region (and every ruler mark below) on each update, 30 times a second while
        // playing.
        if regions != self.regions_last {
            self.regions_last = regions.clone();
            win.set_regions(ModelRc::new(VecModel::from(regions)));
        }
        win.set_shade_in_x(if has_audio { shade_a } else { -100.0 });
        win.set_shade_out_x(if has_audio { shade_b } else { -100.0 });
        // Drawn where the fades meet them (the same `edge_x`).
        win.set_in_x(if has_audio { edge_x(in_x, w, inset) } else { -100.0 });
        win.set_out_x(if has_audio { edge_x(out_x, w, inset) } else { -100.0 });
        win.set_in_tab(has_audio && in_x < 0.0);
        win.set_out_tab(has_audio && out_x > w);
        win.set_in_time(fmt_time(a).into());
        win.set_out_time(fmt_time(b).into());
        win.set_in_chars(model::chars(&fmt_time(a)));
        win.set_out_chars(model::chars(&fmt_time(b)));
        // While it plays, the playhead stands for the cursor.
        let playhead = self.playhead(snap);
        win.set_cursor_x(match (self.cursor, playhead) {
            (Some(t), None) => self.x_of(t),
            _ => -100.0,
        });
        win.set_playhead_x(playhead.map_or(-100.0, |t| self.x_of(t)));
        let ruler = if has_audio { self.ruler(w) } else { Vec::new() };
        if ruler != self.ruler_last {
            self.ruler_last = ruler.clone();
            win.set_ruler(ModelRc::new(VecModel::from(ruler)));
        }

        // Transport and meter.
        let playing = playhead.is_some();
        // Where it is in the file: the playhead while playing, otherwise the cursor or
        // the In point. What is left runs from there to Out (at the cart's speed).
        let pos = playhead.or(self.cursor).unwrap_or(a);
        let rem = (b - pos.max(a)).max(0.0) / self.draft.speed.max(0.01) as f64;
        win.set_elapsed(model::chars(&fmt_lcd(pos)));
        win.set_remaining(model::chars(&fmt_lcd(rem)));
        // For Copy (it pastes into In or Out).
        win.set_elapsed_text(fmt_lcd(pos).into());
        win.set_remaining_text(fmt_lcd(rem).into());
        win.set_running(playing && !self.paused(snap));
        let dt = self.last_meter.elapsed().as_secs_f32();
        self.last_meter = Instant::now();
        // As many bars as the cart's output has channels: what plays out, so a mono
        // file on a stereo output shows its pan.
        let bars = match core.lock().output_channels(&self.draft.output) {
            1 => 1,
            6 => 6,
            _ => 2,
        };
        if self.meter.row_count() != bars {
            // A new output starts from nothing: no level carried over from the old one.
            if self.meter.row_count() != 0 {
                self.ppm = Ppm::default();
                self.meter_quiet_until = Instant::now() + Duration::from_millis(150);
            }
            self.meter.set_vec(vec![MeterBar::default(); bars]);
            win.set_meter(ModelRc::from(self.meter.clone()));
        }
        let peaks = core.take_peaks().get(&self.id).copied().unwrap_or_default();
        let quiet = Instant::now() < self.meter_quiet_until;
        self.ppm.update(if quiet { Default::default() } else { peaks }, dt);
        let (lv, hd) = (self.ppm.level(), self.ppm.hold());
        let colour = |db: f32| match zone(db) {
            2 => Color::from_rgb_u8(0xE5, 0x39, 0x35),
            1 => Color::from_rgb_u8(0xFB, 0x8C, 0x00),
            _ => Color::from_rgb_u8(0x43, 0xA0, 0x47),
        };
        let meter = &self.meter;
        for i in 0..bars {
            let bar = MeterBar {
                level: scale_pos(lv[i]),
                hold: scale_pos(hd[i]),
                hold_colour: colour(hd[i]),
            };
            if meter.row_data(i).as_ref() != Some(&bar) {
                meter.set_row_data(i, bar);
            }
        }

        // The settings.
        let c = &self.draft;
        let default_out = snap.project.settings.default_fade_out_ms;
        let outputs = core.output_labels(&c.output);
        let out_i = bubble_project::output_index(&c.output).unwrap_or(0);
        let (fades, _, fo_i) = model::fade_choices(c, default_out);
        let group = c
            .group
            .and_then(|g| snap.project.groups.iter().position(|x| x.id == g))
            .map_or(model::no_group(), |i| {
                snap.project.groups[i].display_name(i)
            });
        let keys: Vec<String> = snap
            .project
            .bindings
            .iter()
            .filter(|b| b.targets.contains(&self.id) && b.action != Action::Outro)
            .filter(|b| matches!(b.source, BindingSource::Key { .. }))
            .map(|b| describe(&b.source))
            .collect();
        let outro_keys: Vec<String> = snap
            .project
            .bindings
            .iter()
            .filter(|b| b.targets.contains(&self.id) && b.action == Action::Outro)
            .map(|b| describe(&b.source))
            .collect();
        let learn = snap.learning.filter(|l| l.cart == self.id);
        let midi: Vec<String> = snap
            .project
            .bindings
            .iter()
            .filter(|b| b.targets.contains(&self.id) && b.action != Action::Outro)
            .filter(|b| matches!(b.source, BindingSource::Midi { .. }))
            .map(|b| describe(&b.source))
            .collect();
        let rgb = self.current_rgb();
        let swatch = model::SETUP_SWATCHES
            .iter()
            .position(|s| *s == rgb)
            .map_or(-1, |i| i as i32);
        let name = model::piped(&bubble_control::display_label(c, &snap.project));
        let button = snap
            .project
            .cart_position(c.id)
            .map_or(0, |(p, r, col)| snap.project.cell_number(p, r, col));
        // The chips: "Intro · 0:19", "Main ∞ · 0:25", "Outro · 0:14".
        let sec = self.sections().copied();
        let span = |p: Part| {
            let (a, b) = self.trims_of_part(c, p);
            let t = (b - a).max(0.0).round() as u64;
            format!("{}:{:02}", t / 60, t % 60)
        };
        // 0 none, 1 switched off, 2 on.
        let state = |x: Option<Section>| x.map_or(0, |x| if x.on { 2 } else { 1 });
        let sec_on = sec.is_some();
        let [pr, pg, pb] = PART_RGB[self.part.index() as usize];
        let info = SetupInfo {
            sections: sec_on,
            part: self.part.index(),
            part_colour: if sec_on {
                Color::from_rgb_u8(pr, pg, pb)
            } else {
                Color::from_argb_u8(0, 0, 0, 0)
            },
            // "Trim in" / "Main in" (sentence case, the spec's band labels; Title Case on
            // a Mac).
            in_title: {
                let part = if sec_on { title_case(self.part.name()) } else { "Trim".into() };
                format!("{part} {}", if cfg!(target_os = "macos") { "In" } else { "in" })
            }
            .into(),
            out_title: {
                let part = if sec_on { title_case(self.part.name()) } else { "Trim".into() };
                format!("{part} {}", if cfg!(target_os = "macos") { "Out" } else { "out" })
            }
            .into(),
            intro: state(sec.and_then(|s| s.intro)),
            outro: state(sec.and_then(|s| s.outro)),
            intro_text: format!("Intro · {}", span(Part::Intro)).into(),
            main_text: format!("Main · {}", span(Part::Main)).into(),
            outro_text: format!("Outro · {}", span(Part::Outro)).into(),
            outro_own: sec.is_some_and(|s| s.outro_trigger),
            outro_instant: sec.is_some_and(|s| s.outro_starts == OutroStart::Instantly),
            outro_key: outro_keys.join(", ").into(),
            outro_learning: learn.is_some_and(|l| l.action == Action::Outro),
            transport_loop: self.audition_loop,
            // The audio file's own name (the label is in the Label field).
            name: c
                .asset
                .and_then(|a| snap.project.asset(a))
                .map(|a| {
                    a.path
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&a.path)
                        .to_string()
                })
                .unwrap_or_else(|| format!("Button {button}"))
                .into(),
            details: details.into(),
            has_audio,
            message: message.into(),
            output: outputs.get(out_i).cloned().unwrap_or_default().into(),
            // A letter this computer has not set up (it plays on Output A).
            output_warn: !core.output_set_up(out_i),
            fade_in: model::fade_text(c.fade_in.map_or(0, |f| f.ms)).into(),
            // The field says just "Default"; its menu says how long that is.
            fade_out: if fo_i == 0 {
                "Default".into()
            } else {
                fades.get(fo_i).cloned().unwrap_or_default().into()
            },
            retrigger: c.retrigger.map_or("Default", retrigger_text).into(),
            play_next: c.play_next.is_some(),
            stop_page: c.on_play.stop == StopScope::Page,
            stop_all: c.on_play.stop == StopScope::All,
            group: group.into(),
            gain_text: gain_text(c.gain_db).into(),
            pan_text: pan_text(c.pan).into(),
            speed_text: format!("{:.0}%", c.speed * 100.0).into(),
            looping: c.looping,
            muted: c.muted,
            hold: c.hold_to_play,
            swatches: ModelRc::new(VecModel::from(
                model::SETUP_SWATCHES
                    .iter()
                    .map(|s| Color::from_rgb_u8(s[0], s[1], s[2]))
                    .collect::<Vec<_>>(),
            )),
            colour: swatch,
            hotkey: keys.join("  ").into(),
            cart_color: Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]),
            // Black on a light custom colour, white on a dark one (relative luminance
            // over 0.45), for the eyedropper drawn on it.
            cart_light: luminance(rgb) > 0.45,
            midi: midi.join(", ").into(),
            show_midi: core.midi_ports.iter().any(|p| core.prefs.midi_on(p)) || !midi.is_empty(),
            learning: learn.is_some_and(|l| l.action != Action::Outro),
            missing: c.asset.is_some_and(|a| snap.missing.contains(&a)),
        };
        if win.get_info() != info {
            win.set_info(info);
        }
        let title: SharedString = format!("{} - {name}", if cfg!(target_os = "macos") { "Tile Setup" } else { "Tile setup" }).into();
        if win.get_window_title() != title {
            win.set_window_title(title);
        }
        win.set_delay_error(self.delay_error.unwrap_or("").into());
        if std::mem::take(&mut self.push) {
            win.set_gain(c.gain_db);
            win.set_pan(c.pan);
            win.set_speed(c.speed);
            win.set_label_text(model::piped(&c.label).into());
            win.set_notes_text(c.notes.clone().into());
            win.set_delay_text(delay_text(c.play_delay_ms).into());
        }
    }

    /// The envelope of the visible part: one vertical stroke per pixel column.
    /// The waveform as an image at the screen's own resolution: one column per device
    /// pixel, filled from the lowest to the highest sample in that column's time, the
    /// top and bottom pixels partly covered by how far the peak reaches into them. As
    /// audio editors do: drawn as lines (a path) the renderer smoothed their edges
    /// differently from frame to frame and between views, so the waveform looked soft,
    /// sharp or lighter by turns. White, coloured by the accent where it is shown.
    fn wave_image(&self, ov: Option<&Overview>, w: f32, h: f32, scale: f32) -> slint::Image {
        let scale = scale.max(0.5);
        // Whole pixels that fit in the box (it is shown at exactly this size).
        let pw = (w * scale + 0.01).floor().max(1.0) as u32;
        let ph = (h * scale + 0.01).floor().max(1.0) as u32;
        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(pw, ph);
        let px = buf.make_mut_slice();
        let mid = ph as f32 / 2.0;
        let amp = ph as f32 / 2.0 * 0.94;
        let ov = ov.filter(|o| o.max.len() > 1);
        for col in 0..pw {
            let (lo, hi) = match ov {
                Some(ov) => {
                    let t0 = self.start + col as f64 / pw as f64 * self.span;
                    let t1 = self.start + (col + 1) as f64 / pw as f64 * self.span;
                    if t1 <= 0.0 || t0 >= ov.duration_s {
                        continue;
                    }
                    ov.envelope(t0.max(0.0), t1.min(ov.duration_s))
                }
                None => (0.0, 0.0),
            };
            let mut y1 = mid - hi.clamp(-1.0, 1.0) * amp;
            let mut y2 = mid - lo.clamp(-1.0, 1.0) * amp;
            // At least one pixel tall (silence is a line, as before).
            if y2 - y1 < 1.0 {
                let c = (y1 + y2) / 2.0;
                (y1, y2) = (c - 0.5, c + 0.5);
            }
            let r0 = y1.floor().max(0.0) as u32;
            let r1 = (y2.ceil() as u32).min(ph);
            for r in r0..r1 {
                let cover = (y2.min(r as f32 + 1.0) - y1.max(r as f32)).clamp(0.0, 1.0);
                let a = (cover * 255.0).round() as u8;
                if a > 0 {
                    px[(r * pw + col) as usize] = slint::Rgba8Pixel {
                        r: 255,
                        g: 255,
                        b: 255,
                        a,
                    };
                }
            }
        }
        slint::Image::from_rgba8(buf)
    }

    /// Time marks about every 110 px, at a round step.
    fn ruler(&self, w: f32) -> Vec<WaveMark> {
        let want = self.span * 110.0 / w.max(1.0) as f64;
        let steps = [
            0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0,
            600.0,
        ];
        let step = steps.iter().copied().find(|s| *s >= want).unwrap_or(600.0);
        let mut out = Vec::new();
        let mut t = (self.start.max(0.0) / step).ceil() * step;
        while t <= (self.start + self.span).min(self.dur) && out.len() < 40 {
            let m = (t / 60.0).floor();
            let sec = t - m * 60.0;
            let text = if step < 0.1 {
                format!("{}:{:05.2}", m as u32, sec)
            } else if step < 1.0 {
                format!("{}:{:04.1}", m as u32, sec)
            } else {
                format!("{}:{:02.0}", m as u32, sec.floor())
            };
            out.push(WaveMark {
                x: self.x_of(t),
                text: text.into(),
            });
            t += step;
        }
        out
    }
}

/// How far in from the wave box's edge a 2 px line's middle must be to be seen whole, in
/// logical pixels at a display scale: half the line and the box's 1 px border. Drawn on
/// the bottom edge itself, a fade's silent end was half cut off and the rest hidden under
/// the border, so where the S-curve is still flat a fade-in seemed to start to the right
/// of the In line (and a fade-out to end short of the Out line); at the file's start the
/// In line itself was half outside the box, at 100 % wholly under the border.
fn fade_inset(scale: f32) -> f32 {
    1.0 + 1.0 / scale.max(1.0)
}

/// Where an In or Out line (2 px wide, centred) and a fade's end meet it are drawn for `x`
/// in a wave area `w` wide: at the file's start or end they come in just far enough to be
/// seen whole, clear of the box's 1 px border on the left (`inset`, as `fade_inset`) and
/// of the edge on the right. Elsewhere, on screen or off, exactly at `x`.
fn edge_x(x: f32, w: f32, inset: f32) -> f32 {
    if (0.0..inset).contains(&x) {
        inset
    } else if x > w - 1.0 && x <= w {
        w - 1.0
    } else {
        x
    }
}

/// The fade line's height in the wave area for `level` (0 silent, 1 full) when the area
/// is `h` high: silence just above the bottom border, full level just under the top.
fn fade_y(level: f32, h: f32, inset: f32) -> f32 {
    let inset = inset.min(h / 2.0);
    inset + (h - 2.0 * inset) * (1.0 - level.clamp(0.0, 1.0))
}

/// The engine's fade (the S-curve, D-69) at `t` from 0 (silent) to 1 (full), for
/// drawing; as `shape` with `FadeCurve::RaisedCosine` in bubble-engine's mixer.
fn log_fade(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    0.5 - 0.5 * (t * std::f32::consts::PI).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Silence on the fade line sits wholly above the wave box's bottom border (and full
    // level wholly inside the top), so a fade-in is seen from the In line itself.
    #[test]
    fn fade_line_clear_of_the_edges() {
        let h = 200.0;
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let inset = fade_inset(scale);
            let border = 1.0 / scale;
            // The line is 2 px wide, centred on its path.
            assert!(fade_y(0.0, h, inset) + 1.0 <= h - border + 1e-4, "{scale}");
            assert!(fade_y(1.0, h, inset) - 1.0 >= -1e-4, "{scale}");
            // Rising all the way, and half way at the middle.
            assert!(fade_y(0.25, h, inset) > fade_y(0.75, h, inset));
            assert!((fade_y(0.5, h, inset) - h / 2.0).abs() < 1e-4);
        }
        // A tiny area still draws inside itself.
        assert_eq!(fade_y(0.0, 2.0, fade_inset(1.0)), 1.0);
    }

    // The In and Out lines and the fades' ends land on the same x: whole lines inside the
    // box at the file's start and end, exactly where they are anywhere else.
    #[test]
    fn edge_lines_inside_the_box() {
        let (w, inset) = (800.0, fade_inset(1.5));
        assert_eq!(edge_x(0.0, w, inset), inset);
        assert_eq!(edge_x(1.0, w, inset), inset);
        assert_eq!(edge_x(w, w, inset), w - 1.0);
        for x in [-100.0, -0.5, inset, 2.0, 123.4, w - 1.0, w + 0.5, w + 100.0] {
            assert_eq!(edge_x(x, w, inset), x);
        }
        // At 150 % the In line at the file's start covers whole pixels 1 to 3, just right of
        // the border's pixel 0.
        assert_eq!(((edge_x(0.0, w, inset) - 1.0) * 1.5).round(), 1.0);
    }

    #[test]
    fn times_typed_or_pasted() {
        assert_eq!(parse_time("12.5"), Some(12.5));
        assert_eq!(parse_time("0:12.50"), Some(12.5));
        assert_eq!(parse_time(" 01:02,25 "), Some(62.25));
        assert_eq!(parse_time("1:02:03.40"), Some(3723.4));
        assert_eq!(parse_time("−0:40.00"), Some(40.0));
        assert_eq!(parse_time("@-00:44"), Some(44.0));
        assert_eq!(parse_time("1:75"), None);
        assert_eq!(parse_time("1:61:00"), None);
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("1::2"), None);
    }

    // ---- trim arithmetic on short and degenerate files ----

    use proptest::prelude::*;

    /// Checks everything a trim must satisfy, whatever was asked for. `rate` is at least
    /// 1000 Hz here (every real audio file is), which keeps a whole frame between the
    /// shortest In–Out and the file's end.
    fn check_trim(r: &Trimmed, frames: u64, rate: f64) {
        let dur = frames as f64 / rate;
        let t = r.trim;
        assert!(t.in_frames < t.out_frames, "In must stay before Out: {t:?}");
        assert!(t.out_frames <= frames, "Out is past the end: {t:?} of {frames}");
        assert!(r.in_s >= 0.0 && r.in_s <= r.out_s && r.out_s <= dur, "{} {}", r.in_s, r.out_s);
        assert!(r.in_s.is_finite() && r.out_s.is_finite());
        if dur >= MIN_LEN {
            assert!(r.out_s - r.in_s >= MIN_LEN * 0.999, "shorter than the minimum");
        }
    }

    fn trim(in_s: f64, out_s: f64, frames: u64, rate: f64) -> Option<Trimmed> {
        trim_for(in_s, out_s, frames as f64 / rate, rate, frames)
    }

    #[test]
    fn a_file_with_no_length_has_nothing_to_trim() {
        assert!(trim(0.0, 1.0, 0, 48_000.0).is_none());
        assert!(trim(-5.0, 1e12, 0, 44_100.0).is_none());
    }

    #[test]
    fn files_shorter_than_the_smallest_trim_keep_their_whole_length() {
        // This is the file that used to panic in `clamp`: In's upper limit fell below
        // its lower one when the file was shorter than MIN_LEN.
        for frames in [1u64, 2, 3, 10, 47] {
            for (a, b) in [(0.0, 0.0), (0.0, 10.0), (5.0, 6.0), (-1.0, -0.5), (1e9, 1e9)] {
                let r = trim(a, b, frames, 48_000.0).unwrap();
                check_trim(&r, frames, 48_000.0);
                assert_eq!(r.trim.in_frames, 0, "{frames} frames, asked {a}..{b}");
                assert_eq!(r.trim.out_frames, frames, "{frames} frames, asked {a}..{b}");
            }
        }
    }

    #[test]
    fn a_file_exactly_the_smallest_trim_long_and_one_frame_over() {
        // 48 frames at 48 kHz is exactly MIN_LEN: nothing to move.
        let r = trim(0.0, 1.0, 48, 48_000.0).unwrap();
        check_trim(&r, 48, 48_000.0);
        assert_eq!((r.trim.in_frames, r.trim.out_frames), (0, 48));
        // One frame more: In can move by one frame at most, and then Out is the end.
        let r = trim(1.0, 1.0, 49, 48_000.0).unwrap();
        check_trim(&r, 49, 48_000.0);
        assert_eq!((r.trim.in_frames, r.trim.out_frames), (1, 49));
    }

    #[test]
    fn dragging_a_handle_past_either_end_or_past_the_other_handle_is_held_inside() {
        let (frames, rate) = (96_000u64, 48_000.0);
        let dur = 2.0;
        let (a, b) = (0.5, 1.5);
        for t in [-1e9, -1.0, 0.0, 0.4999, 1.5, 2.0, 2.5, 1e9] {
            for h in [Handle::In, Handle::Out] {
                let (i, o) = handle_to(h, t, a, b);
                let r = trim_for(i, o, dur, rate, frames).unwrap();
                check_trim(&r, frames, rate);
            }
        }
        // In dragged beyond Out stops a minimum length short of it; Out dragged before
        // In stops a minimum length after it.
        let r = trim_for(handle_to(Handle::In, 10.0, a, b).0, b, dur, rate, frames).unwrap();
        assert_eq!((r.trim.in_frames, r.trim.out_frames), (71_952, 72_000));
        let r = trim_for(a, handle_to(Handle::Out, -3.0, a, b).1, dur, rate, frames).unwrap();
        assert_eq!((r.trim.in_frames, r.trim.out_frames), (24_000, 24_048));
    }

    #[test]
    fn the_view_of_a_short_file_stays_inside_it() {
        // What Cart Setup does on opening: fit the whole file, then clamp the view.
        for frames in [0u64, 1, 2, 47, 48, 480, 48_000] {
            let dur = frames as f64 / 48_000.0;
            for (start, span) in [(0.0, dur), (-5.0, 100.0), (3.0, 0.0), (1e9, 1e-9)] {
                let (s, w) = view_clamped(start, span, dur);
                assert!(s >= 0.0 && w >= 0.0, "{frames}: start {s} span {w}");
                assert!(w <= dur + 1e-12, "{frames}: span {w} of {dur}");
                assert!(s + w <= dur.max(w) + 1e-12, "{frames}: start {s} span {w} of {dur}");
            }
        }
    }

    /// A time to ask for: inside the file, just outside it, or absurd.
    fn asked_time() -> impl Strategy<Value = f64> {
        prop_oneof![
            -10.0f64..20.0,
            Just(0.0),
            Just(-1e12),
            Just(1e12),
            Just(MIN_LEN),
            Just(f64::MAX),
            Just(f64::MIN),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2_000,
            // The regression file would be written to the build machine's path.
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn any_trim_asked_of_any_file_is_valid_and_stable(
            frames in prop_oneof![0u64..200, 0u64..5_000_000],
            rate in prop_oneof![Just(8_000.0f64), Just(22_050.0), Just(44_100.0),
                                Just(48_000.0), Just(96_000.0), Just(192_000.0)],
            a in asked_time(),
            b in asked_time(),
        ) {
            let got = trim(a, b, frames, rate);
            if frames == 0 {
                prop_assert!(got.is_none());
            } else {
                let r = got.unwrap();
                check_trim(&r, frames, rate);
                // Asking for what it already holds changes nothing.
                let dur = frames as f64 / rate;
                let again = trim_for(r.in_s, r.out_s, dur, rate, frames).unwrap();
                prop_assert_eq!(again.trim, r.trim);
            }
        }

        #[test]
        fn moving_either_handle_anywhere_never_panics_or_crosses(
            frames in 1u64..2_000_000,
            rate in prop_oneof![Just(44_100.0f64), Just(48_000.0)],
            fa in 0.0f64..1.0,
            fb in 0.0f64..1.0,
            t in asked_time(),
            h in prop_oneof![Just(Handle::In), Just(Handle::Out)],
        ) {
            let dur = frames as f64 / rate;
            // The current points, as `trims()` would give them: In before Out.
            let (a, b) = (fa.min(fb) * dur, fa.max(fb) * dur);
            let (i, o) = handle_to(h, t, a, b);
            let r = trim_for(i, o, dur, rate, frames).unwrap();
            check_trim(&r, frames, rate);
        }

        #[test]
        fn the_view_is_always_kept_inside_the_file(
            dur in prop_oneof![Just(0.0f64), 0.0f64..1e5],
            start in -1e7f64..1e7,
            span in -1e7f64..1e7,
        ) {
            let (s, w) = view_clamped(start, span, dur);
            prop_assert!(s >= 0.0 && s <= (dur - w).max(0.0));
            prop_assert!(w >= 0.0 && w.is_finite());
        }
    }
}
