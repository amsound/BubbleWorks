//! Sessions: creating them, opening anything (Bubble sessions, SpotOn sessions and
//! packages), and keeping every audio file inside the session's `Audio` folder.
//!
//! File copies and imports run on a helper thread ([`Job`]) so large files never stall
//! the interface; the result is applied on a later frame.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Instant, SystemTime};

use bubble_control::controller::is_other;
use bubble_control::{Arrived, CartClip, Controller, PageClip, PastedFile};
use bubble_project::Project;
use bubble_project::fingerprint::{self, Match};
use bubble_project::session::collect_file;
use uuid::Uuid;

use crate::alerts::Event;

use super::{AfterSave, Agreement, Core, ImportChoice, Intent, PendingAction, Snapshot};

/// What happens once a new session folder exists.
#[derive(Clone, Debug)]
pub enum AfterCreate {
    /// An empty session.
    Empty,
    /// Bring these in from (page, row, col) on.
    Assign(usize, u16, u16, Incoming),
    /// Import a SpotOn session (.dta) or package (.pkg) into it.
    Import(PathBuf),
    /// Save the current session (with copies of its audio) as this new one.
    SaveAs,
}

/// What is brought into a session that needs a folder for it.
#[derive(Clone, Debug)]
pub enum Incoming {
    /// Audio files, dropped or chosen.
    Files(Vec<PathBuf>),
    /// A tile copied in another session.
    Tile(Box<CartClip>),
    /// A page copied in another session, in place of the one it is pasted on.
    Page(Box<PageClip>),
}

#[derive(Clone)]
pub struct NewSession {
    pub name: String,
    pub location: PathBuf,
    pub then: AfterCreate,
    pub error: Option<String>,
    /// The new session's Audio files setting: convert what is added to WAV (not used
    /// for Save As, which keeps the session's own settings).
    pub convert_to_wav: bool,
    /// Leaving the open session was agreed before the panel. It does not cover an edit
    /// made while the panel is up.
    pub(super) agreed: Option<Agreement>,
}

impl NewSession {
    pub(super) fn intent(self) -> Intent {
        Intent::CreateSession(self.location, self.name, self.convert_to_wav, self.then)
    }
}

pub enum JobResult {
    /// Files copied into the session; assign them from (page, row, col).
    Assign(usize, u16, u16, Vec<PathBuf>, Vec<String>),
    /// The audio of pasted tiles, copied into the session, and whether some was left when
    /// the job was told to stop.
    Pasted(Box<Arrived>, Vec<String>, bool),
    /// Assets copied into the session's Audio folder.
    Collected(Vec<(Uuid, PathBuf)>, Vec<String>),
    /// Audio copied for Save As; save the session to `file` with these moves.
    SavedAs(PathBuf, Vec<(Uuid, PathBuf)>, Vec<String>),
    /// A SpotOn session or package was imported to this session file.
    Imported(PathBuf, Option<String>),
    /// A SpotOn session or package converted for adding to the open session.
    Merged(Box<bubble_project::Project>),
    /// Files converted to WAV (session setting), with errors.
    Converted(Vec<bubble_control::Conversion>, Vec<String>),
    Failed(String),
    /// Stopped when asked.
    Cancelled,
}

/// How a job reports its progress and hears that it should stop. Between files, so a
/// large one finishes first.
#[derive(Clone, Default)]
pub struct JobControl {
    /// Counted in bytes (of a package), not in files.
    pub in_bytes: bool,
    pub import: dta_import::ImportControl,
}

impl JobControl {
    pub fn cancelled(&self) -> bool {
        self.import.cancel.load(Relaxed)
    }

    pub fn set_total(&self, n: u64) {
        self.import.total.store(n, Relaxed);
    }

    pub fn step(&self) {
        self.import.done.fetch_add(1, Relaxed);
    }

    /// (done, total); the total is 0 until it is known.
    pub fn progress(&self) -> (u64, u64) {
        (
            self.import.done.load(Relaxed),
            self.import.total.load(Relaxed),
        )
    }
}

pub struct Job {
    pub label: String,
    /// The session it was started for (see `Controller::session_no`).
    pub(super) session: u64,
    /// How many edits it had then (see `Controller::edit_count`).
    edits: u64,
    /// That session as it was then.
    of: Arc<Project>,
    /// It ends in another session being opened (an import).
    pub(super) opens: bool,
    /// Bubble does it by itself: nobody waits for it.
    pub(super) unasked: bool,
    /// It copies the audio of pasted tiles, which are there already.
    paste: bool,
    /// The cell (page, row, col) the job fills, if any: copying files to assign there.
    pub cell: Option<(usize, u16, u16)>,
    /// That cell however the pages change meanwhile.
    tile: Option<Tile>,
    pub rx: Receiver<JobResult>,
    pub control: JobControl,
}

impl Job {
    /// The opening of Tile setup its file was chosen in.
    pub(super) fn setup(&self) -> Option<u64> {
        self.tile.as_ref()?.setup
    }
}

/// Where files for an empty cell go: there, or to the next free tile of the page if another
/// one came there since. None if the page is full.
pub(super) fn free_place(p: &Project, page: usize, row: u16, col: u16) -> Option<(usize, u16, u16)> {
    let g = &p.pages[page];
    match g.cell(row, col) {
        Some(other) => crate::view::free_cell_after(p, other.cart.id),
        None if row < g.rows && col < g.cols => Some((page, row, col)),
        None => crate::view::first_empty_cell(p, page),
    }
}

