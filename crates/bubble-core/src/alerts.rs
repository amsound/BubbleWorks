//! The alerts behind the button in the page bar: what is wrong, or happened, that nobody
//! asked about. One row for each, however often it comes; none at all in normal use.
//!
//! Two sorts. A problem *going on* ([`Problem`]: an output lost, a file missing) is looked
//! up anew every frame and its row goes by itself when it is over. Something that *happened*
//! (dropouts, a file that could not be read) is told once by [`Core::happened`] and its row
//! stays until it is dismissed. Told again, it is the same row with the latest time.

use std::path::Path;

use uuid::Uuid;

use crate::app::audio_out::outputs_text;
use crate::{Core, Snapshot};

/// How much an alert matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Worth knowing (yellow).
    Warn,
    /// Needs something done now (red).
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    NoAudio,
    Outputs,
    Missing,
    /// A file could not be read while playing.
    Unread,
    Autosave,
    Preferences,
    /// Outputs reopened by themselves, and tiles there were cut off.
    Restarted,
    SampleRate,
    Volume,
    Dropouts,
    Midi,
    SlowSave,
    Import,
    /// Files dropped, or tiles pasted, while the session was being saved or left, or whose
    /// page went before they came: they are not in it.
    NotAdded,
    NotPasted,
    /// Kept from an alert box until nothing plays ([`crate::Prompts::held`]).
    Held,
    /// Why what was just asked for has not happened: closing waits for a job, a choice was
    /// refused while saving, a session waits to open.
    Closing,
    NotDone,
    Later,
}

impl Kind {
    pub fn level(self) -> Level {
        match self {
            Kind::NoAudio
            | Kind::Outputs
            | Kind::Missing
            | Kind::Unread
            | Kind::Autosave
            | Kind::Preferences
            | Kind::Restarted => Level::Error,
            _ => Level::Warn,
        }
    }

    /// Says why something just asked for is waiting.
    pub fn is_waiting(self) -> bool {
        matches!(self, Kind::Closing | Kind::NotDone | Kind::Later)
    }

    /// Has an X. A problem that must be put right has none, nor has a wait: they go by
    /// themselves.
    pub fn can_dismiss(self) -> bool {
        !self.is_waiting()
            && !matches!(
                self,
                Kind::NoAudio | Kind::Outputs | Kind::Missing | Kind::Autosave | Kind::Preferences
            )
    }

    /// Happened, rather than going on: stays until dismissed.
    fn is_event(self) -> bool {
        matches!(
            self,
            Kind::Unread
                | Kind::Restarted
                | Kind::Dropouts
                | Kind::Import
                | Kind::NotAdded
                | Kind::NotPasted
        )
    }
}

/// What an alert's button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    AudioSettings,
    /// Finds the missing files (the question "… files are missing").
    Relink,
    /// Chooses another file for this one.
    Locate(Uuid),
}

/// Something wrong now.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub kind: Kind,
    pub text: String,
    /// Which one, where there can be several of a kind (a device's name).
    about: String,
    /// What it is made of (the files missing, the outputs lost, the file that is slow to
    /// save). Another makes it news: it takes the latest time, and comes back if it was
    /// dismissed.
    parts: Vec<String>,
    /// How well it stands, 1 to 0 (a system volume). Dismissed, it comes back once this is
    /// clearly lower than it was then ([`clearly_lower`]).
    level: f32,
}

impl Problem {
    pub(crate) fn new(kind: Kind, text: impl Into<String>) -> Self {
        Problem {
            kind,
            text: text.into(),
            about: String::new(),
            parts: Vec::new(),
            level: 1.0,
        }
    }

    pub(crate) fn about(mut self, about: impl Into<String>) -> Self {
        self.about = about.into();
        self
    }

    pub(crate) fn parts(mut self, parts: impl IntoIterator<Item = String>) -> Self {
        self.parts = parts.into_iter().collect();
        self
    }

    pub(crate) fn level(mut self, level: f32) -> Self {
        self.level = level;
        self
    }
}

/// By a tenth of the whole, or to half of what it was: a slider being moved a little, or up
/// again, is no news.
fn clearly_lower(now: f32, then: f32) -> bool {
    now < then && (now <= then - 0.095 || now <= then / 2.0)
}

