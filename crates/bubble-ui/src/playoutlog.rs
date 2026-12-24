//! Playout Log: what played this run (`ui/playoutlog.slint`), from the controller's
//! log. All entries or the issues only (refused carts and dropouts); rows can be
//! selected and copied (Ctrl+C), the whole log exported as CSV, or cleared.

use std::collections::{BTreeSet, HashMap};
use std::time::SystemTime;

use bubble_control::{LogEntry, LogKind, TriggerSource};
use bubble_core::Snapshot;
use bubble_core::app::Core;
use bubble_engine::EndReason;
use std::rc::Rc;

use slint::{Color, Model, ModelRc, VecModel};
use uuid::Uuid;

use crate::LogRow;
use crate::model;

pub struct PlayoutLog {
    pub win: crate::PlayoutLogWindow,
    /// 0 all, 1 issues only.
    filter: i32,
    /// The log's running count when last shown, and its length then.
    seen: (u64, usize, u64),
    /// Whether a shown row was still playing, and the second it was shown at: its
    /// duration counts up, so it is shown again each second.
    live: (bool, u64),
    /// Rows shown, each by its first entry's place in the whole run.
    ids: Vec<u64>,
    selected: BTreeSet<u64>,
    /// Where a Shift-click range starts.
    anchor: Option<u64>,
    /// The rows' text (cart number, label, started, duration, source, result, file
    /// name), for Copy and Export.
    lines: Vec<[String; 7]>,
    /// The rows on screen: one model for the window's life, its rows added, changed and
    /// dropped in place. Replacing it on every change lost the list's exact scroll
    /// position, which cut off the newest row when a cart started (B-045, B-057).
    model: Rc<VecModel<LogRow>>,
}

/// One step from the rows shown before to those shown now (see `row_steps`).
#[derive(Debug, PartialEq)]
enum Step {
    /// The row at this place goes.
    Remove(usize),
    /// New row `n` (of those shown now) comes in at this place.
    Insert(usize, usize),
    /// The row at this place stays; it is row `n` of those shown now (perhaps changed).
    Keep(usize, usize),
}

/// The steps from the rows shown before (`old`, by id) to those shown now (`new`), each
/// place counted after the steps before it. Ids rise in both (rows are made in log
/// order, each with its first entry's place in the run), so one walk through both
/// finds what went, what came and what stayed: the oldest rows dropped when the log is
/// full, a lone end left in the middle when its start was dropped, a new play at the
/// end. `None` when there are more steps than are worth making one by one (another
/// filter, a cleared log): the model is refilled instead.
fn row_steps(old: &[u64], new: &[u64]) -> Option<Vec<Step>> {
    const MOST: usize = 64;
    let (mut i, mut j, mut at) = (0, 0, 0);
    let mut steps = Vec::new();
    let mut changes = 0;
    while i < old.len() || j < new.len() {
        match (old.get(i), new.get(j)) {
            (Some(o), Some(n)) if o == n => {
                steps.push(Step::Keep(at, j));
                (i, j, at) = (i + 1, j + 1, at + 1);
                continue;
            }
            (Some(o), Some(n)) if o < n => {
                steps.push(Step::Remove(at));
                i += 1;
            }
            (Some(_), None) => {
                steps.push(Step::Remove(at));
                i += 1;
            }
            _ => {
                steps.push(Step::Insert(at, j));
                (j, at) = (j + 1, at + 1);
            }
        }
        changes += 1;
        if changes > MOST {
            return None;
        }
    }
    Some(steps)
}

/// A row being put together from the log: a play from its start to its end, or an
/// entry on its own.
struct Row {
    id: u64,
    cart: Option<Uuid>,
    label: String,
    start: Option<SystemTime>,
    end: Option<SystemTime>,
    /// What triggered it (a play, or a refused cart), and the key or MIDI message.
    source: Option<TriggerSource>,
    input: Option<String>,
    /// How it ended or what happened: "Played to end", "Refused: file missing".
    result: String,
    kind: i32,
}

fn problem_kind(k: i32) -> bool {
    k == 2 || k == 3
}

/// The Source column: "Hotkey F7" (the key pressed then), "MIDI C4",
/// "Click or touch".
fn started_by(src: TriggerSource, input: Option<&str>) -> String {
    match (src, input) {
        (TriggerSource::Key | TriggerSource::Midi, Some(k)) => {
            format!("{} {k}", trigger_name(src))
        }
        _ => trigger_name(src).into(),
    }
}