/// The tile files were dropped on, or an edit is of: its page and place, and the cart that was there.
#[derive(Clone, Copy, Debug)]
pub struct Tile {
    page: Uuid,
    row: u16,
    col: u16,
    pub(super) cart: Option<Uuid>,
    /// Chosen in Tile setup: which opening of it.
    setup: Option<u64>,
    /// Its place among all files asked for.
    asked: u64,
}

/// A job asked for while another ran.
pub(super) struct Queued {
    label: String,
    /// The session it is for, and whether it opens another instead (see [`Job::opens`]).
    session: u64,
    opens: bool,
    brings: Brings,
    start: Box<dyn FnOnce(&mut Core) + Send>,
}

/// What a waiting job brings, for saying so if it is never started.
#[derive(Clone, Copy, PartialEq)]
enum Brings {
    /// Files dropped or chosen for a tile.
    Files,
    /// See [`Job::paste`].
    Pasted,
    /// A session to import, or the copies for a Save As.
    Else,
}

/// Audio outside the session's folder being looked for on a helper thread: the disk may take
/// long to answer, or never do. Not a job: nobody is told of it, and nothing that waits for
/// jobs (a save, another session, quitting) waits for it.
pub(super) struct Outside {
    /// The session it is for, as it was then, and its folder.
    session: u64,
    project: Arc<Project>,
    dir: PathBuf,
    rx: Receiver<Vec<(Uuid, PathBuf)>>,
}

/// Said when copying the audio of pasted tiles was cancelled.
const PASTED_LEFT: &str = "Pasted audio was not all copied into the session";

/// What to say when an import gave carts a file found elsewhere in the session.
fn linked_note(report: &dta_import::Report) -> Option<String> {
    let n = report
        .carts
        .iter()
        .filter(|c| {
            c.asset
                .as_ref()
                .is_some_and(|a| a.via.as_deref() == Some("same_name_and_length"))
        })
        .count();
    (n > 0).then(|| {
        format!("{n} tile(s) use a file of the same name and length found elsewhere: check them")
    })
}

/// `~/Bubble` when no location was chosen yet: the home folder itself is not synced
/// by OneDrive or iCloud by default, unlike Documents and Desktop, and Bubble streams
/// long files from disk, so they must stay on this computer.
fn default_root() -> PathBuf {
    directories::UserDirs::new()
        .map(|u| u.home_dir().join("Bubble"))
        .unwrap_or_else(|| PathBuf::from("Bubble"))
}

/// "Last saved at 09:00" ("Last Saved at" on a Mac), or with the date when not today.
pub fn saved_text(t: SystemTime) -> String {
    let tz = jiff::tz::TimeZone::system();
    let Ok(ts) = jiff::Timestamp::try_from(t) else {
        return "Saved".into();
    };
    let z = ts.to_zoned(tz.clone());
    let today = jiff::Timestamp::now().to_zoned(tz).date();
    // Title Case on a Mac, where it sits in the window's title.
    let last = if cfg!(target_os = "macos") { "Last Saved" } else { "Last saved" };
    if z.date() == today {
        format!("{last} at {}", z.strftime("%H:%M"))
    } else {
        format!("{last} {}", z.strftime("%-d %b %Y %H:%M"))
    }
}

/// A path's file name, for messages.
pub fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

impl Core {
    pub fn session_root(&self) -> PathBuf {
        self.prefs.session_root.clone().unwrap_or_else(default_root)
    }

    /// Opens the New Session dialog.
    pub fn begin_new_session(&mut self, name: String, then: AfterCreate) {
        self.prompts.new_session = Some(NewSession {
            name,
            location: self.session_root(),
            then,
            error: None,
            convert_to_wav: false,
            agreed: None,
        });
    }

    /// The New Session or Save As panel was cancelled, or its name was no good.
    pub fn new_session_cancelled(&mut self) {
        let Some(ns) = self.prompts.new_session.take() else {
            return;
        };
        if matches!(ns.then, AfterCreate::SaveAs) {
            // Cancelled by hand: nothing to say about files that waited for it.
            let session = self.lock().session_no();
            self.drop_what_follows(session);
        }
    }

    /// A Save As did not get as far as a save: nothing follows it.
    pub(super) fn save_as_failed(&mut self) {
        let session = self.lock().session_no();
        self.nothing_follows(session);
    }

    /// File ▸ Open: a Bubble session opens; a SpotOn session or package is imported
    /// into a new session folder.
    pub fn open_any(&mut self, path: PathBuf, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.open_chosen(path, None, snap, intents);
    }

    /// As [`open_any`](Self::open_any), for a file from the Open panel: leaving the
    /// session may have been agreed before it.
    pub(super) fn open_chosen(
        &mut self,
        path: PathBuf,
        agreed: Option<Agreement>,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "dta" || ext == "pkg" {
            // With a session open, ask whether to add to it or start a new one.
            if snap.path.is_some() && self.change_under_way() {
                self.open_later(path);
            } else if snap.path.is_some() {
                self.forget_later();
                self.prompts.import_choice = Some(ImportChoice { file: path, agreed });
            } else {
                self.request_agreed(PendingAction::Import(path), agreed, snap, intents);
            }
        } else {
            self.request_agreed(PendingAction::Open(path), agreed, snap, intents);
        }
    }

    /// Assigns audio files, copying them into the session first. Without a session,
    /// asks for one and then continues. An untitled session with work in it is that
    /// session: it is saved where the person says.
    pub fn assign_into_session(&mut self, page: usize, row: u16, col: u16, files: Vec<PathBuf>) {
        self.bring_in(page, row, col, Incoming::Files(files));
    }