/// Something that happened.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    /// So many more dropouts.
    Dropouts(u64),
    /// These outputs (0 = A) stopped and were reopened, with tiles playing there.
    Restarted(Vec<usize>),
    /// The file, and its asset with the path the session has for it.
    Unread(String, Option<(Uuid, String)>),
    Import(String),
    NotAdded,
    NotPasted,
}

/// An alert as shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    /// The same for as long as its row is there.
    pub id: u64,
    pub kind: Kind,
    pub text: String,
    /// When it last came, "21:14".
    pub time: String,
    pub action: Option<Action>,
}

impl Alert {
    pub fn level(&self) -> Level {
        self.kind.level()
    }
}

/// Where a new row goes while the list is open, so that the rows in place keep still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    /// The list stands on its lower edge (above the page bar): new rows come on top.
    Upwards,
    /// It hangs from its upper edge (below the page bar): new rows come last.
    Downwards,
}

struct Row {
    alert: Alert,
    about: String,
    parts: Vec<String>,
    /// [`Problem::level`]: as it is, or as it was when the row was dismissed.
    level: f32,
    /// For [`Event::Unread`].
    assets: Vec<(Uuid, String)>,
    count: u64,
    /// The order they last came in.
    came: u64,
    /// Not placed among the others yet.
    new: bool,
    dismissed: bool,
}

#[derive(Default)]
pub(crate) struct AlertList {
    rows: Vec<Row>,
    /// Numbers for ids and for the order rows came in.
    next: u64,
}

impl AlertList {
    /// The row for this kind and thing, made if need be; `again` gives it the time now
    /// (and shows it again if it was dismissed).
    fn row(&mut self, kind: Kind, about: &str, again: impl FnOnce(&Row) -> bool) -> &mut Row {
        let at = self
            .rows
            .iter()
            .position(|r| r.alert.kind == kind && r.about == about);
        let fresh = at.is_none();
        let at = at.unwrap_or_else(|| {
            self.next += 1;
            self.rows.push(Row {
                alert: Alert {
                    id: self.next,
                    kind,
                    text: String::new(),
                    time: String::new(),
                    action: None,
                },
                about: about.into(),
                parts: Vec::new(),
                level: 1.0,
                assets: Vec::new(),
                count: 0,
                came: 0,
                new: true,
                dismissed: false,
            });
            self.rows.len() - 1
        });
        let row = &mut self.rows[at];
        if fresh || again(row) {
            self.next += 1;
            row.came = self.next;
            row.alert.time = jiff::Zoned::now().strftime("%H:%M").to_string();
            row.new |= row.dismissed;
            row.dismissed = false;
        }
        row
    }

    /// Whether a session that waits to open is said now.
    pub(crate) fn waits_to_open(&self) -> bool {
        self.rows.iter().any(|r| r.alert.kind == Kind::Later)
    }

    pub(crate) fn happened(&mut self, e: Event) {
        let (kind, times, parts, asset) = match e {
            Event::Dropouts(0) => return,
            Event::Dropouts(n) => (Kind::Dropouts, n, Vec::new(), None),
            Event::Restarted(outputs) => {
                // Two digits, so they sort as numbers.
                let outputs = outputs.iter().map(|o| format!("{o:02}")).collect();
                (Kind::Restarted, 1, outputs, None)
            }
            Event::Unread(file, asset) => (Kind::Unread, 1, vec![file], asset),
            Event::Import(note) => (Kind::Import, 1, vec![note], None),
            Event::NotAdded => (Kind::NotAdded, 1, Vec::new(), None),
            Event::NotPasted => (Kind::NotPasted, 1, Vec::new(), None),
        };
        let row = self.row(kind, "", |_| true);
        row.count += times;
        if kind == Kind::Import {
            // Only the latest: the note before was about another session.
            row.parts.clear();
        }
        row.parts.extend(parts);
        row.parts.sort();
        row.parts.dedup();
        row.assets.extend(asset);
        row.assets.dedup();
        row.say();
    }

