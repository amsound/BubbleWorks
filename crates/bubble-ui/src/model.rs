//! What the window shows, built from a [`Snapshot`]: tiles, page tabs, the status
//! line, the label style and the quick-edit panel. Text comes from
//! `bubble_core::view`.

use bubble_control::{CartState as Cs, display_label};
use bubble_core::Snapshot;
use bubble_core::app::Core;
use bubble_core::alerts::{Action, Alert, Level};
use bubble_core::view::{group_label, key_and_midi_names, tile_text};
use bubble_project::{Cart, Control, Display, HAlign, Project, StopScope, VAlign};
use slint::{Color, ModelRc, SharedString, VecModel};
use uuid::Uuid;

use crate::{AlertRow, CartState, LabelStyle, PageTab, QuickEdit, Tile, TileLive};

pub const DEFAULT_CART_COLOR: [u8; 3] = [0x3A, 0x6E, 0xA5];
/// Quick edit's colours: eight, on one line (30 px, 5 px apart).
pub const SWATCHES: [[u8; 3]; 8] = [
    DEFAULT_CART_COLOR,
    [0x2E, 0x7D, 0x32],
    [0xC6, 0x28, 0x28],
    [0xEF, 0x6C, 0x00],
    [0xF9, 0xA8, 0x25],
    [0x6A, 0x1B, 0x9A],
    [0x00, 0x83, 0x8F],
    [0x54, 0x5B, 0x64],
];
/// Cart Setup's colours: seven (quick edit's first seven), as squares beside the
/// picker; any other colour in the picker, which shows as chosen for a cart in a colour
/// not here.
pub const SETUP_SWATCHES: [[u8; 3]; 7] = [
    SWATCHES[0],
    SWATCHES[1],
    SWATCHES[2],
    SWATCHES[3],
    SWATCHES[4],
    SWATCHES[5],
    SWATCHES[6],
];
/// Fade lengths offered in quick edit (ms): zero, 0.1–0.9 s, 1–5 s by 0.5 s.
pub const FADE_PRESETS_MS: [u32; 19] = [
    0, 100, 200, 300, 400, 500, 600, 700, 800, 900, 1000, 1500, 2000, 2500, 3000, 3500, 4000, 4500,
    5000,
];