    /// Something that could not be brought in is said, and can be tried again.
    pub(super) fn not_brought(&mut self, what: &Incoming) {
        self.not_brought_in(!matches!(what, Incoming::Files(_)));
    }

    /// The same for files (or a paste) that are not at hand. Said until it is dismissed, in
    /// another session too: that they are missing from the one before is still to be read.
    pub(super) fn not_brought_in(&mut self, paste: bool) {
        self.happened(if paste { Event::NotPasted } else { Event::NotAdded });
    }

    /// As [`Self::assign_into_session`], for tiles pasted from another session too.
    pub(super) fn bring_in(&mut self, page: usize, row: u16, col: u16, what: Incoming) {
        let Some(tile) = self.tile_at(page, row, col) else {
            crate::log::info("not brought in: the page has gone");
            self.not_brought(&what);
            return;
        };
        if self.lock().project_dir().is_none() {
            // The untitled session is being saved: a new session for these files would
            // take that one's place, and its work would go.
            let saving = matches!(&self.prompts.new_session, Some(ns) if matches!(ns.then, AfterCreate::SaveAs));
            if saving || self.after_save.is_some() {
                crate::log::info("not brought in: the session is being saved");
                self.not_brought(&what);
                return;
            }
            let work = self.edits_to_lose() || self.lock().project().carts().next().is_some();
            if self.change_under_way() {
                crate::log::info("not brought in: another session is on its way in");
                self.not_brought(&what);
                return;
            }
            let name = self.lock().project().name.clone();
            let name = if name == "Untitled" {
                String::new()
            } else {
                name
            };
            if work {
                self.save_then_assign(name, AfterSave::Assign(tile, what));
            } else {
                let agreed = self.agreement();
                self.begin_new_session(name, AfterCreate::Assign(page, row, col, what));
                if let Some(ns) = &mut self.prompts.new_session {
                    ns.agreed = Some(agreed);
                }
            }
            return;
        }
        self.assign_to(tile, what);
    }

    /// Brings `what` into the session, which has a folder, for `tile`.
    pub(super) fn assign_to(&mut self, tile: Tile, what: Incoming) {
        let files = match what {
            Incoming::Files(files) => files,
            Incoming::Tile(clip) => {
                if let Some((p, r, c)) = self.place_of(&tile, true) {
                    self.apply(vec![Intent::Paste(p, r, c, *clip)]);
                }
                return;
            }
            Incoming::Page(clip) => {
                let page = {
                    let c = self.lock();
                    c.project().pages.iter().position(|p| p.id == tile.page)
                };
                match page {
                    Some(p) => self.apply(vec![Intent::PastePage(p, *clip)]),
                    None => self.not_brought(&Incoming::Page(clip)),
                }
                return;
            }
        };
        let label = copying(files.len());
        self.when_free(label.clone(), false, Brings::Files, move |core| {
            core.copy_to_tile(label, None, tile, files);
        });
    }

    pub(super) fn tile_at(&mut self, page: usize, row: u16, col: u16) -> Option<Tile> {
        let (page, cart) = {
            let c = self.lock();
            let p = c.project().pages.get(page)?;
            (p.id, p.cell(row, col).map(|t| t.cart.id))
        };
        self.files_asked += 1;
        let (setup, asked) = (self.setup_of(cart), self.files_asked);
        Some(Tile { page, row, col, cart, setup, asked })
    }

    /// Where files dropped on `tile` go now. Its page may have moved, and so may a cart they
    /// were to replace. Another cart that came there since is left alone: they go to the
    /// next free tile. Said, when there is no place for them any more.
    pub(super) fn place_of(&mut self, tile: &Tile, paste: bool) -> Option<(usize, u16, u16)> {
        let place = {
            let c = self.lock();
            let p = c.project();
            let moved = tile.cart.and_then(|id| p.cart_position(id));
            let page = p.pages.iter().position(|g| g.id == tile.page);
            moved.map(Ok).or(page.map(|n| free_place(p, n, tile.row, tile.col).ok_or(())))
        };
        match place {
            Some(Ok(at)) => return Some(at),
            Some(Err(())) => self.page_is_full(),
            None => {
                crate::log::info("not brought in: the page has gone");
                self.not_brought_in(paste);
            }
        }
        let session = self.lock().session_no();
        self.nothing_follows(session);
        None
    }

    pub(super) fn page_is_full(&mut self) {
        self.prompts.error = Some("This page is full.".into());
    }

    /// The file for `tile` was chosen in a Tile setup that was cancelled since.
    fn not_wanted(&self, tile: &Tile) -> bool {
        let gone = tile.setup.is_some_and(|n| self.setups_cancelled.contains(&n));
        if gone {
            crate::log::info("not brought in: Tile setup was cancelled");
        }
        gone
    }

    /// Starts copying files in for `tile`. It may have waited for another job.
    fn copy_to_tile(
        &mut self,
        label: String,
        folder: Option<PathBuf>,
        tile: Tile,
        files: Vec<PathBuf>,
    ) {
        if self.not_wanted(&tile) {
            return;
        }
        let Some((page, row, col)) = self.place_of(&tile, false) else {
            return;
        };
        // Looked up now: a Save As it waited for has moved the session. (`folder` is for a
        // new one whose file could not be written.)
        let own = self.lock().project_dir();
        let Some(dir) = own.or(folder) else {
            return;
        };
        self.start_job_at(label, Some((page, row, col)), move |ctl| {
            let mut out = Vec::new();
            let mut errors = Vec::new();
            ctl.set_total(files.len() as u64);
            for f in files {
                if ctl.cancelled() {
                    return JobResult::Cancelled;
                }
                match copy_in(&dir, &f) {
                    Ok(p) => out.push(p),
                    Err(e) => errors.push(e),
                }
                ctl.step();
            }
            JobResult::Assign(page, row, col, out, errors)
        });
        if let Some(j) = &mut self.job {
            j.tile = Some(tile);
        }
    }