    /// Takes in what is wrong now: rows of problems that are over go, new ones come.
    fn update(&mut self, problems: Vec<Problem>, snap: &Snapshot, open: Option<Open>) {
        self.rows.retain(|r| {
            r.alert.kind.is_event()
                || problems.iter().any(|p| p.kind == r.alert.kind && p.about == r.about)
        });
        for p in problems {
            let news = |r: &Row| {
                p.parts.iter().any(|x| !r.parts.contains(x))
                    || (r.dismissed && clearly_lower(p.level, r.level))
            };
            let row = self.row(p.kind, &p.about, news);
            row.alert.text = p.text;
            row.parts = p.parts;
            if !row.dismissed {
                row.level = p.level;
            }
        }
        for r in &mut self.rows {
            r.alert.action = match r.alert.kind {
                Kind::NoAudio | Kind::Outputs => Some(Action::AudioSettings),
                Kind::Missing => Some(Action::Relink),
                // While the session has the file where it was: not once another was chosen,
                // or in another session.
                Kind::Unread => r
                    .assets
                    .iter()
                    .find(|(id, path)| snap.project.asset(*id).is_some_and(|a| a.path == *path))
                    .map(|(id, _)| Action::Locate(*id)),
                _ => None,
            };
        }
        self.arrange(open);
    }

    fn arrange(&mut self, open: Option<Open>) {
        let news_first = |r: &Row| (r.alert.level() == Level::Warn, std::cmp::Reverse(r.came));
        match open {
            // Red first, the newest first in each colour.
            None => self.rows.sort_by_key(news_first),
            Some(open) => {
                let (mut new, mut rows): (Vec<_>, Vec<_>) =
                    std::mem::take(&mut self.rows).into_iter().partition(|r| r.new);
                new.sort_by_key(news_first);
                self.rows = if open == Open::Upwards {
                    new.append(&mut rows);
                    new
                } else {
                    rows.append(&mut new);
                    rows
                };
            }
        }
        for r in &mut self.rows {
            r.new = false;
        }
    }
}

impl Row {
    /// The text of something that happened, from what is known of it so far.
    fn say(&mut self) {
        let times = |text: String, n: u64| if n > 1 { format!("{text} ({n})") } else { text };
        self.alert.text = match self.alert.kind {
            Kind::Dropouts if self.count == 1 => "Audio dropout".into(),
            Kind::Dropouts => times("Audio dropouts".into(), self.count),
            Kind::Restarted => {
                let outputs: Vec<usize> = self.parts.iter().filter_map(|p| p.parse().ok()).collect();
                times(
                    format!("{} restarted: tiles playing there stopped", outputs_text(&outputs)),
                    self.count,
                )
            }
            Kind::Unread => match self.parts.as_slice() {
                [one] => times(
                    format!("Could not read {}: its tile stopped", file_name(one)),
                    self.count,
                ),
                all => format!("Could not read {} files: their tiles stopped", all.len()),
            },
            Kind::NotAdded => {
                times("Files not added: drop them again in a moment".into(), self.count)
            }
            Kind::NotPasted => times("Not pasted: paste again in a moment".into(), self.count),
            _ => self.parts.concat(),
        };
    }
}

/// The name of a file by its path, written here or on the other system.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

impl Core {
    /// Something happened that needs a read.
    pub(crate) fn happened(&mut self, e: Event) {
        self.alerts.happened(e);
    }

    /// A long file could not be read while playing.
    pub fn could_not_read(&mut self, file: String) {
        let asset = self.lock().asset_at(Path::new(&file));
        self.happened(Event::Unread(file, asset));
    }

    /// Takes in what is wrong now. Every frame; `open` while the list is on screen.
    pub fn update_alerts(&mut self, snap: &Snapshot, open: Option<Open>) {
        let problems = self.problems(snap);
        self.alerts.update(problems, snap, open);
    }

    /// The alerts to show, in order. Empty in normal use.
    pub fn alerts(&self) -> impl Iterator<Item = &Alert> {
        self.alerts.rows.iter().filter(|r| !r.dismissed).map(|r| &r.alert)
    }

    /// The X of a row: it stays away until its problem ends and comes again, or becomes
    /// another or a worse one ([`Problem::parts`], [`Problem::level`]).
    pub fn dismiss_alert(&mut self, id: u64) {
        let rows = &mut self.alerts.rows;
        if let Some(i) = rows.iter().position(|r| r.alert.id == id && r.alert.kind.can_dismiss()) {
            if rows[i].alert.kind.is_event() {
                rows.remove(i);
            } else {
                rows[i].dismissed = true;
            }
        }
    }
}