pub fn parse_rgb(s: Option<&str>) -> Option<[u8; 3]> {
    let s = s?.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

pub fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

fn rgb(c: [u8; 3]) -> Color {
    Color::from_rgb_u8(c[0], c[1], c[2])
}

/// Black or white, whichever reads on `bg`.
pub fn text_color(c: [u8; 3]) -> Color {
    if black_reads_better(c) {
        Color::from_rgb_u8(0, 0, 0)
    } else {
        Color::from_rgb_u8(255, 255, 255)
    }
}

/// Whether black text reads better than white on `c`, by APCA lightness contrast (the
/// WCAG 3 draft). The WCAG 2 ratio put black on strong reds and mid teals and greens,
/// where it reads poorly (B-103); APCA gives those white and keeps black on yellow,
/// orange and light colours.
pub fn black_reads_better(c: [u8; 3]) -> bool {
    let y = |c: [u8; 3]| {
        let ch = |v: u8| (v as f64 / 255.0).powf(2.4);
        let y = 0.2126729 * ch(c[0]) + 0.7151522 * ch(c[1]) + 0.0721750 * ch(c[2]);
        // APCA's soft clamp near black.
        if y < 0.022 { y + (0.022 - y).powf(1.414) } else { y }
    };
    let bg = y(c);
    let (black, white) = (y([0, 0, 0]), y([255, 255, 255]));
    // Dark text on the colour, then light text on it (APCA's two polarities).
    let on_dark = ((bg.powf(0.56) - black.powf(0.57)) * 1.14).max(0.0);
    let on_light = ((white.powf(0.62) - bg.powf(0.65)) * 1.14).max(0.0);
    on_dark > on_light
}

/// What the interface selects: a cart, or (keyboard cursor) an empty cell.
pub struct Selection {
    pub cart: Option<Uuid>,
    pub empty: Option<(usize, u16, u16)>,
    /// The cell audio is being copied into.
    pub copying: Option<(usize, u16, u16)>,
}

/// The current page: rows, columns, the cart in each cell, and its tiles.
pub struct PageView {
    pub rows: u16,
    pub cols: u16,
    pub ids: Vec<Option<Uuid>>,
    pub tiles: Vec<Tile>,
    /// Each tile's progress and countdown, row for row with `tiles`.
    pub lives: Vec<TileLive>,
}

/// `steps`: how many steps a playing cart's progress is quantised to (as finely as it
/// is drawn); 0 when it is not drawn (the countdown only), so it never changes.
pub fn page_view(core: &Core, snap: &Snapshot, sel: &Selection, steps: u32) -> PageView {
    let Some(page) = snap.project.pages.get(snap.page) else {
        return PageView {
            rows: 1,
            cols: 1,
            ids: Vec::new(),
            tiles: Vec::new(),
            lives: Vec::new(),
        };
    };
    let mut ids = Vec::new();
    let mut tiles = Vec::new();
    let mut lives = Vec::new();
    for row in 0..page.rows {
        for col in 0..page.cols {
            let number = snap.project.cell_number(snap.page, row, col) as i32;
            let copying = sel.copying == Some((snap.page, row, col));
            let Some(cell) = page.cell(row, col) else {
                ids.push(None);
                tiles.push(Tile {
                    number,
                    selected: sel.empty == Some((snap.page, row, col)),
                    state: CartState::Empty,
                    copying,
                    ..Default::default()
                });
                lives.push(TileLive::default());
                continue;
            };
            let cart = &cell.cart;
            ids.push(Some(cart.id));
            let (mut t, live) = tile(core, snap, cart, number, sel.cart == Some(cart.id), steps);
            t.copying = copying;
            tiles.push(t);
            lives.push(live);
        }
    }
    PageView {
        rows: page.rows,
        cols: page.cols,
        ids,
        tiles,
        lives,
    }
}

/// The tile's icon row: each icon's name, drawn by tile.slint's `TileIcon` from its SVG
/// files (ui/icons/tiles, the tiles spec).
pub mod icon {
    pub const LOOP: &str = "loop";
    pub const IN: &str = "trim-in";
    pub const OUT: &str = "trim-out";
    pub const IN_OUT: &str = "trim-in-out";
    pub const STOP_ALL: &str = "stops-others";
    pub const NEXT: &str = "plays-next";
    pub const MUTE: &str = "muted";
    pub const HOLD: &str = "hold-to-play";
    pub const CHANGED: &str = "file-changed";
    pub const PAUSE: &str = "pause";
    /// Play delay: Fluent's timer.
    pub const DELAY: &str = "delay";
    /// Sections: Fluent's bulleted list.
    pub const SECTIONS: &str = "sections";
}

/// A time as one string per character, for `Clock`; one shared model per distinct
/// text, so an unchanged time is not a new model (Slint compares models by identity).
pub fn chars(text: &str) -> ModelRc<SharedString> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<String, ModelRc<SharedString>>> =
            Default::default();
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 4000 {
            c.clear();
        }
        c.entry(text.to_string())
            .or_insert_with(|| {
                ModelRc::new(VecModel::from(
                    text.chars()
                        .map(|ch| SharedString::from(ch.to_string()))
                        .collect::<Vec<_>>(),
                ))
            })
            .clone()
    })
}

/// One shared model per distinct icon row. Slint compares models by identity, so a
/// new model each refresh would make every tile look changed and redraw.
fn icon_model(icons: Vec<SharedString>) -> ModelRc<SharedString> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<Vec<SharedString>, ModelRc<SharedString>>> =
            Default::default();
    }
    CACHE.with(|c| {
        c.borrow_mut()
            .entry(icons.clone())
            .or_insert_with(|| ModelRc::new(VecModel::from(icons)))
            .clone()
    })
}

/// Progress (0 to 1) as one of `steps` steps; 0 when it is not drawn (`steps` 0).
fn progress_step(progress: f32, steps: u32) -> f32 {
    if steps == 0 {
        return 0.0;
    }
    let n = steps as f32;
    (progress.clamp(0.0, 1.0) * n).round() / n
}