    /// Copies the audio of tiles pasted from another session into this one's folder. The
    /// tiles are there already and play it where it is.
    pub(super) fn copy_pasted(&mut self, files: Vec<PastedFile>) {
        if files.is_empty() {
            return;
        }
        let label = copying(files.len());
        self.when_free(label.clone(), false, Brings::Pasted, move |core| {
            // Looked up now, as in `copy_to_tile`. An earlier paste may have brought some.
            let (dir, files) = {
                let c = core.lock();
                (c.project_dir(), c.to_be_copied(files))
            };
            let Some(dir) = dir.filter(|_| !files.is_empty()) else {
                return;
            };
            #[cfg(test)]
            let after_look = core.after_look.take();
            core.start_job(label, move |ctl| {
                let (mut moves, mut others, mut errors) = (Vec::new(), Vec::new(), Vec::new());
                let mut left = false;
                ctl.set_total(files.len() as u64);
                let all = files.clone();
                let copy = |at: &Path| {
                    #[cfg(test)]
                    if let Some(f) = after_look {
                        f(at);
                    }
                    copy_in(&dir, at)
                };
                for f in files {
                    // The rest stay where they are, and are collected when the session
                    // opens again.
                    if ctl.cancelled() {
                        left = true;
                        break;
                    }
                    match pasted_file(&f) {
                        Ok(at) => match copy(at) {
                            Ok(p) => moves.push((f.asset, p)),
                            Err(e) => errors.push(e),
                        },
                        Err((other, e)) => {
                            errors.push(e);
                            if other {
                                others.push(f.asset);
                            }
                        }
                    }
                    ctl.step();
                }
                let mut moves = Controller::prepare_moves(Some(&dir), &moves);
                // Replaced after it was looked at, before it was copied.
                for f in &all {
                    if is_other(f.fingerprint.as_ref(), moves.fingerprint(f.asset)) {
                        errors.push(another_file(f));
                        moves.leave_out(&[f.asset]);
                        others.push(f.asset);
                    }
                }
                JobResult::Pasted(Box::new(Arrived { moves, others }), errors, left)
            });
            if let Some(j) = &mut core.job {
                j.paste = true;
            }
        });
    }

    /// Says that the copying was stopped: the tiles are there and play, but the session is
    /// not whole without the other one's folder.
    fn pasted_left(&mut self) {
        self.hold_dropped(format!(
            "{PASTED_LEFT}.\n\nThe tiles play it from where it was. It will be copied when this \
             session is next opened."
        ));
    }

    /// Starts looking for audio that lives outside the session. What is found is copied
    /// into its Audio folder ([`Core::poll_outside`]).
    pub(crate) fn look_outside(&mut self) {
        let (session, project, dir) = {
            let c = self.lock();
            (c.session_no(), c.project_shared(), c.project_dir())
        };
        let Some(dir) = dir else {
            return;
        };
        let (tx, rx) = channel();
        let (theirs, at) = (project.clone(), dir.clone());
        let repaint = self.repaint.clone();
        #[cfg(test)]
        let hold = self.outside_hold.clone();
        let started = std::thread::Builder::new()
            .name("bubble-outside".into())
            .spawn(move || {
                #[cfg(test)]
                hold.wait();
                let _ = tx.send(outside_files(&theirs, &at));
                repaint();
            });
        match started {
            Ok(_) => self.outside = Some(Outside { session, project, dir, rx }),
            // The session plays its files where they are; they are collected when it is
            // next opened.
            Err(e) => crate::log::info(&format!("could not look for audio to collect: {e}")),
        }
    }

    /// Audio outside the session is being looked for.
    pub fn looking_outside(&self) -> bool {
        self.outside.is_some()
    }