fn trigger_name(src: TriggerSource) -> &'static str {
    match src {
        TriggerSource::Mouse => "Click or touch",
        TriggerSource::Key => "Hotkey",
        TriggerSource::Midi => "MIDI",
        TriggerSource::PlayNext => "Play Next",
        TriggerSource::Ui => {
            if cfg!(target_os = "macos") { "Menu or Tile Setup" } else { "Menu or Tile setup" }
        }
    }
}

fn ended_by(r: EndReason) -> &'static str {
    match r {
        EndReason::Completed => "Played to end",
        EndReason::Stopped => "Stopped",
        EndReason::Restarted => "Restarted",
        EndReason::Stolen => "Cut short: too many playing",
    }
}

/// First letter small, after a colon ("Long file read late" → "long file read late").
fn small(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_lowercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn clock(t: SystemTime) -> String {
    jiff::Timestamp::try_from(t)
        .map(|ts| {
            ts.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// A play's length: "00:12", "03:05", "1:02:05".
fn length(a: SystemTime, b: SystemTime) -> String {
    let s = b.duration_since(a).map_or(0, |d| d.as_secs());
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// The file's name from an asset's path ("Music/sting_02.wav" → "sting_02.wav").
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// What every row of one cart shares.
#[derive(Clone)]
struct CartInfo {
    number: String,
    rgb: [u8; 3],
    file: String,
}

impl Default for CartInfo {
    fn default() -> Self {
        CartInfo {
            number: String::new(),
            rgb: model::DEFAULT_CART_COLOR,
            file: String::new(),
        }
    }
}

fn cart_info(id: Uuid, snap: &Snapshot) -> CartInfo {
    let p = &snap.project;
    let cart = p.cart(id);
    CartInfo {
        number: p
            .cart_position(id)
            .map(|(pg, row, col)| p.cell_number(pg, row, col).to_string())
            .unwrap_or_default(),
        rgb: cart
            .and_then(|c| model::parse_rgb(c.color.as_deref()))
            .unwrap_or(model::DEFAULT_CART_COLOR),
        file: cart
            .and_then(|c| c.asset)
            .and_then(|a| p.asset(a))
            .map(|a| file_name(&a.path).to_string())
            .unwrap_or_default(),
    }
}

/// The rows as CSV: every column the window shows, in its order (the cart as its
/// number and label).
fn csv_of(lines: &[[String; 7]]) -> String {
    let mut out = String::from("Tile,Label,Started,Duration,Source,Result,Filename\n");
    for l in lines {
        out += &l.iter().map(|f| csv_field(f)).collect::<Vec<_>>().join(",");
        out.push('\n');
    }
    out
}

/// The log as rows: each play from its start to its end, paired by the engine's voice
/// (a seek's new voice carries the play on), and everything else on its own.
fn rows_of(log: &std::collections::VecDeque<LogEntry>, first: u64) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    // Plays still open: by voice, and by cart (newest last) for those without one yet.
    let mut by_voice: HashMap<u64, usize> = HashMap::new();
    let mut by_cart: HashMap<Uuid, Vec<usize>> = HashMap::new();
    for (i, e) in log.iter().enumerate() {
        let id = first + i as u64;
        let single = |kind: i32, result: String| Row {
            id,
            cart: e.cart,
            label: e.label.clone(),
            start: Some(e.time),
            end: None,
            source: e.source,
            input: e.input.clone(),
            result,
            kind,
        };
        match &e.kind {
            LogKind::Started(src) => {
                let at = rows.len();
                rows.push(Row {
                    source: Some(*src),
                    ..single(7, "Playing".into())
                });
                if let Some(v) = e.voice {
                    by_voice.insert(v, at);
                }
                if let Some(c) = e.cart {
                    by_cart.entry(c).or_default().push(at);
                }
            }
            LogKind::Continued => {
                // The cart's newest open play goes on in this voice.
                let open = e
                    .cart
                    .and_then(|c| by_cart.get(&c))
                    .and_then(|v| v.iter().rev().copied().find(|r| rows[*r].kind == 7));
                if let (Some(at), Some(v)) = (open, e.voice) {
                    // The old voice is handed over: its end closes nothing.
                    by_voice.retain(|_, r| *r != at);
                    by_voice.insert(v, at);
                }
            }
            LogKind::Ended(r) => {
                let at = match e.voice {
                    Some(v) => by_voice.remove(&v),
                    None => None,
                };
                match at {
                    Some(at) if rows[at].kind == 7 => {
                        rows[at].end = Some(e.time);
                        rows[at].result = ended_by(*r).into();
                        rows[at].kind = 0;
                    }
                    // A voice handed on by a seek, or one whose start was cleared.
                    _ if *r == EndReason::Restarted => {}
                    Some(_) => {}
                    None => rows.push(Row {
                        start: None,
                        end: Some(e.time),
                        ..single(0, ended_by(*r).into())
                    }),
                }
            }
            // A play cut off by its output device going: closed if still open (a voice
            // already handed on by a seek closes nothing).
            LogKind::OutputLost => {
                if let Some(at) = e.voice.and_then(|v| by_voice.remove(&v))
                    && rows[at].kind == 7
                {
                    rows[at].end = Some(e.time);
                    rows[at].result = "Cut off: output lost".into();
                    rows[at].kind = 0;
                }
            }
            LogKind::Ignored => {
                rows.push(single(5, "Ignored: on retrigger is Ignore".into()))
            }
            LogKind::Rejected(r) => rows.push(single(2, format!("Refused: {r}"))),
            LogKind::Dropout(what) => rows.push(single(3, format!("Dropout: {}", small(what)))),
            LogKind::Info(m) => rows.push(single(if m == "Outro" { 4 } else { 6 }, m.clone())),
        }
    }
    rows
}

impl PlayoutLog {
    pub fn new(win: crate::PlayoutLogWindow) -> Self {
        let model = Rc::new(VecModel::default());
        win.set_rows(ModelRc::from(model.clone()));
        PlayoutLog {
            win,
            filter: 0,
            seen: (u64::MAX, 0, 0),
            live: (false, 0),
            ids: Vec::new(),
            selected: BTreeSet::new(),
            anchor: None,
            lines: Vec::new(),
            model,
        }
    }

    /// Follows the log; rebuilt only when it has changed.
    pub fn show(&mut self, core: &Core, snap: &Snapshot) {
        let now = SystemTime::now();
        let c = core.lock();
        let total = c.log_total();
        let log = c.log();
        if (total, log.len(), c.log_rev()) == self.seen
            && !(self.live.0 && unix_secs(now) != self.live.1)
        {
            return;
        }
        self.seen = (total, log.len(), c.log_rev());
        // Entry i of the log was the (first + i)th added.
        let first = total - log.len() as u64;
        let all = rows_of(log, first);
        drop(c);
        let old_ids = std::mem::take(&mut self.ids);
        self.lines.clear();
        let mut shown = Vec::new();
        let mut live = false;
        let mut carts = HashMap::new();
        for r in all
            .iter()
            .filter(|r| self.filter == 0 || problem_kind(r.kind))
        {
            let (row, line, counting) = self.row(r, snap, now, &mut carts);
            live |= counting;
            shown.push(row);
            self.ids.push(r.id);
            self.lines.push(line);
        }
        self.live = (live, unix_secs(now));
        self.selected.retain(|id| *id >= first);
        self.win.set_all_count(all.len() as i32);
        self.win.set_filter(self.filter);
        let following = self.win.get_following();
        let m = &self.model;
        match row_steps(&old_ids, &self.ids).filter(|_| m.row_count() == old_ids.len()) {
            Some(steps) => {
                for step in steps {
                    match step {
                        Step::Remove(at) => {
                            m.remove(at);
                        }
                        Step::Insert(at, n) => m.insert(at, shown[n].clone()),
                        Step::Keep(at, n) => {
                            if m.row_data(at).as_ref() != Some(&shown[n]) {
                                m.set_row_data(at, shown[n].clone());
                            }
                        }
                    }
                }
            }
            None => m.set_vec(shown),
        }
        if following {
            self.win.invoke_follow();
        }
    }

    /// One row for the window, its text for Copy and Export, and whether its duration
    /// is counting up (the cart still playing). `carts` keeps what each cart's rows
    /// share, looked up once per showing (the log can hold 2,000 rows, shown again each
    /// second while something plays).
    fn row(
        &self,
        r: &Row,
        snap: &Snapshot,
        now: SystemTime,
        carts: &mut HashMap<Uuid, CartInfo>,
    ) -> (LogRow, [String; 7], bool) {
        let info = r
            .cart
            .map(|c| carts.entry(c).or_insert_with(|| cart_info(c, snap)).clone())
            .unwrap_or_default();
        let rgb = info.rgb;
        let number = info.number;
        let label = r.label.replace('|', " ");
        let started = r.start.map(clock).unwrap_or_else(|| "–".into());
        // Counting only while the cart plays: a play whose end never came (its device
        // lost) would otherwise count up for the rest of the run.
        let counting = r.kind == 7
            && r.cart
                .and_then(|c| snap.runtime.get(&c))
                .is_some_and(|rt| rt.voices > 0);
        // A play: how long it ran, or has run so far; a refused cart never ran.
        let len = match (r.kind, r.start, r.end) {
            (0, Some(a), Some(b)) => length(a, b),
            (7, Some(a), _) if counting => length(a, now),
            (2, _, _) => "00:00".into(),
            _ => String::new(),
        };
        let source = r
            .source
            .map(|s| started_by(s, r.input.as_deref()))
            .unwrap_or_default();
        let file = info.file;
        (
            LogRow {
                time: started.clone().into(),
                swatch: Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]),
                number: number.clone().into(),
                label: label.clone().into(),
                length: len.clone().into(),
                source: source.clone().into(),
                result: r.result.clone().into(),
                file: file.clone().into(),
                kind: r.kind,
                selected: self.selected.contains(&r.id),
            },
            [number, label, started, len, source, r.result.clone(), file],
            counting,
        )
    }

    /// Shows everything again (a filter or the selection changed).
    fn refresh(&mut self, core: &Core, snap: &Snapshot) {
        self.seen = (u64::MAX, 0, 0);
        self.show(core, snap);
    }

    pub fn row_pressed(
        &mut self,
        i: usize,
        shift: bool,
        toggle: bool,
        core: &Core,
        snap: &Snapshot,
    ) {
        let Some(id) = self.ids.get(i).copied() else {
            return;
        };
        match (shift, toggle, self.anchor) {
            (true, _, Some(a)) => {
                let (lo, hi) = (a.min(id), a.max(id));
                self.selected = self
                    .ids
                    .iter()
                    .copied()
                    .filter(|x| (lo..=hi).contains(x))
                    .collect();
            }
            (_, true, _) => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            _ => {
                self.selected = [id].into();
                self.anchor = Some(id);
            }
        }
        // Choosing rows stops the view following new entries.
        self.win.set_following(false);
        self.refresh(core, snap);
    }

    pub fn set_filter(&mut self, problems: bool, core: &Core, snap: &Snapshot) {
        self.filter = problems.into();
        self.win.set_following(true);
        self.refresh(core, snap);
    }

    /// The selected rows as text, one per line, tab between columns, in the window's
    /// order: cart, started, duration, source, result, file name.
    pub fn copy(&self) {
        let text: Vec<String> = self
            .ids
            .iter()
            .zip(&self.lines)
            .filter(|(id, _)| self.selected.contains(id))
            .map(|(_, l)| {
                let cart = format!("{} {}", l[0], l[1]).trim().to_string();
                [cart.as_str(), &l[2], &l[3], &l[4], &l[5], &l[6]].join("\t")
            })
            .collect();
        if text.is_empty() {
            return;
        }
        // A test leaves this computer's clipboard alone.
        #[cfg(test)]
        TEST_COPIED.set(text.join("\n"));
        #[cfg(not(test))]
        if let Ok(mut c) = arboard::Clipboard::new() {
            let _ = c.set_text(text.join("\n"));
        }
    }

    /// The log (as filtered) as CSV, in the window's order (the cart as its number and
    /// label).
    pub fn csv(&self) -> String {
        csv_of(&self.lines)
    }

    pub fn cleared(&mut self, core: &Core, snap: &Snapshot) {
        self.selected.clear();
        self.anchor = None;
        self.win.set_following(true);
        self.refresh(core, snap);
    }
}

#[cfg(test)]
thread_local! {
    /// For tests: what `copy` put on the clipboard, last.
    pub static TEST_COPIED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Duration;

    fn entry(t: u64, cart: Uuid, kind: LogKind, voice: Option<u64>) -> LogEntry {
        LogEntry {
            time: SystemTime::UNIX_EPOCH + Duration::from_secs(t),
            cart: Some(cart),
            label: "Bed".into(),
            kind,
            voice,
            source: None,
            input: None,
        }
    }

    /// Applies the steps to the old ids, as `show` does to the model.
    fn apply(old: &[u64], new: &[u64]) -> Option<Vec<u64>> {
        let mut v = old.to_vec();
        for s in row_steps(old, new)? {
            match s {
                Step::Remove(at) => {
                    v.remove(at);
                }
                Step::Insert(at, n) => v.insert(at, new[n]),
                Step::Keep(at, n) => assert_eq!(v[at], new[n], "kept row in the wrong place"),
            }
        }
        Some(v)
    }

    #[test]
    fn a_play_cut_off_by_its_output_going_is_closed() {
        let c = Uuid::new_v4();
        let log: VecDeque<LogEntry> = [
            entry(0, c, LogKind::Started(TriggerSource::Mouse), Some(1)),
            entry(4, c, LogKind::OutputLost, Some(1)),
            // A second report for the same voice closes nothing more.
            entry(5, c, LogKind::OutputLost, Some(1)),
        ]
        .into();
        let rows = rows_of(&log, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].kind, rows[0].result.as_str()), (0, "Cut off: output lost"));
        assert_eq!(length(rows[0].start.unwrap(), rows[0].end.unwrap()), "00:04");
    }

    #[test]
    fn export_has_every_column_the_window_shows() {
        let line = [
            "6", "Interview Bed", "08:22:57", "00:00", "Click or touch",
            "Refused: file missing", "interview_bed, v3.wav",
        ]
        .map(String::from);
        assert_eq!(
            csv_of(&[line]),
            "Tile,Label,Started,Duration,Source,Result,Filename\n\
             6,Interview Bed,08:22:57,00:00,Click or touch,Refused: file missing,\
             \"interview_bed, v3.wav\"\n"
        );
    }

    #[test]
    fn refused_and_dropout_rows_say_what_happened() {
        let c = Uuid::new_v4();
        let mut refused = entry(0, c, LogKind::Rejected("file missing".into()), None);
        refused.source = Some(TriggerSource::Key);
        refused.input = Some("F3".into());
        let log: VecDeque<LogEntry> = [
            refused,
            entry(1, c, LogKind::Dropout("Long file read late \u{b7} 20 ms lost".into()), None),
        ]
        .into();
        let rows = rows_of(&log, 0);
        assert_eq!(rows[0].result, "Refused: file missing");
        assert_eq!(rows[0].source, Some(TriggerSource::Key));
        assert_eq!(rows[0].input.as_deref(), Some("F3"));
        assert_eq!(rows[1].result, "Dropout: long file read late \u{b7} 20 ms lost");
        assert_eq!(started_by(TriggerSource::Key, Some("F7")), "Hotkey F7");
        assert_eq!(started_by(TriggerSource::Key, None), "Hotkey");
    }

    #[test]
    fn row_steps_turn_the_old_rows_into_the_new_ones() {
        let cases: [(&[u64], &[u64]); 8] = [
            (&[], &[]),
            (&[], &[1, 2]),
            (&[1, 2], &[1, 2]),
            (&[1, 2], &[1, 2, 3]),
            (&[1, 2, 3], &[2, 3, 4]),
            // The log full: the oldest play's start dropped, its end left in the middle.
            (&[10, 11, 12, 15], &[11, 12, 13, 15, 16]),
            (&[1, 2, 3], &[1, 3]),
            (&[2, 3], &[1, 2, 3]),
        ];
        for (old, new) in cases {
            assert_eq!(apply(old, new).as_deref(), Some(new), "{old:?} -> {new:?}");
        }
    }

    #[test]
    fn row_steps_only_keep_in_place_and_give_up_on_a_big_change() {
        // A new play at the end: every old row kept, one inserted, nothing removed.
        let steps = row_steps(&[1, 2, 3], &[1, 2, 3, 4]).unwrap();
        assert_eq!(steps.last(), Some(&Step::Insert(3, 3)));
        assert!(!steps.iter().any(|s| matches!(s, Step::Remove(_))));
        // Another filter on a long log: refilled.
        let old: Vec<u64> = (0..200).collect();
        let new: Vec<u64> = (0..200).step_by(3).collect();
        assert_eq!(row_steps(&old, &new), None);
    }

    #[test]
    fn plays_pair_by_voice_whatever_order_the_ends_come_in() {
        let c = Uuid::new_v4();
        let started = || LogKind::Started(TriggerSource::Mouse);
        let log: VecDeque<LogEntry> = [
            // Stopped and played again at once: the stop's end arrives after the
            // second start.
            entry(0, c, started(), Some(1)),
            entry(5, c, started(), Some(2)),
            entry(5, c, LogKind::Ended(EndReason::Stopped), Some(1)),
            // A seek: voice 3 carries voice 2's play on, and 2 ends as restarted.
            entry(6, c, LogKind::Continued, Some(3)),
            entry(6, c, LogKind::Ended(EndReason::Restarted), Some(2)),
            entry(9, c, LogKind::Ended(EndReason::Completed), Some(3)),
        ]
        .into();
        let rows = rows_of(&log, 0);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].kind, rows[0].result.as_str()), (0, "Stopped"));
        assert_eq!(length(rows[0].start.unwrap(), rows[0].end.unwrap()), "00:05");
        assert_eq!(
            (rows[1].kind, rows[1].result.as_str()),
            (0, "Played to end")
        );
        assert_eq!(length(rows[1].start.unwrap(), rows[1].end.unwrap()), "00:04");
    }
}