fn tile(
    core: &Core,
    snap: &Snapshot,
    cart: &Cart,
    number: i32,
    selected: bool,
    steps: u32,
) -> (Tile, TileLive) {
    let rt = snap.runtime.get(&cart.id).copied().unwrap_or_default();
    let mut bg = parse_rgb(cart.color.as_deref()).unwrap_or(DEFAULT_CART_COLOR);
    if matches!(rt.state, Cs::Missing | Cs::Error | Cs::Empty) {
        bg = bg.map(|v| (v as f32 * 0.35).round() as u8);
    }
    let text = tile_text(cart, &snap.project, &rt);
    let rerouted = cart.control.is_none() && core.is_rerouted(&cart.output);
    let control = cart.control.is_some();
    // Keys on the keycap, a MIDI note in the outlined chip before it.
    let (keys, midi) = bubble_core::view::key_and_midi_names(cart, &snap.project);
    // Most important first: when the row is short, the last ones go into "+N".
    let mut icons: Vec<(&str, &str)> = Vec::new();
    let playing = matches!(rt.state, Cs::Playing | Cs::Stopping);
    // Paused in Cart Setup (held at speed 0): a pause mark, not a speed.
    let paused = playing && rt.speed < 0.005;
    if paused {
        icons.push((icon::PAUSE, "Paused"));
    }
    // With Sections on, the cart's own In, Out and Loop are not used: the sections
    // mark stands for them.
    let sections = cart.sections.is_some_and(|s| s.on);
    if !control {
        if cart.muted {
            icons.push((icon::MUTE, "Muted"));
        }
        if cart.hold_to_play {
            icons.push((icon::HOLD, "Hold to play"));
        }
        if rt.changed {
            icons.push((icon::CHANGED, "File changed"));
        }
        match bubble_core::view::trim_flags(cart, &snap.project) {
            _ if sections => icons.push((icon::SECTIONS, "Sections")),
            (true, true) => icons.push((icon::IN_OUT, "Trimmed")),
            (true, false) => icons.push((icon::IN, "In trimmed")),
            (false, true) => icons.push((icon::OUT, "Out trimmed")),
            _ => {}
        }
        if cart.looping && !sections {
            icons.push((icon::LOOP, "Loop"));
        }
        if cart.play_delay_ms > 0 {
            icons.push((icon::DELAY, "Play delay"));
        }
        if cart.on_play.stop != StopScope::None {
            icons.push((icon::STOP_ALL, "Stops others"));
        }
        if cart.play_next.is_some() {
            icons.push((icon::NEXT, "Play next"));
        }
    }
    let icon_tails: Vec<SharedString> = (0..=icons.len())
        .map(|k| {
            icons[k..]
                .iter()
                .map(|(_, n)| *n)
                .collect::<Vec<_>>()
                .join(", ")
                .into()
        })
        .collect();
    let icons: Vec<SharedString> = icons.iter().map(|(p, _)| SharedString::from(*p)).collect();
    let speed = if playing { rt.speed } else { cart.speed };
    let live = TileLive {
        time_chars: chars(if rt.state == Cs::Loading {
            ""
        } else {
            &text.time
        }),
        time: if rt.state == Cs::Loading {
            String::new()
        } else {
            text.time
        }
        .into(),
        repeating: rt.state == Cs::Playing && rt.section == bubble_control::VoiceSection::Main,
        // Quantised, so a tile is redrawn only when its bar or dial visibly moves.
        progress: progress_step(rt.progress, steps),
        // The end coming: of the cart, not of its Intro.
        ending: !rt.looping
            && rt.section != bubble_control::VoiceSection::Intro
            && rt.remaining_s < core.prefs.ending_warning(),
    };
    let tile = Tile {
        has_cart: true,
        number,
        label: display_label(cart, &snap.project).replace('|', "\n").into(),
        bg: rgb(bg),
        fg: text_color(bg),
        group: group_label(cart, &snap.project).unwrap_or_default().into(),
        triggers: keys.join("  ").into(),
        midi: midi.join("  ").into(),
        output: if control {
            String::new()
        } else {
            cart.output.clone()
        }
        .into(),
        rerouted,
        icons: icon_model(icons),
        icon_tails: icon_model(icon_tails),
        speed: if !control && !paused && (speed - 1.0).abs() > 0.005 {
            format!("×{speed:.2}")
        } else {
            String::new()
        }
        .into(),
        state: match rt.state {
            Cs::Empty => CartState::Empty,
            Cs::Loading => CartState::Loading,
            Cs::Missing => CartState::Missing,
            Cs::Error => CartState::Error,
            Cs::Ready => CartState::Ready,
            Cs::Playing => CartState::Playing,
            Cs::Stopping => CartState::Stopping,
        },
        selected,
        learning: snap.learning.is_some_and(|l| l.cart == cart.id),
        step_next: snap.step_mark == Some(cart.id),
        control,
        // No tip on the tile (the rerouted output's said more than it helped, and it was
        // hidden under dimmed tiles); the amber badge, Quick edit and Cart Setup say it.
        tip: SharedString::new(),
        copying: false,
    };
    (tile, live)
}