    /// Copies what [`Core::look_outside`] found, once nothing else is running, if it is still
    /// so in the session. If not, it is looked for again. Every frame, before
    /// [`Core::poll_job`]: what a finished job brings is in the session by the next one.
    pub fn poll_outside(&mut self) {
        let Some(o) = &self.outside else { return };
        let (session, project, dir) = {
            let c = self.lock();
            (c.session_no(), c.project_shared(), c.project_dir())
        };
        if session != o.session {
            // Its answer may never come: the session open now does not wait for it.
            self.outside = None;
            self.want_collect = true;
            return;
        }
        // Copying counts as an edit on its way in. While the session is being left it would
        // be one the person had not agreed to lose.
        if !self.may_collect() || self.leaving() || self.has_unapplied_work() {
            return;
        }
        let files = match o.rx.try_recv() {
            Ok(files) => files,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                crate::log::info("looking for audio to collect ended without a result");
                self.outside = None;
                return;
            }
        };
        // Given another file since, or copied in by something else.
        let changed = |id| match (o.project.asset(id), project.asset(id)) {
            (Some(was), Some(is)) => was.path != is.path || was.pasted != is.pasted,
            _ => false,
        };
        let again = dir.as_ref() != Some(&o.dir) || files.iter().any(|(id, _)| changed(*id));
        let dir = o.dir.clone();
        self.outside = None;
        if again || self.want_collect {
            self.want_collect = true;
            return;
        }
        // (Those of tiles deleted since stay where they are.)
        let left = files.into_iter().filter(|(id, _)| project.asset(*id).is_some());
        self.collect(dir, left.collect());
    }

    /// Copies audio that lives outside the session into its Audio folder.
    fn collect(&mut self, dir: PathBuf, external: Vec<(Uuid, PathBuf)>) {
        if external.is_empty() {
            return;
        }
        let n = external.len();
        self.start_job(
            format!(
                "Collecting {n} file{} into the session…",
                if n == 1 { "" } else { "s" }
            ),
            move |ctl| {
                let mut moves = Vec::new();
                let mut errors = Vec::new();
                ctl.set_total(external.len() as u64);
                for (id, p) in external {
                    // Those copied so far are kept; the session still works without the rest.
                    if ctl.cancelled() {
                        break;
                    }
                    match copy_in(&dir, &p) {
                        Ok(c) => moves.push((id, c)),
                        Err(e) => errors.push(e),
                    }
                    ctl.step();
                }
                JobResult::Collected(moves, errors)
            },
        );
        if let Some(j) = &mut self.job {
            j.unasked = true;
        }
    }

    pub fn start_job(
        &mut self,
        label: String,
        f: impl FnOnce(&JobControl) -> JobResult + Send + 'static,
    ) {
        self.start_job_at(label, None, f);
    }

    /// Starts a job with `start`: now, or once those running and waiting are done and what
    /// they brought is in the session. One never takes another's place.
    fn when_free(
        &mut self,
        label: String,
        opens: bool,
        brings: Brings,
        start: impl FnOnce(&mut Core) + Send + 'static,
    ) {
        self.jobs_asked += 1;
        if !self.has_jobs() {
            start(self);
            return;
        }
        crate::log::info(&format!("job waits for the one running: {label}"));
        let session = self.lock().session_no();
        self.queued.push_back(Queued {
            label,
            session,
            opens,
            brings,
            start: Box::new(start),
        });
    }

    /// A job is running or waits its turn.
    pub fn has_jobs(&self) -> bool {
        self.job.is_some() || !self.queued.is_empty()
    }

    /// A job waits that brings something into session number `session`.
    pub(super) fn queued_for(&self, session: u64) -> bool {
        self.queued.iter().any(|q| !q.opens && q.session == session)
    }

    pub(super) fn queued_opens(&self) -> bool {
        self.queued.iter().any(|q| q.opens)
    }

    /// The name of a job to wait for before quitting. Not one told to stop already: that
    /// may never end (a share that stopped answering).
    pub fn waited_job(&self) -> Option<String> {
        let running = self.job.as_ref().filter(|j| !j.control.cancelled());
        running.map(|j| &j.label).or(self.queued.front().map(|q| &q.label)).cloned()
    }

    /// Whether the running job is out of the way of those waiting. One whose session has
    /// gone is told to stop, and one told to stop is not waited for for ever.
    fn job_gives_way(&mut self) -> bool {
        let Some(job) = &self.job else { return true };
        if self.queued.is_empty() {
            return false;
        }
        let (session, unasked) = (job.session, job.unasked);
        let gone = !job.opens
            && session != self.lock().session_no()
            && !self.can_come_back(session);
        if !job.control.cancelled() {
            if !gone {
                return false;
            }
            crate::log::info(&format!("stopping, its session is no longer open: {}", job.label));
            job.control.import.cancel.store(true, Relaxed);
            let what = format!(
                "\u{201c}{}\u{201d} was not finished",
                job.label.trim_end_matches('…')
            );
            if !unasked {
                self.dropped_with_session(session, &what);
            }
        }
        let since = *self.job_stopping.get_or_insert_with(Instant::now);
        if since.elapsed() <= self.prepare_give_up {
            return false;
        }
        crate::log::info("a job told to stop does not end: the next one starts");
        if self.job.take().is_some_and(|j| j.paste) && !gone {
            self.pasted_left();
        }
        true
    }

    /// Starts the next job in line. What the last one brought is in the session first.
    fn start_queued(&mut self) {
        while !self.has_unapplied_work()
            && self.job.is_none()
            && self.queued.front().is_some_and(|q| !self.can_come_back(q.session))
            && let Some(q) = self.queued.pop_front()
        {
            if q.opens || q.session == self.lock().session_no() {
                (q.start)(self);
            } else {
                self.dropped_with_session(q.session, &format!(
                    "\u{201c}{}\u{201d} was not finished",
                    q.label.trim_end_matches('…')
                ));
            }
        }
    }

    /// Asks the running job to stop, and forgets those waiting: Bubble is closing.
    pub fn cancel_jobs(&mut self) {
        self.cancel_job();
        for q in std::mem::take(&mut self.queued) {
            crate::log::info(&format!("not started: {}", q.label));
            self.nothing_follows(q.session);
            match q.brings {
                Brings::Files => self.not_brought_in(false),
                Brings::Pasted => self.pasted_left(),
                Brings::Else => {}
            }
        }
    }

    /// Asks the running job to stop.
    pub fn cancel_job(&mut self) {
        if let Some(j) = &self.job {
            crate::log::info(&format!("cancelling: {}", j.label));
            j.control.import.cancel.store(true, Relaxed);
            // What waits for its files does not follow. Not left for its end to say: that
            // may never come, or come once something else was chosen.
            let session = j.session;
            self.nothing_follows(session);
        }
    }

    /// As [`Core::start_job`], for a job that fills `cell` (shown on that tile).
    pub fn start_job_at(
        &mut self,
        label: String,
        cell: Option<(usize, u16, u16)>,
        f: impl FnOnce(&JobControl) -> JobResult + Send + 'static,
    ) {
        let control = JobControl::default();
        self.start_job_with(label, cell, control, f);
    }

    fn start_job_with(
        &mut self,
        label: String,
        cell: Option<(usize, u16, u16)>,
        control: JobControl,
        f: impl FnOnce(&JobControl) -> JobResult + Send + 'static,
    ) {
        crate::log::info(&format!("job started: {label}"));
        let (tx, rx) = channel();
        let theirs = control.clone();
        let repaint = self.repaint.clone();
        // Files being moved to the Recycle Bin (Session Settings' Clean up…): the job
        // could reuse one of them, so it starts on the disk once they are gone.
        let gate = self.cleanup.gate.clone();
        // Kept here: if the thread can't start, the job fails the usual way.
        let failed = tx.clone();
        let started = std::thread::Builder::new()
            .name("bubble-job".into())
            .spawn(move || {
                while gate.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                let _ = tx.send(f(&theirs));
                repaint();
            });
        if let Err(e) = started {
            crate::log::info(&format!("could not start job {label}: {e}"));
            // As the other job errors: "Could not …:" as the heading, the reason below.
            let mut what = label.trim_end_matches('…').to_string();
            if let Some(first) = what.get(..1) {
                what.replace_range(..1, &first.to_lowercase());
            }
            let _ = failed.send(JobResult::Failed(format!("Could not start {what}:\n{e}")));
        }
        let (session, edits, of) = {
            let c = self.lock();
            (c.session_no(), c.edit_count(), c.project_shared())
        };
        self.job_stopping = None;
        self.jobs_started += 1;
        self.job = Some(Job {
            label,
            session,
            edits,
            of,
            opens: false,
            unasked: false,
            paste: false,
            cell,
            tile: None,
            rx,
            control,
        });
    }

    /// Applies a finished job. One for a session that Cancel would still bring back stays
    /// until the session loading in its place is there or was cancelled.
    pub fn poll_job(&mut self, intents: &mut Vec<Intent>) {
        if self.job_gives_way() {
            self.start_queued();
            return;
        }
        let Some(job) = &self.job else { return };
        if self.can_come_back(job.session) {
            return;
        }
        // The session it is for is about to be left, which was agreed with it running (one
        // started since is asked about): in it now, it would be an edit to ask about again.
        if self.preparing.as_ref().is_some_and(|p| p.changes) {
            return;
        }
        // Edits before it in line may still move its tile.
        if job.tile.is_some() && self.has_unapplied_work() {
            return;
        }
        let Ok(result) = job.rx.try_recv() else {
            return;
        };
        crate::log::info(&format!("job finished: {}", job.label));
        let told = job.control.cancelled();
        let (session, edits, label) = (job.session, job.edits, job.label.clone());
        let (tile, unasked, of) = (job.tile, job.unasked, job.of.clone());
        self.job = None;
        if self.lock().session_no() != session {
            match &result {
                // Done unasked, for the session that has gone; the one open now is looked
                // over for the same.
                JobResult::Collected(..) => self.want_collect = true,
                JobResult::Converted(..) => self.want_wav_check(false),
                // Asked for: said.
                JobResult::Assign(..)
                | JobResult::Pasted(..)
                | JobResult::Merged(_)
                | JobResult::SavedAs(..) => {
                    self.dropped_with_session(session, &format!(
                        "\u{201c}{}\u{201d} was not finished",
                        label.trim_end_matches('…')
                    ));
                }
                JobResult::Failed(e) => self.hold_dropped(e.clone()),
                // Nothing to say, or it opens a session of its own.
                JobResult::Imported(..) | JobResult::Cancelled => {}
            }
            if !matches!(result, JobResult::Imported(..) | JobResult::Cancelled) {
                crate::log::info("it was for a session that is no longer open; dropped");
                return;
            }
        }
        if tile.is_some_and(|t| self.not_wanted(&t)) {
            return;
        }
        // Of a job Bubble started by itself: a tile may be playing by now, and an alert
        // would lock them all. It waits for a quiet moment (D-55).
        let say = |e: String, this: &mut Core| {
            if unasked {
                this.hold_dropped(e);
            } else {
                this.prompts.error = Some(e);
            }
        };
        let report_as = |heading: &str, errors: Vec<String>, this: &mut Core| {
            if !errors.is_empty() {
                say(format!("{heading}\n{}", errors.join("\n")), this);
            }
        };
        let report = |errors: Vec<String>, this: &mut Core| {
            report_as("Some files could not be copied:", errors, this)
        };
        // Something the session was to have did not come, and is reported: what was to
        // follow a save is not done over it. (A cancelled job said so when it was told.)
        if !told && match &result {
            JobResult::Cancelled | JobResult::Failed(_) => true,
            JobResult::Assign(.., errors)
            | JobResult::Pasted(_, errors, _)
            | JobResult::Collected(_, errors)
            | JobResult::Converted(_, errors) => !errors.is_empty(),
            // It is saved all the same, and files dropped on it can come in.
            JobResult::SavedAs(.., errors) => !errors.is_empty() && !self.assign_follows(),
            JobResult::Imported(..) | JobResult::Merged(_) => false,
        } {
            self.nothing_follows(session);
        }
        match result {
            JobResult::Cancelled => crate::log::info("cancelled"),
            JobResult::Assign(p, r, c, files, errors) => {
                let at = match tile {
                    Some(tile) if !files.is_empty() => self.place_of(&tile, false),
                    _ => Some((p, r, c)),
                };
                if let Some((p, r, c)) = at.filter(|_| !files.is_empty()) {
                    self.setup_landing = tile.map(|t| t.setup);
                    // Its label was typed since the file was chosen: it stays.
                    self.keeps_label = tile.and_then(|t| {
                        t.cart.filter(|c| self.labels_typed.get(c).is_some_and(|n| *n >= t.asked))
                    });
                    intents.push(Intent::AssignFiles(p, r, c, files));
                    self.want_wav_check(false);
                }
                report_as("Some files were not added:", errors, self);
            }
            JobResult::Pasted(files, errors, left) => {
                intents.push(Intent::Arrived(*files));
                if left {
                    self.pasted_left();
                }
                self.want_wav_check(false);
                report(errors, self);
            }
            JobResult::Collected(moves, errors) => {
                intents.push(Intent::Retarget(moves, of));
                self.want_wav_check(false);
                report(errors, self);
            }
            JobResult::SavedAs(file, moves, errors) => {
                intents.push(Intent::SaveAsWith(file, moves, of));
                report(errors, self);
            }
            JobResult::Imported(file, note) => {
                if let Some(n) = note {
                    crate::log::info(&n);
                    self.happened(Event::Import(n));
                }
                // An edit made while it was imported was not agreed to be lost.
                let edited = {
                    let c = self.lock();
                    c.is_dirty() && (c.session_no() != session || c.edit_count() != edits)
                };
                if edited || self.work_coming() || self.after_save.is_some() {
                    self.open_later(file);
                } else {
                    self.start_open(file, false);
                }
            }
            JobResult::Merged(project) => {
                intents.push(Intent::Append(*project));
                self.want_collect = true;
                self.want_wav_check(false);
            }
            JobResult::Converted(done, errors) => {
                if !done.is_empty() {
                    intents.push(Intent::Converted(done, of));
                }
                report_as("Some files could not be converted to WAV:", errors, self);
            }
            JobResult::Failed(e) => say(e, self),
        }
    }

    /// The chosen folder from the dialog's "Choose…".
    pub fn set_session_location(&mut self, dir: PathBuf) {
        self.prefs.session_root = Some(dir.clone());
        self.save_prefs();
        if let Some(ns) = &mut self.prompts.new_session {
            ns.location = dir;
        }
    }

    /// "Create" in the New Session dialog. Only the name is checked here (no disk). The
    /// folder, and for an empty session its file, are made on a helper thread: the
    /// intent goes through the same line as the other disk work ([`Core::apply`]), and
    /// [`Core::start_after_create`] goes on from there once the folder exists.
    pub fn create_session(&mut self, intents: &mut Vec<Intent>) {
        let Some(ns) = self.prompts.new_session.take() else {
            return;
        };
        if bubble_project::session::clean_name(&ns.name).is_empty() {
            self.prompts.new_session = Some(NewSession {
                error: Some(bubble_project::session::SessionError::NoName.to_string()),
                ..ns
            });
            return;
        }
        if ns.agreed.is_some() && !self.still_agreed(ns.agreed.clone()) && self.edits_to_lose() {
            crate::log::info("edited while the new session was being named: asking");
            self.ask_to_save(PendingAction::Create(Box::new(ns)));
            return;
        }
        intents.push(ns.intent());
    }

    /// What follows once a new session's folder exists (and, for an empty session or
    /// one to copy files into, its file is written and open): copy files in, import, or
    /// save the open session into it. `file` is the new session's file, `name` its
    /// cleaned name. Only starts helper threads; no disk work happens here.
    pub(super) fn start_after_create(
        &mut self,
        then: AfterCreate,
        file: PathBuf,
        name: String,
        wav: bool,
    ) {
        let edits = self.edits_before.take();
        match then {
            // Written and opened already.
            AfterCreate::Empty => {}
            AfterCreate::Assign(p, r, c, Incoming::Files(files)) => {
                // The new session is open by now: the copy starts, and its files are
                // assigned when it is done.
                let dir = file.parent().map(Path::to_path_buf);
                let label = "Copying files into the session…".to_string();
                if let Some(tile) = self.tile_at(p, r, c) {
                    self.when_free(label.clone(), false, Brings::Files, move |core| {
                        core.copy_to_tile(label, dir, tile, files);
                    });
                } else {
                    self.not_brought_in(false);
                }
            }
            AfterCreate::Assign(p, r, c, what) => match self.tile_at(p, r, c) {
                Some(tile) => self.assign_to(tile, what),
                None => self.not_brought(&what),
            },
            AfterCreate::Import(src) => {
                // Those it had before the folder was made, when leaving it was agreed.
                let edits = edits.unwrap_or_else(|| self.lock().edit_count());
                let out = file.clone();
                let control = JobControl {
                    in_bytes: true,
                    ..Default::default()
                };
                let label = format!("Importing {}…", file_name(&src));
                let session = self.lock().session_no();
                let run = move |ctl: &JobControl| {
                    let opts = dta_import::ImportOptions {
                        name: Some(name),
                        control: Some(ctl.import.clone()),
                        ..Default::default()
                    };
                    match dta_import::import_file(&src, &out, &opts, false) {
                        // The session's folder was made for this import (it is refused
                        // unless new or empty), so nothing else goes with it.
                        Err(dta_import::ImportError::Cancelled) => {
                            if let Some(dir) = out.parent() {
                                let _ = std::fs::remove_dir_all(dir);
                            }
                            JobResult::Cancelled
                        }
                        Ok(o) if wav => {
                            let note = linked_note(&o.report);
                            // The Audio files choice made with the new session.
                            let set = bubble_project::io::load(&out)
                                .map_err(|e| e.to_string())
                                .and_then(|mut p| {
                                    p.settings.convert_to_wav = true;
                                    bubble_project::io::save(&mut p, &out)
                                        .map_err(|e| e.to_string())
                                });
                            match set {
                                Ok(()) => JobResult::Imported(out, note),
                                Err(e) => JobResult::Failed(format!(
                                    "Imported {}, but could not set it to convert to WAV:\n{e}",
                                    src.display()
                                )),
                            }
                        }
                        Ok(o) => {
                            let note = linked_note(&o.report);
                            JobResult::Imported(out, note)
                        }
                        Err(e) => {
                            JobResult::Failed(format!("Could not import {}:\n{e}", src.display()))
                        }
                    }
                };
                self.when_free(label.clone(), true, Brings::Else, move |core| {
                    core.start_job_with(label, None, control, run);
                    if let Some(j) = &mut core.job {
                        j.opens = true;
                        // As agreed: an edit made while it waited was not.
                        (j.session, j.edits) = (session, edits);
                    }
                });
            }
            AfterCreate::SaveAs => {
                let n = self.asset_files().len();
                let label = format!("Copying {n} audio file(s) to the new session…");
                self.when_free(label.clone(), false, Brings::Else, move |core| {
                    core.copy_all(label, file);
                });
            }
        }
    }

    /// Copies every audio file of the session, for saving it as `file`.
    fn copy_all(&mut self, label: String, file: PathBuf) {
        let assets = self.asset_files();
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        self.start_job(label, move |ctl| {
            let mut moves = Vec::new();
            let mut errors = Vec::new();
            ctl.set_total(assets.len() as u64);
            for (id, p) in assets {
                if ctl.cancelled() {
                    return JobResult::Cancelled;
                }
                // A copy of the session as it is: every file goes, so the new session
                // never points back at the old one.
                match collect_file(&dir, &p) {
                    Ok(c) => moves.push((id, c)),
                    Err(e) => errors.push(e.to_string()),
                }
                ctl.step();
            }
            JobResult::SavedAs(file, moves, errors)
        });
    }

    /// "Add to Current Session" for a SpotOn session or package: import it on a helper
    /// thread and append its pages.
    pub fn import_into_current(&mut self, path: PathBuf) {
        let label = format!("Importing {}…", file_name(&path));
        self.when_free(label.clone(), false, Brings::Else, move |core| {
            let Some(dir) = core.lock().project_dir() else {
                return;
            };
            let control = JobControl {
                in_bytes: true,
                ..Default::default()
            };
            core.start_job_with(label, None, control, move |ctl| {
                let name = file_name(&path);
                let opts = dta_import::ImportOptions {
                    control: Some(ctl.import.clone()),
                    ..Default::default()
                };
                match dta_import::import_source(&path, &name, &dir, &opts, false) {
                    Ok((project, _report)) => JobResult::Merged(Box::new(project)),
                    Err(dta_import::ImportError::Cancelled) => JobResult::Cancelled,
                    Err(e) => {
                        JobResult::Failed(format!("Could not import {}:\n{e}", path.display()))
                    }
                }
            });
        });
    }
}