/// Session Settings ▸ Display as a label style. "Helvetica Bold" is the Helvetica
/// family at bold weight (the names in the typeface list sessions store).
pub fn label_style(d: &Display) -> LabelStyle {
    let (font, weight) = match d.font.as_deref() {
        None => (String::new(), 400),
        Some(f) => {
            if let Some(base) = f.strip_suffix(" Demi Bold") {
                (base.to_string(), 600)
            } else if let Some(base) = f.strip_suffix(" Bold") {
                (base.to_string(), 700)
            } else {
                (f.to_string(), 400)
            }
        }
    };
    LabelStyle {
        font: font.into(),
        weight,
        size: d.label_size,
        small: d.small_size,
        h_align: match d.h_align {
            HAlign::Left => 0,
            HAlign::Center => 1,
            HAlign::Right => 2,
        },
        v_align: match d.v_align {
            VAlign::Top => 0,
            VAlign::Center => 1,
            VAlign::Bottom => 2,
        },
    }
}

/// A name's words one per line, which the page tab measures: the widest line is the
/// widest word as drawn (by counting letters, "WOMEN'S" loses to "Fixtures"), and a
/// word too wide for the tab would otherwise be broken across lines.
fn words(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("\n")
}

pub fn page_tabs(snap: &Snapshot) -> Vec<PageTab> {
    snap.project
        .pages
        .iter()
        .map(|p| PageTab {
            name: p.name.as_str().into(),
            words: words(&p.name).into(),
            playing: p.cells.iter().any(|c| {
                snap.runtime
                    .get(&c.cart.id)
                    .is_some_and(|r| matches!(r.state, Cs::Playing | Cs::Stopping))
            }),
        })
        .collect()
}

/// The worst alert there is, for its button: 0 none, 1 yellow, 2 red.
pub fn alert_level(core: &Core) -> i32 {
    let level = |a: &Alert| if a.level() == Level::Error { 2 } else { 1 };
    core.alerts().map(level).max().unwrap_or(0)
}

/// The rows of the alerts' list.
pub fn alert_rows(core: &Core) -> Vec<AlertRow> {
    core.alerts()
        .map(|a| AlertRow {
            id: a.id as i32,
            time: a.time.as_str().into(),
            text: a.text.as_str().into(),
            red: a.level() == Level::Error,
            can_dismiss: a.kind.can_dismiss(),
            action: match a.action {
                None => 0,
                Some(Action::AudioSettings) => 1,
                Some(Action::Relink | Action::Locate(_)) => 2,
            },
        })
        .collect()
}

/// A label on one line: its lines joined with " | " ("Audio Track | line 2"). Only
/// quick edit adds a new line to a label; elsewhere a label is shown and typed this way.
pub fn piped(label: &str) -> String {
    label.lines().collect::<Vec<_>>().join(" | ")
}

/// The reverse of `piped`: a typed "|" is a new line.
pub fn unpiped(text: &str) -> String {
    if text.contains('|') {
        text.split('|')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_string()
    }
}

/// A fade's length: "0 s" for none (owner, 2026-11-27), else "1.5 s".
pub fn fade_text(ms: u32) -> String {
    if ms == 0 {
        "0 s".into()
    } else {
        format!("{:.1} s", ms as f32 / 1000.0)
    }
}

/// The fade-out choices for a cart: the session default, the presets, and the cart's
/// own length if it is not a preset. Returns the labels and the current index.
pub fn fade_choices(cart: &Cart, default_ms: u32) -> (Vec<String>, Vec<Option<u32>>, usize) {
    let mut labels = vec![format!("Default ({})", fade_text(default_ms))];
    let mut values = vec![None];
    for ms in FADE_PRESETS_MS {
        labels.push(fade_text(ms));
        values.push(Some(ms));
    }
    let current = cart.fade_out.map(|f| f.ms);
    if let Some(ms) = current
        && !FADE_PRESETS_MS.contains(&ms)
    {
        labels.push(fade_text(ms));
        values.push(Some(ms));
    }
    let index = values.iter().position(|v| *v == current).unwrap_or(0);
    (labels, values, index)
}

/// A cart with no exclusive group, in quick edit and Cart Setup ("None" alone did not
/// say what, beside no label in quick edit).
pub fn no_group() -> String {
    if cfg!(target_os = "macos") {
        "No Group"
    } else {
        "No group"
    }
    .to_string()
}

/// The groups quick edit offers for a tile: none, or one of the session's. A Stop Group button is there for a group, so none is not a choice for it.
pub fn group_choices(cart: &Cart, project: &Project) -> Vec<(Option<Uuid>, String)> {
    let none = (cart.control != Some(Control::StopGroup)).then(|| (None, no_group()));
    let groups = project.groups.iter().enumerate();
    none.into_iter().chain(groups.map(|(i, g)| (Some(g.id), g.display_name(i)))).collect()
}

/// The name of a tile's group, or that it has none: also for a Stop Group button that has
/// lost its group.
pub fn group_name(cart: &Cart, project: &Project) -> String {
    let i = cart.group.and_then(|g| project.groups.iter().position(|x| x.id == g));
    i.map_or(no_group(), |i| project.groups[i].display_name(i))
}

pub fn quick_edit(core: &Core, snap: &Snapshot, cart: &Cart) -> QuickEdit {
    let control = cart.control;
    let button = snap
        .project
        .cart_position(cart.id)
        .map(|(p, r, c)| snap.project.cell_number(p, r, c))
        .unwrap_or(0);
    let rgb = parse_rgb(cart.color.as_deref()).unwrap_or(DEFAULT_CART_COLOR);
    let mut q = QuickEdit {
        title: match control {
            Some(k) => format!("{} - Button {button}", k.name()),
            None => format!("Button {button}"),
        }
        .into(),
        control: control.is_some(),
        show_group: control.is_none() || control == Some(bubble_project::Control::StopGroup),
        label: cart.label.as_str().into(),
        swatches: ModelRc::new(VecModel::from(
            SWATCHES.iter().map(|c| self::rgb(*c)).collect::<Vec<_>>(),
        )),
        color: SWATCHES
            .iter()
            .position(|c| *c == rgb)
            .map_or(-1, |i| i as i32),
        hex: cart.color.clone().unwrap_or_default().into(),
        gain: cart.gain_db,
        output_name: format!(
            "Output {}",
            bubble_project::output_letter(bubble_project::output_index(&cart.output).unwrap_or(0))
        )
        .into(),
        cart_color: self::rgb(rgb),
        looping: cart.looping,
        next: cart.play_next.is_some(),
        stop_all: cart.on_play.stop != StopScope::None,
        can_paste: core.can_paste_tile(),
        ..Default::default()
    };
    QeAround::of(core, snap, cart).show_in(&mut q);
    q
}

/// What quick edit shows of a tile that is not in the tile: it changes with the session or
/// the outputs while the tile stays the same.
#[derive(Clone, PartialEq, Default)]
pub struct QeAround {
    hotkey: String,
    midi: String,
    learning: bool,
    group: String,
    fade: String,
    output_warn: bool,
}