fn copying(n: usize) -> String {
    format!("Copying {n} file{} into the session…", if n == 1 { "" } else { "s" })
}

/// Where a pasted tile's file is: only that file will do, not another put in its place
/// since. If it is nowhere, whether there is another one, and what to say.
fn pasted_file(f: &PastedFile) -> Result<&Path, (bool, String)> {
    let mut other = false;
    for p in f.places.iter().filter(|p| p.is_file()) {
        match fingerprint::check(p, f.fingerprint.as_ref()) {
            Ok(Match::Changed) => other = true,
            _ => return Ok(p),
        }
    }
    Err((other, if other { another_file(f) } else { format!("{} is missing", place(f)) }))
}

fn place(f: &PastedFile) -> String {
    f.places.first().map(|p| p.display().to_string()).unwrap_or_default()
}

fn another_file(f: &PastedFile) -> String {
    format!("{} is another file now", place(f))
}

/// The files of `project` to be copied into its folder `dir`. Looks at the disk.
fn outside_files(project: &Project, dir: &Path) -> Vec<(Uuid, PathBuf)> {
    // Test aid: a disk that takes its time to answer.
    if let Some(ms) = std::env::var("BUBBLE_TEST_SLOW_COLLECT_MS").ok().and_then(|v| v.parse().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    // The file of a pasted tile may have been found in the folder, where it was put by
    // hand: it is the session's own from then on.
    let pasted = |id| project.asset(id).is_some_and(|a| a.pasted);
    let outside = |p: &Path| !bubble_project::session::is_inside(p, dir);
    let mut files = bubble_control::asset_files_of(project, Some(dir));
    files.retain(|(id, p)| outside(p) || pasted(*id));
    files
}

/// Copies a file into the session's Audio folder, unless Bubble could not play it
/// (more than 5.1, a format it does not read): that is refused with the reason, and
/// nothing is copied.
fn copy_in(dir: &Path, f: &Path) -> Result<PathBuf, String> {
    let name = f
        .file_name()
        .map_or_else(|| f.display().to_string(), |n| n.to_string_lossy().to_string());
    bubble_engine::loader::check_playable(f).map_err(|e| format!("{name}: {e}"))?;
    collect_file(dir, f).map_err(|e| e.to_string())
}