impl QeAround {
    pub fn of(core: &Core, snap: &Snapshot, cart: &Cart) -> Self {
        let (keys, midi) = key_and_midi_names(cart, &snap.project);
        let (mut fades, _, fade) = fade_choices(cart, snap.project.settings.default_fade_out_ms);
        QeAround {
            hotkey: keys.join("  "),
            midi: midi.join("  "),
            learning: snap.learning.is_some_and(|l| l.cart == cart.id),
            group: group_name(cart, &snap.project),
            fade: fades.swap_remove(fade),
            output_warn: bubble_project::output_index(&cart.output)
                .is_some_and(|i| !core.output_set_up(i)),
        }
    }

    pub fn show_in(self, q: &mut QuickEdit) {
        q.hotkey = self.hotkey.into();
        q.midi = self.midi.into();
        q.learning = self.learning;
        q.group_name = self.group.into();
        q.fade_name = self.fade.into();
        q.output_warn = self.output_warn;
    }
}

#[cfg(test)]
mod tests {
    /// B-103: red and teal tiles (tiles 38, 40 and 33 of the owner's show) get white
    /// text; yellow, orange and light colours keep black.
    #[test]
    fn tile_text_is_white_on_red_and_teal_and_black_on_light_colours() {
        for white in [[0xFF, 0, 0], [0x40, 0x80, 0x80], [0, 0x80, 0], [0xE0, 0x40, 0x40], [0x80, 0x80, 0x80]] {
            assert!(!black_reads_better(white), "{white:?} wants white");
        }
        for black in [[0xFF, 0xFF, 0], [0xFF, 0xA5, 0], [0xFF, 0x80, 0], [0, 0xFF, 0], [0xC0, 0xC0, 0xC0], [0, 0xFF, 0xFF]] {
            assert!(black_reads_better(black), "{black:?} wants black");
        }
    }

    use super::*;

    #[test]
    fn a_tab_measures_every_word_of_its_name() {
        assert_eq!(words("WOMEN'S  Fixtures"), "WOMEN'S\nFixtures");
        assert_eq!(words("Goals"), "Goals");
        assert_eq!(words("  "), "");
    }

    #[test]
    fn progress_is_passed_on_only_as_finely_as_drawn() {
        // The countdown only: progress never changes, so nothing is redrawn for it.
        assert_eq!(progress_step(0.37, 0), 0.0);
        assert_eq!(progress_step(0.99, 0), 0.0);
        // A 300-pixel bar: steps of 1/300, so two nearby values give the same step.
        assert_eq!(progress_step(0.5, 300), progress_step(0.501, 300));
        assert_ne!(progress_step(0.5, 300), progress_step(0.51, 300));
        // Kept between 0 and 1.
        assert_eq!(progress_step(1.2, 360), 1.0);
        assert_eq!(progress_step(-0.1, 360), 0.0);
    }

    #[test]
    fn colours_parse() {
        assert_eq!(parse_rgb(Some("#3A6EA5")), Some(DEFAULT_CART_COLOR));
        assert_eq!(parse_rgb(Some("3a6ea5")), Some(DEFAULT_CART_COLOR));
        assert_eq!(parse_rgb(Some("#3A6EA")), None);
        assert_eq!(hex(DEFAULT_CART_COLOR), "#3A6EA5");
    }

    #[test]
    fn fade_choices_include_odd_lengths() {
        let mut cart = Cart::new();
        let (labels, values, i) = fade_choices(&cart, 1500);
        assert_eq!((labels[0].as_str(), i), ("Default (1.5 s)", 0));
        assert_eq!(values.len(), FADE_PRESETS_MS.len() + 1);
        cart.fade_out = Some(bubble_project::FadeSpec::ms(1234));
        let (labels, values, i) = fade_choices(&cart, 1500);
        assert_eq!(values[i], Some(1234));
        assert_eq!(labels[i], "1.2 s");
    }

    #[test]
    fn bold_names_become_weights() {
        let d = Display {
            font: Some("Helvetica Bold".into()),
            ..Default::default()
        };
        let s = label_style(&d);
        assert_eq!((s.font.as_str(), s.weight), ("Helvetica", 700));
    }
}
