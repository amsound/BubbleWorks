//! The control layer.
//!
//! All inputs (pointer, keyboard, MIDI) end up in [`Controller::trigger`] /
//! [`Controller::stop_cart`] and friends, which translate project settings into
//! engine commands. The controller never touches audio-thread state directly: it
//! sends [`EngineCommand`]s and reads [`bubble_engine::EngineStatus`] atomics.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use bubble_engine::loader::SourceInfo;
use bubble_engine::markers::FileSections;
use bubble_engine::{
    CartKey, EndReason, EngineCommand, EngineEvent, EngineHandle, Fade, FadeCurve, Overview,
    PlayParams, SectionPlan, StopOthers, StopTarget, Streamer, VoicePhase, VoiceSection, VoiceView,
    db_to_gain,
};
use bubble_project::{
    Action, AssetMeta, Binding, BindingSource, Cart, Control, DuplicatePolicy,
    AssetRef, ExclusiveGroup, Extra, FadeSpec, Fingerprint, MouseMode, OutroStart, Page, Project, Retrigger, Scope,
    Section, Sections, StopScope, Trim, io as pio, make_asset_ref, output_index, relink,
};
use uuid::Uuid;

use crate::assets::{AssetCache, AssetState, Resolved};
use crate::input::{Hit, InputEvent, TriggerSource, matches, source_from_event};

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("{0}")]
    Load(#[from] pio::LoadError),
    #[error("{0}")]
    Save(#[from] pio::SaveError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Invalid(String),
}

/// A file about to be assigned, looked at off the session's lock
/// ([`Controller::prepare_file`]).
pub struct PreparedFile {
    abs: PathBuf,
    /// The session folder the asset's path was made relative to.
    dir: Option<PathBuf>,
    asset: std::io::Result<AssetRef>,
}

/// A relink worked out off the lock ([`Controller::prepare_relink`]).
pub struct PreparedRelink {
    asset: Uuid,
    file: PathBuf,
    dir: Option<PathBuf>,
    /// The assets pointed at new places, as the copy had them.
    changes: Vec<AssetRef>,
}

/// A file a pasted tile plays that is not in this session's folder: to be copied there
/// (see [`Controller::take_pasted`]).
#[derive(Clone, Debug)]
pub struct PastedFile {
    pub asset: Uuid,
    /// Where it was as the tile was copied, and where else it was last known to be.
    pub places: Vec<PathBuf>,
    /// What it has to be. `None` if nothing is known of that.
    pub fingerprint: Option<Fingerprint>,
}

/// What became of the files of pasted tiles, looked at off the lock.
#[derive(Clone, Debug)]
pub struct Arrived {
    /// Those copied into the session's folder ([`Controller::prepare_moves`]).
    pub moves: PreparedMoves,
    /// Those with another file in their place by now.
    pub others: Vec<Uuid>,
}

/// Files assets are to move to, looked at off the lock ([`Controller::prepare_moves`]).
#[derive(Clone, Debug)]
pub struct PreparedMoves {
    dir: Option<PathBuf>,
    moves: Vec<(Uuid, PathBuf)>,
    refs: HashMap<Uuid, AssetRef>,
    /// The session as the work on the files began ([`Self::made_of`]).
    of: Option<Arc<Project>>,
    /// Those of pasted carts are put in as they arrive ([`Self::collecting`]).
    collecting: bool,
    /// What undo and redo bring back, with the files in it already, and what that was made
    /// with ([`Self::put_in`]).
    steps: Vec<Remade>,
    put: Put,
}

/// The files that go into the states of a session.
#[derive(Clone, Debug, Default)]
struct Put {
    /// In place of the audio an asset has.
    files: HashMap<Uuid, NewFile>,
    /// Copies of the files of pasted carts, for those still waiting for one.
    arrived: HashMap<Uuid, AssetRef>,
}

/// A state of the session, and what is to take its place.
type Remade = (Arc<Project>, Arc<Project>);

/// Puts what was made of each step in its place. Returns those that nothing was
/// made of: they came since. What they all were is freed on a thread of its own: this runs under the lock.
fn put_steps<'a>(
    steps: impl Iterator<Item = &'a mut Arc<Project>>,
    made: Vec<Remade>,
) -> Vec<&'a mut Arc<Project>> {
    let mut left = Vec::new();
    for p in steps {
        match made.iter().find(|(was, _)| Arc::ptr_eq(was, p)) {
            Some((_, now)) => p.clone_from(now),
            None => left.push(p),
        }
    }
    free_apart(made);
    left
}

/// Frees states of the session on a thread of its own: a hundred of them take milliseconds,
/// and neither the lock nor the interface is held for that.
fn free_apart(steps: Vec<Remade>) {
    if !steps.is_empty() {
        let _ = std::thread::Builder::new()
            .name("bubble-free-steps".into())
            .spawn(move || drop(steps));
    }
}

impl PreparedMoves {
    /// The files were made of those `of` had: one whose asset has been given another file
    /// since (Locate) is not used.
    pub fn made_of(mut self, of: Arc<Project>) -> Self {
        self.of = Some(of);
        self
    }

    /// Not needed any more.
    pub fn free(self) {
        free_apart(self.steps);
    }

    /// Puts the files into the session's states ([`Controller::projects_kept`]), `done` of
    /// them converted. Takes no lock: with hundreds of files and a hundred undo steps this
    /// is tens of milliseconds, which a trigger must not wait for.
    pub fn put_in(mut self, kept: Vec<Arc<Project>>, done: &[Conversion]) -> Self {
        let Some((now, steps)) = kept.split_first() else {
            return self;
        };
        self.put = what_goes_in(now, &self, done).0;
        self.remake(steps);
        self
    }

    fn remake(&mut self, steps: &[Arc<Project>]) {
        let remade = |was: &Arc<Project>| {
            let mut p = was.clone();
            put_files_in(&mut p, &self.put);
            (was.clone(), p)
        };
        self.steps = steps.iter().map(remade).collect();
    }

    /// The files were copied from wherever they were into the session's folder, those of
    /// pasted carts too: for [`Controller::collected`].
    pub fn collecting(mut self) -> Self {
        self.collecting = true;
        self
    }

    /// What the file is that `asset` is to move to.
    pub fn fingerprint(&self, asset: Uuid) -> Option<&Fingerprint> {
        self.refs.get(&asset)?.fingerprint.as_ref()
    }

    /// Leaves out the files of `assets`.
    pub fn leave_out(&mut self, assets: &[Uuid]) {
        self.moves.retain(|(id, _)| !assets.contains(id));
        self.refs.retain(|id, _| !assets.contains(id));
    }
}

impl Arrived {
    /// As [`PreparedMoves::put_in`], for [`Controller::arrive`]. The files are looked at
    /// again if the session has moved to another folder.
    pub fn put_in(mut self, dir: Option<&Path>, kept: &[Arc<Project>]) -> Self {
        if self.moves.dir.as_deref() != dir {
            self.moves = Controller::prepare_moves(dir, &self.moves.moves);
        }
        self.moves.put.arrived = self.moves.refs.clone();
        self.moves.remake(kept.get(1..).unwrap_or_default());
        self
    }
}

/// A Save As being made without the session's lock ([`Controller::save_as_plan`]).
pub struct SaveAsPlan {
    snapshot: Arc<Project>,
    old_dir: Option<PathBuf>,
    /// The session's own file when planned, to tell whether it is still the same session.
    old_path: Option<PathBuf>,
    new_dir: PathBuf,
    path: PathBuf,
    /// What undo and redo bring back.
    steps: Vec<Arc<Project>>,
    /// The session as the copying of its files began.
    of: Option<Arc<Project>>,
}

/// A Save As ready to be applied ([`Controller::finish_save_as_written`] or
/// [`Controller::finish_save_as_encoded`]).
pub struct SaveAsDone {
    plan: SaveAsPlan,
    copy: Project,
    /// Assets pointed at files moved into the new session.
    moved: Vec<AssetRef>,
    /// What undo and redo bring back, moved with it.
    steps: Vec<Remade>,
    bytes: Option<Vec<u8>>,
    resolved: Option<Resolved>,
}

impl SaveAsPlan {
    /// As [`PreparedMoves::made_of`], for the files copied along.
    pub fn made_of(mut self, of: Arc<Project>) -> Self {
        self.of = Some(of);
        self
    }

    /// The session as it will be saved: paths rebased to the new folder, named after
    /// the file, and assets in `moves` pointing at their moved copies.
    fn build(&self, moves: &[(Uuid, PathBuf)]) -> Result<(Project, Vec<AssetRef>), ControlError> {
        let mut copy = Project::clone(&self.snapshot);
        bubble_project::resolve::rebase_paths(&mut copy, self.old_dir.as_deref(), &self.new_dir);
        name_after_file(&mut copy, &self.path);
        let of = self.of.as_deref().map(files_by_id);
        let now = files_by_id(&self.snapshot);
        let mut moved = Vec::new();
        for (id, file) in moves {
            if now.get(id).is_some_and(|a| !still_has(of.as_ref(), a)) {
                continue;
            }
            let r = make_asset_ref(Some(&self.new_dir), file)?;
            if let Some(a) = copy.asset_mut(*id) {
                a.path = r.path.clone();
                a.absolute_hint = r.absolute_hint.clone();
                a.pasted = false;
            }
            moved.push(AssetRef { id: *id, ..r });
        }
        Ok((copy, moved))
    }

    /// What undo and redo bring back, moved as [`Self::move_states`] does. Done off the lock.
    fn move_steps(&mut self, moved: &[AssetRef]) -> Vec<Remade> {
        let was = std::mem::take(&mut self.steps);
        let mut now = was.clone();
        self.move_states(now.iter_mut().collect(), moved);
        was.into_iter().zip(now).collect()
    }

    /// States of the session move with a Save As too: only edits are undone, and the
    /// session stays the one that was saved.
    fn move_states(&self, states: Vec<&mut Arc<Project>>, moved: &[AssetRef]) {
        // They have nearly all the same files: each path is worked out once.
        let mut paths: HashMap<String, Option<String>> = HashMap::new();
        let moved: HashMap<Uuid, &AssetRef> = moved.iter().map(|r| (r.id, r)).collect();
        let before = files_by_id(&self.snapshot);
        for p in states {
            let p = Arc::make_mut(p);
            name_after_file(p, &self.path);
            for a in &mut p.assets {
                if let (Some(was), Some(r)) = (before.get(&a.id), moved.get(&a.id))
                    && same_source(a, was)
                {
                    a.path.clone_from(&r.path);
                    a.absolute_hint.clone_from(&r.absolute_hint);
                    a.pasted = false;
                    continue;
                }
                let path = paths.entry(a.path.clone()).or_insert_with_key(|path| {
                    let old = self.old_dir.as_deref();
                    bubble_project::resolve::rebased(path, old, &self.new_dir)
                });
                if let Some(path) = path {
                    a.path.clone_from(path);
                }
            }
        }
    }

    /// Writes the new file. Takes no lock.
    pub fn write(mut self) -> Result<SaveAsDone, ControlError> {
        let (mut copy, moved) = self.build(&[])?;
        let steps = self.move_steps(&moved);
        pio::save(&mut copy, &self.path)?;
        Ok(SaveAsDone {
            plan: self,
            copy,
            moved,
            steps,
            bytes: None,
            resolved: None,
        })
    }

    /// Makes the new file's bytes (the caller writes them) and looks up where its
    /// assets are, so that arming them again later does not touch the disk under the
    /// lock. Takes no lock.
    pub fn encode(mut self, moves: &[(Uuid, PathBuf)]) -> Result<SaveAsDone, ControlError> {
        let (mut copy, moved) = self.build(moves)?;
        let steps = self.move_steps(&moved);
        let bytes = pio::encode_for_save(&mut copy)?;
        let resolved = crate::assets::resolve_all(&copy, Some(&self.new_dir));
        Ok(SaveAsDone {
            plan: self,
            copy,
            moved,
            steps,
            bytes: Some(bytes),
            resolved: Some(resolved),
        })
    }
}

/// What the UI should show for a cart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CartState {
    /// No audio assigned.
    #[default]
    Empty,
    Loading,
    Missing,
    Error,
    Ready,
    Playing,
    Stopping,
}

/// An asset converted to WAV (see [`Controller::apply_conversions`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversion {
    pub asset: Uuid,
    /// The converted file.
    pub file: PathBuf,
    /// Sample rate of the file it replaces.
    pub from_rate: u32,
    pub to_rate: u32,
}

/// Where an output (A, B, …) plays: an engine (device) and a channel range on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    /// Index into the engines passed to [`Controller::attach_outputs`].
    pub engine: usize,
    /// First device channel (0-based).
    pub offset: u16,
    /// 1 (mono), 2 (stereo) or 6 (5.1).
    pub channels: u16,
}

/// Each channel of engine `engine`'s device: which output's limiter it belongs to
/// (1, 2, … in route order; 0 for channels no output uses). Outputs sharing channels
/// (several on the stand-in) share the first one's.
fn limiter_groups(routes: &[Route], engine: usize) -> [u8; bubble_engine::LIMIT_CHANNELS] {
    let mut groups = [0u8; bubble_engine::LIMIT_CHANNELS];
    let mut next = 1u8;
    for r in routes.iter().filter(|r| r.engine == engine) {
        let span = r.offset as usize..(r.offset + r.channels) as usize;
        let span = span.start.min(groups.len())..span.end.min(groups.len());
        if groups[span.clone()].iter().all(|g| *g == 0) && !span.is_empty() {
            groups[span].fill(next);
            next = next.saturating_add(1).min(bubble_engine::LIMIT_CHANNELS as u8 - 1);
        }
    }
    groups
}

impl Route {
    /// An output with nowhere safe to play: its carts are refused rather than heard
    /// on another output's channels.
    pub const SILENT: Route = Route {
        engine: usize::MAX,
        offset: 0,
        channels: 2,
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CartRuntime {
    pub state: CartState,
    pub voices: u32,
    pub looping: bool,
    /// 0…1 through the In–Out range of the most recent voice.
    pub progress: f32,
    pub elapsed_s: f32,
    pub remaining_s: f32,
    pub duration_s: f32,
    /// The file on disk differs from the stored fingerprint.
    pub changed: bool,
    /// Current playback speed of the most recent voice (1 = normal).
    pub speed: f32,
    /// The speed bar's `x0` is slowing or has halted this cart.
    pub slowed: bool,
    /// The part of a cart in sections the most recent voice plays.
    pub section: VoiceSection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Primary,
    Secondary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogKind {
    Started(TriggerSource),
    Ended(EndReason),
    Ignored,
    Rejected(String),
    Info(String),
    /// Audio went missing for a moment: what ran short, and how much was lost.
    Dropout(String),
    /// A new voice carries on a play (a seek in Cart Setup); not shown on its own.
    Continued,
    /// The voice's output device went (unplugged) and did not come back when the
    /// outputs were reopened: its play ended there, though the engine never said so.
    OutputLost,
}

/// The latest play started: when, the tile's label and its file's name.
#[derive(Clone, Debug)]
pub struct LastStart {
    pub at: std::time::Instant,
    pub label: String,
    pub file: String,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub time: SystemTime,
    pub cart: Option<Uuid>,
    pub label: String,
    pub kind: LogKind,
    /// The engine's voice for a start (once the engine has started it), an end, or a
    /// voice carrying on another's play (a seek): pairs each play's start and end.
    pub voice: Option<u64>,
    /// What triggered a cart that was refused (a start carries its own in `Started`).
    pub source: Option<TriggerSource>,
    /// The key or MIDI message that started or was refused ("F7"), as it was then.
    pub input: Option<String>,
}

/// Whether a command stops sound (it is then kept and retried if the ring is full).
fn is_stop(cmd: &EngineCommand) -> bool {
    matches!(cmd, EngineCommand::Stop { .. } | EngineCommand::Kill { .. })
}

/// Whether a command says where a tile is now, for the stops after it (it is then kept
/// in their order when the ring is full).
fn is_place(cmd: &EngineCommand) -> bool {
    matches!(cmd, EngineCommand::SetPage { .. } | EngineCommand::SetGroup { .. })
}

/// The tag of a page that is not there: no voice has it.
const NO_PAGE: u32 = u32::MAX;

/// Where a tile is, in the numbers the engine knows (`Controller::tags`).
#[derive(Clone, Copy, PartialEq)]
struct Place {
    page: u32,
    /// 0 = none.
    group: u32,
}

/// Entries the playout log keeps; older ones go.
pub const LOG_CAPACITY: usize = 2000;

/// Pending "learn" request: the next input becomes a binding for this cart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Learn {
    pub cart: Uuid,
    pub action: Action,
}

pub struct Controller {
    // Shared, copied on write: a snapshot takes a reference instead of copying the
    // whole session while the lock is held (the hot-key thread waits on that lock).
    project: Arc<Project>,
    path: Option<PathBuf>,
    dirty: bool,
    edits: u64,
    /// One engine per output device; empty without audio.
    engines: Vec<EngineHandle>,
    /// Each engine's lasting id (same order as `engines`): what tells a voice apart in
    /// the playout log. A stream kept when outputs are reopened keeps its id although its
    /// place in `engines` may change (a device back ahead of it), so a play that runs on
    /// through the reopening still pairs its start with its end.
    engine_ids: Vec<u64>,
    /// The ids of engines last detached, by their status (a kept stream is attached
    /// again), and the next new id.
    detached_ids: Vec<(Arc<bubble_engine::EngineStatus>, u64)>,
    /// Stops still waiting for room on detached engines, by engine id: sent once the
    /// same engine is attached again (a reopen that keeps it), dropped otherwise.
    detached_stops: Vec<(u64, EngineCommand)>,
    next_engine_id: u64,
    /// Output letter (index) → where it plays.
    routes: Vec<Route>,
    assets: AssetCache,
    /// Files already looked up, for the next re-arm.
    resolved: Option<Resolved>,
    /// Disk reader for streamed assets (shared by every output device).
    streamer: Streamer,
    keys: HashMap<Uuid, CartKey>,
    by_key: HashMap<u32, Uuid>,
    next_key: u32,
    /// The numbers the engine knows pages and groups by, for as long as Bubble runs: the
    /// position of one changes when others are moved or deleted, its number never does.
    tags: HashMap<Uuid, u32>,
    /// Where each cart's tile was when the engine was last told: as it was played, or
    /// since (`follow_tiles`).
    places: HashMap<CartKey, Place>,
    current_page: usize,
    log: VecDeque<LogEntry>,
    log_total: u64,
    /// Carts sent a Play in the last moments: the engine's status may not show them
    /// yet when an undo takes them away (`stop_orphans`).
    recent_plays: Vec<(Uuid, std::time::Instant)>,
    /// The file each cart last started to play, and its sample rate: the cart may have been
    /// given another since.
    started_with: HashMap<Uuid, (AssetRef, u32)>,
    /// The latest play started, for matching a dropout to what was heard.
    last_start: Option<LastStart>,
    /// The key or MIDI message being handled (see `handle_input`), for the log.
    input_name: Option<String>,
    log_rev: u64,
    learn: Option<Learn>,
    /// Carts slowed (or halted) by the speed bar's `x0`.
    slowed: std::collections::HashSet<Uuid>,
    /// Round-robin cursor for overlapped bindings.
    overlap_cursor: HashMap<String, usize>,
    // Shared with the project they were taken from until it is next changed.
    undo: Vec<Arc<Project>>,
    /// How many steps have made room for newer ones, ever.
    undo_dropped: u64,
    redo: Vec<Arc<Project>>,
    /// Key and time of the last checkpoint, for coalescing rapid edits.
    last_checkpoint: Option<(String, std::time::Instant)>,
    /// The triggers of the cut carts pasted, while they are on a clipboard (see
    /// [`CartClip`]).
    gave: Vec<Weak<Mutex<HashMap<Uuid, Given>>>>,
    /// How many edits there were when the session was last saved.
    saved_edits: u64,
    batch: bool,
    /// Which project this is of those that have come in (see [`Controller::session_no`]),
    /// and how many there have been.
    session_no: u64,
    /// The files converted, oldest first: a tile being edited or copied meanwhile has its
    /// points still counted in the file from before ([`Self::rates_since`]).
    converted: Vec<NewFile>,
    /// See [`Self::steps_put_in_late`].
    steps_late: usize,
    /// See [`Controller::kept_at`].
    kept_at: Option<PathBuf>,
    /// See [`Controller::autosaved_at`].
    autosaved_at: Option<(PathBuf, PathBuf)>,
    /// The edit count up to which every change since it came in is Bubble's own.
    own_edits: u64,
    /// Files of carts pasted from another session, not copied into this one yet.
    pasted: Vec<PastedFile>,
    sessions: u64,
    machine: Machine,
    /// Stops (stop cart, page, all, fades, kills) an engine's full command ring turned
    /// away, as (engine index, command), oldest first. They are sent again, ahead of
    /// anything new, as soon as there is room (see `flush_deferred`). Plays are never
    /// kept here: a trigger that could not start must not start late.
    deferred_stops: Vec<(usize, EngineCommand)>,
    /// The output being tested from Settings (D-75), if any.
    test: Option<OutputTest>,
    /// Step to next (D-77): the tile number the border is at, per page (Active page)
    /// or for the range (`usize::MAX`). Not saved: it starts at the first tile.
    step_pos: HashMap<usize, u32>,
    /// Step to next's Play or Reset waiting for a key or note, and why the last one
    /// was refused.
    step_learn: Option<StepTrigger>,
    step_refused: Option<String>,
    /// Show mode: Step to next's Play and Reset work only then (Edit mode ignores them).
    step_show: bool,
}

/// Step to next's two triggers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepTrigger {
    Play,
    Reset,
}

/// A tile Step to next can play: its number, page and cart.
#[derive(Clone, Copy, Debug, PartialEq)]
struct StepTile {
    number: u32,
    page: usize,
    cart: Uuid,
}

/// An output test: which output, what it plays, and its muted channels.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputTest {
    pub output: usize,
    pub signal: bubble_engine::TestSignal,
    pub muted: Vec<bool>,
    pub started: std::time::Instant,
}

/// The test's voices, one per channel: keys no cart is ever given.
const TEST_KEY: u32 = u32::MAX - 16;

/// Settings that belong to this machine rather than the session (Bubble's
/// preferences): what the room's outputs need, and how the operator clicks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Machine {
    /// Attenuation of everything Bubble plays (dB).
    pub output_level_db: f32,
    pub limiter: bool,
    pub mouse_mode: MouseMode,
}

impl Default for Machine {
    fn default() -> Self {
        Machine {
            output_level_db: bubble_project::DEFAULT_MASTER_GAIN_DB,
            limiter: true,
            mouse_mode: MouseMode::Toggle,
        }
    }
}

const UNDO_DEPTH: usize = 100;

/// The undo and redo steps of a session that was replaced
/// (see [`Controller::replace_project`]).
#[derive(Default)]
pub struct History {
    undo: Vec<Arc<Project>>,
    redo: Vec<Arc<Project>>,
    session_no: u64,
    kept_at: Option<PathBuf>,
    autosaved_at: Option<(PathBuf, PathBuf)>,
}

impl History {
    /// Every state in it: the files any of them uses may be needed again.
    pub fn projects(&self) -> impl Iterator<Item = &Arc<Project>> {
        self.undo.iter().chain(&self.redo)
    }

    /// The number of the session it belongs to (see [`Controller::session_no`]).
    pub fn session_no(&self) -> u64 {
        self.session_no
    }
}

impl Drop for History {
    /// Freed on a thread of its own: up to 100 sessions, and mostly let go under the
    /// session's lock, which a trigger must not wait for.
    fn drop(&mut self) {
        let old = (std::mem::take(&mut self.undo), std::mem::take(&mut self.redo));
        if old.0.len() + old.1.len() > 0 {
            let _ = std::thread::Builder::new()
                .name("bubble-free-undo".into())
                .spawn(move || drop(old));
        }
    }
}
const COALESCE: std::time::Duration = std::time::Duration::from_millis(1000);

/// The cart that a cut cart's trigger came back on, and the session it is in.
#[derive(Clone, Copy, Debug)]
struct Given {
    session: Uuid,
    cart: Uuid,
    binding: Uuid,
    /// Which edit of the session that paste was.
    edits: u64,
    /// Its session went without it: undone, deleted or not saved.
    free: bool,
}

type GivenTriggers = Arc<Mutex<HashMap<Uuid, Given>>>;

impl Given {
    /// Whether that cart has it still, with `p` open.
    fn holds(&self, p: &Project) -> bool {
        let has = |b: &Binding| b.id == self.binding && b.targets.contains(&self.cart);
        if self.session != p.id {
            return !self.free;
        }
        p.cart(self.cart).is_some() && p.bindings.iter().any(has)
    }
}

/// A copied cart: its settings plus the asset it plays.
#[derive(Clone, Debug)]
pub struct CartClip {
    pub cart: Cart,
    pub asset: Option<AssetRef>,
    /// A cut cart's own triggers (hot keys, MIDI), each aimed at it alone, which its
    /// paste takes back. Empty for a copy: a pasted copy never takes the original's.
    pub bindings: Vec<bubble_project::Binding>,
    /// Which pasted cart has each of them, whichever copy of this clip it came from: a
    /// trigger comes back once, and again if that paste is undone.
    given: GivenTriggers,
    /// The other carts each of them also played when it was cut.
    shared: Vec<(Uuid, Vec<Uuid>)>,
    pub from: ClipFrom,
}

/// Where a cart was copied: it may be pasted into another session.
#[derive(Clone, Debug)]
pub struct ClipFrom {
    /// That session, while it stays open (see [`Controller::session_no`]), and its folder.
    session: u64,
    dir: Option<PathBuf>,
    /// The cart's audio file.
    file: Option<PathBuf>,
    /// What that is, where the session does not say so (it had been replaced already).
    is: Option<Fingerprint>,
}

/// Which carts "Reassign Outputs" changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReassignScope {
    All,
    Page(usize),
    Group(Uuid),
    /// Buttons `first..=last` on a page, by the numbers on their tiles (which count on
    /// from the pages before, `Project::cell_number`).
    Buttons {
        page: usize,
        first: u32,
        last: u32,
    },
}

/// A copied page: its layout and carts (with their audio references).
#[derive(Clone, Debug)]
pub struct PageClip {
    pub name: String,
    pub rows: u16,
    pub cols: u16,
    pub carts: Vec<(u16, u16, CartClip)>,
}

/// Which attributes "Paste Attributes" copies (REF "Paste Special").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttrSet {
    pub gain: bool,
    pub pan: bool,
    pub fades: bool,
    pub colour: bool,
    pub looping: bool,
    pub behaviour: bool,
}

impl AttrSet {
    pub const ALL: AttrSet = AttrSet {
        gain: true,
        pan: true,
        fades: true,
        colour: true,
        looping: true,
        behaviour: true,
    };
}

impl Controller {
    pub fn new(project: Project, path: Option<PathBuf>) -> Self {
        let mut c = Controller {
            project: Arc::new(project),
            path,
            dirty: false,
            edits: 0,
            engines: Vec::new(),
            engine_ids: Vec::new(),
            detached_ids: Vec::new(),
            detached_stops: Vec::new(),
            next_engine_id: 0,
            routes: Vec::new(),
            assets: AssetCache::new(),
            resolved: None,
            streamer: Streamer::new(),
            keys: HashMap::new(),
            by_key: HashMap::new(),
            next_key: 1,
            tags: HashMap::new(),
            places: HashMap::new(),
            current_page: 0,
            log: VecDeque::new(),
            log_total: 0,
            recent_plays: Vec::new(),
            started_with: HashMap::new(),
            last_start: None,
            input_name: None,
            log_rev: 0,
            learn: None,
            slowed: Default::default(),
            overlap_cursor: HashMap::new(),
            undo: Vec::new(),
            undo_dropped: 0,
            redo: Vec::new(),
            last_checkpoint: None,
            gave: Vec::new(),
            saved_edits: 0,
            session_no: 0,
            converted: Vec::new(),
            steps_late: 0,
            kept_at: None,
            autosaved_at: None,
            own_edits: 0,
            pasted: Vec::new(),
            sessions: 0,
            batch: false,
            machine: Machine::default(),
            deferred_stops: Vec::new(),
            test: None,
            step_pos: HashMap::new(),
            step_learn: None,
            step_refused: None,
            step_show: true,
        };
        c.rebuild_keys();
        c
    }

    /// A new project. It starts with no key or MIDI bindings: no key (Escape included)
    /// does anything until the user assigns it to a cart.
    pub fn new_project(name: &str) -> Project {
        Project::new(name)
    }

    // ----- project / file -------------------------------------------------

    pub fn project(&self) -> &Project {
        &self.project
    }

    /// The project, shared: no copy is made until either side changes it.
    pub fn project_shared(&self) -> Arc<Project> {
        Arc::clone(&self.project)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The session now and every state undo or redo could bring back (shared, not
    /// copied): the files any of them uses are still in use.
    pub fn projects_kept(&self) -> Vec<Arc<Project>> {
        let mut v = Vec::with_capacity(1 + self.undo.len() + self.redo.len());
        v.push(self.project.clone());
        v.extend(self.undo.iter().cloned());
        v.extend(self.redo.iter().cloned());
        v
    }

    pub fn project_dir(&self) -> Option<PathBuf> {
        self.path
            .as_ref()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Marks the project as having unsaved changes (e.g. after restoring an autosave).
    pub fn set_dirty(&mut self) {
        self.mark_dirty();
    }

    /// Counts edits, so an autosave can tell when there is something new to keep.
    pub fn edit_count(&self) -> u64 {
        self.edits
    }

    /// Another project comes in (New, Open, a restored backup): stops audio and re-arms
    /// all assets. Undo and redo start empty: their steps are whole sessions, and one of
    /// the old session's would put it back under the new one's name and file. Returns the
    /// old session's, for [`Self::put_back`] if the change is called off.
    pub fn replace_project(&mut self, mut project: Project, path: Option<PathBuf>) -> History {
        let dir = path.as_deref().and_then(Path::parent);
        let paths = bubble_project::Resolver::from_search_paths(dir, &[]);
        for a in project.assets.iter_mut().filter(|a| a.pasted) {
            a.pasted = paths.is_to_be_copied(a);
        }
        self.sessions += 1;
        let no = self.sessions;
        self.bring_in(Arc::new(project), path, no)
    }

    /// The session from before a load that was cancelled comes back, never having been
    /// left: with its own undo and redo, and edits still on their way to it are its own.
    pub fn put_back(&mut self, project: Arc<Project>, path: Option<PathBuf>, mut old: History) {
        self.bring_in(project, path, old.session_no);
        self.undo = std::mem::take(&mut old.undo);
        self.redo = std::mem::take(&mut old.redo);
        self.kept_at = old.kept_at.take();
        self.autosaved_at = old.autosaved_at.take();
    }

    /// The recovery file an untitled session came from. It holds the only copy of its work
    /// until that is saved, so later autosaves go there too.
    pub fn kept_at(&self) -> Option<&Path> {
        self.kept_at.as_deref()
    }

    pub fn set_kept_at(&mut self, file: PathBuf) {
        self.kept_at = Some(file);
    }

    /// Where a session with a file is autosaved if not in the usual place, because unsaved
    /// work from before a crash is there: the session's file, and that of the autosave.
    pub fn autosaved_at(&self) -> Option<(&Path, &Path)> {
        self.autosaved_at.as_ref().map(|(s, a)| (s.as_path(), a.as_path()))
    }

    pub fn set_autosaved_at(&mut self, at: Option<(PathBuf, PathBuf)>) {
        self.autosaved_at = at;
    }

    /// Whether there is an unsaved change that Bubble did not make by itself.
    pub fn changed_by_hand(&self) -> bool {
        self.dirty && self.edits != self.own_edits
    }

    /// The changes since `by_hand` was looked at (see [`Self::changed_by_hand`]) are
    /// Bubble's own: files collected or converted as it opened, made again if they are lost.
    pub fn changed_by_itself(&mut self, by_hand: bool) {
        if !by_hand {
            self.own_edits = self.edits;
        }
    }

    /// Changes whenever another project comes in, which the session's id and file do not
    /// tell: a restored backup has the same. For work done elsewhere to know whether the
    /// session it was made for is still there.
    pub fn session_no(&self) -> u64 {
        self.session_no
    }

    fn bring_in(&mut self, project: Arc<Project>, path: Option<PathBuf>, no: u64) -> History {
        self.stop_all(false);
        self.leave_given();
        let old = History {
            undo: std::mem::take(&mut self.undo),
            redo: std::mem::take(&mut self.redo),
            session_no: std::mem::replace(&mut self.session_no, no),
            kept_at: self.kept_at.take(),
            autosaved_at: self.autosaved_at.clone(),
        };
        self.own_edits = self.edits;
        self.pasted.clear();
        // The same session in another version: what was protected still is.
        if self.autosaved_at.as_ref().is_some_and(|(s, _)| Some(s) != path.as_ref()) {
            self.autosaved_at = None;
        }
        // The first edit is a step of its own, however soon it comes.
        self.last_checkpoint = None;
        self.batch = false;
        self.recent_plays.clear();
        self.started_with.clear();
        self.slowed.clear();
        self.overlap_cursor.clear();
        self.project = project;
        self.path = path;
        self.dirty = false;
        self.current_page = 0;
        self.learn = None;
        self.step_learn = None;
        self.step_refused = None;
        self.step_pos.clear();
        self.rebuild_keys();
        self.rearm();
        self.info(format!("Opened \u{201c}{}\u{201d}", self.project.name));
        old
    }

    /// Files looked up off the lock, for the next re-arm: so that replacing the project
    /// or changing the rate does not look at the disk while triggers wait.
    pub fn use_resolved(&mut self, resolved: Resolved) {
        self.resolved = Some(resolved);
    }

    /// The last long file that could not be read since the last call.
    pub fn take_read_failure(&self) -> Option<String> {
        self.streamer.take_read_failure()
    }

    /// The asset playing from this very file, with the path the session has for it.
    pub fn asset_at(&self, file: &Path) -> Option<(Uuid, String)> {
        let mut all = self.project.assets.iter();
        all.find(|a| self.assets.found_at(a.id) == Some(file)).map(|a| (a.id, a.path.clone()))
    }

    /// The last audio file to finish loading.
    pub fn last_loaded_file(&self) -> Option<PathBuf> {
        self.assets.last_loaded().map(Path::to_path_buf)
    }

    /// The rate audio is prepared at.
    pub fn prepared_rate(&self) -> u32 {
        self.assets.rate()
    }

    pub fn open(&mut self, path: &Path) -> Result<(), ControlError> {
        let p = pio::load(path)?;
        self.replace_project(p, Some(path.to_path_buf()));
        Ok(())
    }

    /// The session's file has it as it is now, or is about to.
    fn now_saved(&mut self) {
        self.dirty = false;
        self.saved_edits = self.edits;
    }

    /// The session is about to go: which of the triggers of cut carts pasted into it are
    /// free again. Whether it is saved is known only now.
    fn leave_given(&mut self) {
        self.gave.retain(|g| g.strong_count() > 0);
        for gave in self.gave.iter().filter_map(Weak::upgrade) {
            let mut gave = gave.lock().unwrap_or_else(|e| e.into_inner());
            for g in gave.values_mut().filter(|g| g.session == self.project.id) {
                // What is not saved goes. If an older state is in the file, the cart may be
                // in that, whatever became of it since.
                g.free = match self.dirty {
                    true => g.edits > self.saved_edits,
                    false => !g.holds(&self.project),
                };
            }
        }
    }

    /// Saves to the current path. Fails if the project has never been saved.
    pub fn save(&mut self) -> Result<(), ControlError> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| ControlError::Invalid("project has no file yet".into()))?;
        pio::save(Arc::make_mut(&mut self.project), &path)?;
        self.now_saved();
        self.info(format!("Saved {}", path.display()));
        Ok(())
    }

    /// Starts a save done elsewhere: the file's path and bytes, without touching the
    /// disk. The session counts as saved from now, so an edit made while the file is
    /// being written still counts as unsaved; [`Self::save_finished`] says how it went.
    ///
    /// Turns the session into text while holding the lock; the app uses
    /// [`Self::begin_save_shared`] and [`Self::encode_snapshot`] to do that elsewhere.
    pub fn begin_save(&mut self) -> Result<(PathBuf, Vec<u8>), ControlError> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| ControlError::Invalid("project has no file yet".into()))?;
        let bytes = pio::encode_for_save(Arc::make_mut(&mut self.project))?;
        self.now_saved();
        Ok((path, bytes))
    }

    /// As [`Self::begin_save`], but hands back the session itself, shared, to be turned
    /// into bytes by [`Self::encode_snapshot`] after the lock is let go: a large session
    /// takes a while to encode, and a hot key or MIDI trigger must not wait for it. If
    /// encoding fails, tell [`Self::save_finished`] so the session counts as unsaved.
    pub fn begin_save_shared(&mut self) -> Result<(PathBuf, Arc<Project>), ControlError> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| ControlError::Invalid("project has no file yet".into()))?;
        self.now_saved();
        Ok((path, Arc::clone(&self.project)))
    }

    /// The bytes of a save for a session taken with [`Self::begin_save_shared`]. Needs no
    /// lock; works on a copy.
    pub fn encode_snapshot(project: &Project) -> Result<Vec<u8>, ControlError> {
        let mut copy = project.clone();
        Ok(pio::encode_for_save(&mut copy)?)
    }

    /// A save from [`Self::begin_save`] has ended. If it failed, the session is unsaved.
    pub fn save_finished(&mut self, path: &Path, ok: bool) {
        if ok {
            self.info(format!("Saved {}", path.display()));
        } else if self.path.as_deref() == Some(path) {
            self.mark_dirty();
        }
    }

    /// Saves to a new location, rewriting asset paths relative to it.
    pub fn save_as(&mut self, path: &Path) -> Result<(), ControlError> {
        let done = self.save_as_plan(path)?.write()?;
        self.finish_save_as_written(done);
        Ok(())
    }

    /// The first step of a Save As done without the lock: what is needed to prepare the
    /// copy, taken quickly. Then [`SaveAsPlan::write`] or [`SaveAsPlan::encode`] off the
    /// lock, and a `finish_save_as_*` under it.
    pub fn save_as_plan(&self, path: &Path) -> Result<SaveAsPlan, ControlError> {
        Ok(SaveAsPlan {
            snapshot: Arc::clone(&self.project),
            old_dir: self.project_dir(),
            old_path: self.path.clone(),
            new_dir: std::path::absolute(path.parent().unwrap_or(Path::new(".")))?,
            path: path.to_path_buf(),
            steps: self.undo.iter().chain(&self.redo).cloned().collect(),
            of: None,
        })
    }

    /// Moves the session over to the file [`SaveAsPlan::write`] wrote.
    pub fn finish_save_as_written(&mut self, done: SaveAsDone) {
        let path = done.plan.path.clone();
        self.install_save_as(done);
        self.info(format!("Saved {}", path.display()));
    }

    /// Moves the session over to the file whose bytes [`SaveAsPlan::encode`] made (the
    /// caller writes them); returns the bytes. Assets are armed again from the files
    /// looked up off the lock.
    pub fn finish_save_as_encoded(&mut self, mut done: SaveAsDone) -> Vec<u8> {
        let bytes = done.bytes.take().unwrap_or_default();
        let resolved = done.resolved.take();
        // Only a session that took the new file is armed again, and only with lookups
        // made for it.
        if self.install_save_as(done) {
            if let Some(r) = resolved {
                self.use_resolved(r);
            }
            self.rearm();
        }
        bytes
    }

    /// Takes the prepared copy as the session. If the session was edited since the plan
    /// was made (rare: a MIDI learn, say), the live one stays, with the new location's
    /// paths put on it, and counts as unsaved: the file lacks those edits.
    fn install_save_as(&mut self, done: SaveAsDone) -> bool {
        let SaveAsDone {
            plan,
            copy,
            moved,
            steps,
            ..
        } = done;
        let ours = Arc::ptr_eq(&self.project, &plan.snapshot)
            || self.path == plan.old_path && self.project.id == plan.snapshot.id;
        if !ours {
            // Another session was opened since: it is none of this file's business. The
            // file stands on its own; the live session keeps its own path and state.
            free_apart(steps);
            return false;
        }
        let left = put_steps(self.undo.iter_mut().chain(&mut self.redo), steps);
        self.steps_late += left.len();
        plan.move_states(left, &moved);
        if Arc::ptr_eq(&self.project, &plan.snapshot) {
            self.project = Arc::new(copy);
            self.now_saved();
        } else {
            let live = Arc::make_mut(&mut self.project);
            bubble_project::resolve::rebase_paths(live, plan.old_dir.as_deref(), &plan.new_dir);
            name_after_file(live, &plan.path);
            for r in moved {
                if let Some(a) = live.asset_mut(r.id) {
                    a.path = r.path;
                    a.absolute_hint = r.absolute_hint;
                    a.pasted = false;
                }
            }
            self.now_saved();
            self.mark_dirty();
        }
        self.path = Some(plan.path);
        true
    }

    // ----- engine ---------------------------------------------------------

    /// Connects one engine as output A (stereo, channels 1–2).
    pub fn attach_engine(&mut self, handle: EngineHandle) {
        self.attach_outputs(
            vec![handle],
            vec![Route {
                engine: 0,
                offset: 0,
                channels: 2,
            }],
        );
    }

    /// Connects one engine per device and the routes for outputs A, B, … All engines
    /// must run at the same sample rate (assets are prepared once, at that rate).
    pub fn attach_outputs(&mut self, engines: Vec<EngineHandle>, routes: Vec<Route>) {
        // New engines: the old test's voices went with the old ones.
        self.test = None;
        debug_assert!(
            engines
                .windows(2)
                .all(|w| w[0].status().sample_rate() == w[1].status().sample_rate()),
            "all output devices must share one sample rate"
        );
        // Stops kept for engines that are gone mean nothing to the new ones; those for
        // an engine kept through the reopen still have to reach it.
        self.deferred_stops.clear();
        let known = std::mem::take(&mut self.detached_ids);
        let waiting = std::mem::take(&mut self.detached_stops);
        let before: Vec<u64> = known.iter().map(|(_, id)| *id).collect();
        self.engine_ids = engines
            .iter()
            .map(|e| {
                known
                    .iter()
                    .find(|(s, _)| Arc::ptr_eq(s, e.status()))
                    .map(|(_, id)| *id)
                    .unwrap_or_else(|| {
                        self.next_engine_id += 1;
                        self.next_engine_id
                    })
            })
            .collect();
        self.engines = engines;
        self.routes = routes;
        self.deferred_stops = waiting
            .into_iter()
            .filter_map(|(id, cmd)| {
                self.engine_ids
                    .iter()
                    .position(|e| *e == id)
                    .map(|i| (i, cmd))
            })
            .collect();
        let gone: Vec<u64> = before
            .into_iter()
            .filter(|id| !self.engine_ids.contains(id))
            .collect();
        self.log_lost_plays(&gone);
        // An engine kept from before may still loop a test started meanwhile: end it
        // (only where one sounds: the command ring has no room to spare).
        for e in 0..self.engines.len() {
            let mut keys = Vec::new();
            self.engines[e].status().for_each_voice(|v| {
                if v.cart.0 >= TEST_KEY && !keys.contains(&v.cart) {
                    keys.push(v.cart);
                }
            });
            for k in keys {
                self.send_to(e, EngineCommand::Kill { target: StopTarget::Cart(k) });
            }
        }
        let rate = self.rate();
        self.apply_master();
        if rate > 0 && self.assets.rate() != rate {
            self.rearm();
        }
    }

    /// Plays still open on engines that are gone (their device unplugged and not back):
    /// their end goes in the log, so the Playout Log no longer shows them playing.
    fn log_lost_plays(&mut self, gone: &[u64]) {
        if gone.is_empty() {
            return;
        }
        let ended: std::collections::HashSet<u64> = self
            .log
            .iter()
            .filter(|e| matches!(e.kind, LogKind::Ended(_) | LogKind::OutputLost))
            .filter_map(|e| e.voice)
            .collect();
        let open: Vec<(Option<Uuid>, String, u64)> = self
            .log
            .iter()
            .filter(|e| matches!(e.kind, LogKind::Started(_) | LogKind::Continued))
            .filter_map(|e| e.voice.map(|v| (e.cart, e.label.clone(), v)))
            .filter(|(_, _, v)| gone.contains(&(v >> 48)) && !ended.contains(v))
            .collect();
        for (cart, label, v) in open {
            self.log_push(cart, label, LogKind::OutputLost);
            if let Some(e) = self.log.back_mut() {
                e.voice = Some(v);
            }
        }
    }

    /// Disconnects every engine (the caller drops the streams).
    pub fn detach_engines(&mut self) -> Vec<EngineHandle> {
        self.routes.clear();
        let ids = &self.engine_ids;
        let waiting: Vec<(u64, EngineCommand)> = std::mem::take(&mut self.deferred_stops)
            .into_iter()
            .filter_map(|(e, cmd)| ids.get(e).map(|id| (*id, cmd)))
            .collect();
        if !waiting.is_empty() {
            self.detached_stops = waiting;
        }
        // Already detached (a reopen detaches first, then again before attaching):
        // the ids of the engines detached before are kept, so the plays on them can
        // still be ended in the log when the outputs come back without them.
        if self.engines.is_empty() {
            return Vec::new();
        }
        let ids = std::mem::take(&mut self.engine_ids);
        let engines = std::mem::take(&mut self.engines);
        self.detached_ids = engines
            .iter()
            .zip(ids)
            .map(|(e, id)| (e.status().clone(), id))
            .collect();
        engines
    }

    /// The first engine (output A's device), for diagnostics.
    pub fn engine(&self) -> Option<&EngineHandle> {
        self.engines.first()
    }

    pub fn engines(&self) -> &[EngineHandle] {
        &self.engines
    }

    /// Where outputs A, B, … play now.
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }

    /// New routes on the engines attached now (while devices are being reopened, so
    /// a trigger never plays where its output no longer is), with each output's own
    /// limiter.
    pub fn set_routes(&mut self, routes: Vec<Route>) {
        // A test belongs to the routes it started on.
        self.stop_output_test();
        self.routes = routes;
        for e in 0..self.engines.len() {
            let groups = limiter_groups(&self.routes, e);
            self.send_to(e, EngineCommand::SetLimiterGroups { groups });
        }
    }

    /// Number of outputs (A, B, …) currently available.
    pub fn output_count(&self) -> usize {
        self.routes.len()
    }

    fn rate(&self) -> u32 {
        self.engines.first().map_or(0, |e| e.status().sample_rate())
    }

    /// Where a cart plays: its output letter's route, or output A when that letter
    /// is not set up on this machine.
    fn route_for(&self, cart: &Cart) -> Route {
        output_index(&cart.output)
            .and_then(|i| self.routes.get(i))
            .or(self.routes.first())
            .copied()
            .unwrap_or(Route {
                engine: 0,
                offset: 0,
                channels: 2,
            })
    }

    /// Whether any voice is sounding on any output.
    pub fn any_voice(&self) -> bool {
        let mut any = false;
        self.for_each_voice(|_| any = true);
        any
    }

    /// Whether a voice of this cart is sounding (or stopping) on any output.
    fn sounding(&self, key: CartKey) -> bool {
        let mut any = false;
        self.for_each_voice(|v| any |= v.cart == key);
        any
    }

    fn for_each_voice(&self, mut f: impl FnMut(VoiceView)) {
        for e in &self.engines {
            e.status().for_each_voice(&mut f);
        }
    }

    fn rearm(&mut self) {
        let rate = self.rate();
        if rate > 0 {
            let dir = self.project_dir();
            let known = self.resolved.take();
            self.assets
                .rearm_all(&self.project, dir.as_deref(), rate, known.as_ref());
        }
    }

    pub fn machine(&self) -> Machine {
        self.machine
    }

    /// This machine's output level, limiter and mouse mode (from the preferences).
    pub fn set_machine(&mut self, m: Machine) {
        if m != self.machine {
            self.machine = m;
            self.apply_master();
        }
    }

    fn apply_master(&mut self) {
        let gain = db_to_gain(self.machine.output_level_db);
        let limiter = self.machine.limiter;
        self.send(EngineCommand::SetMaster { gain });
        self.send(EngineCommand::SetLimiter { enabled: limiter });
        // A limiter per output: each output's channels on its device are one group.
        for e in 0..self.engines.len() {
            let groups = limiter_groups(&self.routes, e);
            self.send_to(e, EngineCommand::SetLimiterGroups { groups });
        }
    }

    /// Sends to every engine (stops, gain, speed… reach a cart wherever it plays).
    fn send(&mut self, cmd: EngineCommand) -> bool {
        if self.engines.is_empty() {
            return false;
        }
        let n = self.engines.len();
        let mut ok = true;
        for i in 0..n {
            match cmd.try_clone() {
                Some(c) => ok &= self.send_to(i, c),
                None => return false,
            }
        }
        ok
    }

    fn send_to(&mut self, engine: usize, cmd: EngineCommand) -> bool {
        // Stops turned away earlier go first, so they keep their place in the order.
        self.flush_deferred();
        let stop = is_stop(&cmd) || is_place(&cmd);
        let waiting = self.deferred_stops.iter().any(|(e, _)| *e == engine);
        // A stop must not overtake one still waiting for room: queue it behind.
        if stop && waiting {
            if self.engines.get(engine).is_some() {
                self.defer_stop(engine, cmd);
                self.log_push(None, String::new(), LogKind::Rejected("engine busy".into()));
            }
            return false;
        }
        // Nor may anything else: a play sent ahead of a waiting stop would be stopped by
        // it a moment later (the ring can free a slot between the flush above and this
        // send). Refused and logged like any play into a full ring; it never starts late.
        if waiting {
            if self.engines.get(engine).is_some() {
                self.log_push(None, String::new(), LogKind::Rejected("engine busy".into()));
            }
            return false;
        }
        let Some(e) = self.engines.get_mut(engine) else {
            return false;
        };
        match e.send(cmd) {
            Ok(()) => true,
            Err(full) => {
                // A refused play is only logged. A refused stop must not be lost, so it
                // is kept and sent when there is room.
                if stop {
                    self.defer_stop(engine, *full.0);
                }
                self.log_push(None, String::new(), LogKind::Rejected("engine busy".into()));
                false
            }
        }
    }

    /// Keeps a refused stop for `flush_deferred`, dropping what it makes pointless:
    /// - a stop already covered by a waiting one is not added again;
    /// - Kill All replaces everything waiting, Stop All the waiting fades (Kills stay,
    ///   they are quicker), and a Kill replaces a waiting fade of the same target.
    ///
    /// Where a tile is now (`is_place`) waits in its turn among them. A page stopped
    /// before and after it is not the same sounds, so such stops are then all kept.
    fn defer_stop(&mut self, engine: usize, cmd: EngineCommand) {
        use EngineCommand::{Kill, Stop};
        let waiting = |this: &Self, f: &dyn Fn(&EngineCommand) -> bool| {
            this.deferred_stops.iter().any(|(e, c)| *e == engine && f(c))
        };
        let by_place = matches!(
            &cmd,
            Kill { target: StopTarget::Page(_) | StopTarget::Group(_) }
                | Stop { target: StopTarget::Page(_) | StopTarget::Group(_), .. }
        );
        if is_place(&cmd) || by_place && waiting(self, &is_place) {
            self.deferred_stops.push((engine, cmd));
            return;
        }
        match &cmd {
            Kill {
                target: StopTarget::All,
            } => self.deferred_stops.retain(|(e, _)| *e != engine),
            Kill { target } => {
                if waiting(self, &|c| {
                    matches!(c, Kill { target: t } if *t == *target || *t == StopTarget::All)
                }) {
                    return;
                }
                self.deferred_stops.retain(|(e, c)| {
                    !(*e == engine && matches!(c, Stop { target: t, .. } if t == target))
                });
            }
            Stop {
                target: StopTarget::All,
                ..
            } => {
                if waiting(self, &|c| {
                    matches!(c, Kill { target: StopTarget::All }
                        | Stop { target: StopTarget::All, .. })
                }) {
                    return;
                }
                self.deferred_stops
                    .retain(|(e, c)| !(*e == engine && matches!(c, Stop { .. })));
            }
            Stop { target, .. } => {
                if waiting(self, &|c| match c {
                    Kill { target: t } | Stop { target: t, .. } => {
                        *t == StopTarget::All || (*t == *target && matches!(c, Stop { .. }))
                    }
                    _ => false,
                }) {
                    return;
                }
            }
            _ => return,
        }
        self.deferred_stops.push((engine, cmd));
        self.log_push(
            None,
            String::new(),
            LogKind::Info("engine busy: a stop is waiting to be sent".into()),
        );
    }

    /// Sends the stops kept by `defer_stop`, oldest first, until an engine's ring is full
    /// again (the rest wait for the next call). Never blocks or loops waiting.
    fn flush_deferred(&mut self) {
        if self.deferred_stops.is_empty() {
            return;
        }
        let waiting = std::mem::take(&mut self.deferred_stops);
        let mut kept = Vec::new();
        let mut full: Vec<usize> = Vec::new();
        let mut sent = 0;
        for (engine, cmd) in waiting {
            if full.contains(&engine) {
                kept.push((engine, cmd));
                continue;
            }
            let Some(e) = self.engines.get_mut(engine) else {
                continue;
            };
            match e.send(cmd) {
                Ok(()) => sent += 1,
                Err(back) => {
                    full.push(engine);
                    kept.push((engine, *back.0));
                }
            }
        }
        self.deferred_stops = kept;
        if sent > 0 && self.deferred_stops.is_empty() {
            self.log_push(
                None,
                String::new(),
                LogKind::Info("engine busy cleared: the waiting stop was sent".into()),
            );
        }
    }

    /// Housekeeping, call regularly (e.g. every UI frame): finishes asset loads,
    /// processes engine events (logging, play-next), releases retired buffers.
    pub fn tick(&mut self) {
        self.assets.refresh_heads(&self.project);
        for (asset, info, marked) in self.assets.poll() {
            // Only when there is something to write: a write copies a shared project.
            if let Some(info) = info
                && let Some(a) = Arc::make_mut(&mut self.project).asset_mut(asset)
            {
                let meta = a.meta.get_or_insert_with(AssetMeta::default);
                meta.sample_rate = info.sample_rate;
                meta.channels = info.channels;
                meta.frames = info.frames;
            }
            if let Some(m) = marked {
                self.use_marked_sections(asset, m);
            }
        }
        self.end_halted();
        self.pump_events();
    }

    /// A file with sections marked in it puts its carts in sections: those that have
    /// never had any (a file just added or replaced, or a session imported before).
    /// A cart whose Sections were switched off keeps its own choice.
    fn use_marked_sections(&mut self, asset: Uuid, m: FileSections) {
        let part = |(a, b): (u64, u64)| Section {
            in_frames: a,
            out_frames: b,
            on: true,
        };
        let mut any = false;
        for page in &mut Arc::make_mut(&mut self.project).pages {
            for cell in &mut page.cells {
                let c = &mut cell.cart;
                if c.asset == Some(asset) && c.sections.is_none() && c.control.is_none() {
                    c.sections = Some(Sections {
                        on: true,
                        intro: m.intro.map(part),
                        main: Trim {
                            in_frames: m.main.0,
                            out_frames: m.main.1,
                        },
                        outro: m.outro.map(part),
                        outro_starts: OutroStart::EndOfMain,
                        outro_trigger: false,
                    });
                    any = true;
                }
            }
        }
        if any {
            self.edits += 1;
        }
    }

    /// Handles what the engines have reported (logging, Play Next) and releases retired
    /// buffers; returns whether anything was reported. Runs on its own thread as well
    /// as from [`Self::tick`], so a busy interface does not delay Play Next.
    pub fn pump_events(&mut self) -> bool {
        // Also the retry point for stops a full ring turned away.
        self.flush_deferred();
        let mut events = Vec::new();
        for (n, e) in self.engines.iter_mut().enumerate() {
            e.poll_events(|ev| events.push((n, ev)));
        }
        let any = !events.is_empty();
        // A voice's id, unique across the engines (by each engine's lasting id).
        // Copied only when there is something to log (this runs every 10 ms).
        let ids = if any { self.engine_ids.clone() } else { Vec::new() };
        let voice_of = move |n: usize, v: bubble_engine::VoiceId| {
            ids.get(n).copied().unwrap_or(n as u64) << 48 | v.0
        };
        for (n, ev) in events {
            match ev {
                EngineEvent::VoiceStarted { cart, voice } => {
                    let Some(id) = self.by_key.get(&cart.0).copied() else {
                        continue;
                    };
                    // The start it belongs to: the cart's oldest without a voice yet.
                    // None: a seek's new voice, carrying on the play.
                    let start = self.log.iter_mut().find(|e| {
                        e.cart == Some(id)
                            && e.voice.is_none()
                            && matches!(e.kind, LogKind::Started(_))
                    });
                    match start {
                        Some(e) => {
                            e.voice = Some(voice_of(n, voice));
                            self.log_rev += 1;
                        }
                        None => {
                            let label = self.label(id);
                            self.log_push(Some(id), label, LogKind::Continued);
                            if let Some(e) = self.log.back_mut() {
                                e.voice = Some(voice_of(n, voice));
                            }
                        }
                    }
                }
                EngineEvent::VoiceEnded {
                    cart,
                    voice,
                    reason,
                } => {
                    let Some(id) = self.by_key.get(&cart.0).copied() else {
                        continue;
                    };
                    let label = self.label(id);
                    self.log_push(Some(id), label, LogKind::Ended(reason));
                    if let Some(e) = self.log.back_mut() {
                        e.voice = Some(voice_of(n, voice));
                    }
                    if reason == EndReason::Completed {
                        self.play_next(id);
                    }
                }
                EngineEvent::PlayIgnored { cart } => {
                    if let Some(id) = self.by_key.get(&cart.0).copied() {
                        let label = self.label(id);
                        self.log_push(Some(id), label, LogKind::Ignored);
                    }
                }
            }
        }
        any
    }

    /// (bytes held by prepared audio, bytes allowed).
    pub fn audio_memory(&self) -> (u64, u64) {
        self.assets.memory()
    }

    /// The waveform overview of an asset; `None` while it is computed in the
    /// background (ask again later) or when the asset is not ready.
    pub fn asset_overview(&mut self, asset: Uuid) -> Option<std::sync::Arc<Overview>> {
        self.assets.overview(asset)
    }

    /// Number of assets still being prepared.
    pub fn assets_pending(&self) -> usize {
        self.assets.pending()
    }

    pub fn asset_state(&self, asset: Uuid) -> Option<&AssetState> {
        self.assets.state(asset)
    }

    /// Asset ids that could not be found on disk.
    pub fn missing_assets(&self) -> Vec<Uuid> {
        let mut v = self.assets.missing();
        v.sort_by_key(|id| self.project.assets.iter().position(|a| a.id == *id));
        v
    }

    // ----- runtime view ---------------------------------------------------

    /// Per-cart display state for every cart. Cheap enough to call once per frame.
    pub fn runtime(&self) -> HashMap<Uuid, CartRuntime> {
        let rate = self.rate().max(1) as f32;
        let mut out: HashMap<Uuid, CartRuntime> = HashMap::new();
        for (_, cell) in self.project.carts() {
            let c = &cell.cart;
            let mut rt = CartRuntime::default();
            if c.control.is_some() {
                rt.state = CartState::Ready;
            }
            if let Some(a) = c.asset {
                match self.assets.state(a) {
                    Some(AssetState::Ready {
                        audio,
                        changed,
                        source,
                        ..
                    }) => {
                        rt.state = CartState::Ready;
                        rt.changed = *changed;
                        // Playable length: trimmed range at the preset speed.
                        let full = audio.duration_secs() as f32;
                        let src = source.sample_rate.max(1) as f32;
                        // An Out point past the file's end (a session imported without
                        // the file, say) plays only to the end, so counts only to it.
                        let part = |t: bubble_project::Trim| {
                            ((t.out_frames as f32 / src).min(full) - t.in_frames as f32 / src)
                                .max(0.0)
                        };
                        let len = match (c.sections.filter(|s| s.on), c.trim) {
                            // Once through: the Intro, Main and the Outro.
                            (Some(s), _) => [s.intro_on(), Some(s.main), s.outro_on()]
                                .into_iter()
                                .flatten()
                                .map(part)
                                .sum(),
                            (None, Some(t)) => part(t),
                            (None, None) => full,
                        };
                        rt.duration_s = len / c.speed.max(0.01);
                        rt.speed = c.speed;
                    }
                    Some(AssetState::Loading { .. }) => rt.state = CartState::Loading,
                    Some(AssetState::Missing { .. }) => rt.state = CartState::Missing,
                    Some(AssetState::Error { .. }) => rt.state = CartState::Error,
                    None => {
                        rt.state = if !self.engines.is_empty() {
                            CartState::Loading
                        } else {
                            CartState::Ready
                        }
                    }
                }
            }
            out.insert(c.id, rt);
        }
        {
            self.for_each_voice(|v| {
                let Some(id) = self.by_key.get(&v.cart.0) else {
                    return;
                };
                let Some(rt) = out.get_mut(id) else { return };
                rt.voices += 1;
                let stopping = v.phase == VoicePhase::Stopping;
                if !stopping {
                    rt.state = CartState::Playing;
                    rt.slowed = self.slowed.contains(id);
                } else if rt.state != CartState::Playing {
                    rt.state = CartState::Stopping;
                }
                rt.looping |= v.looping;
                let len = v.length_frames.max(1) as f32;
                let pos = v.position_frames as f32;
                // Show the most recent (least advanced) voice.
                let progress = pos / len;
                if rt.voices == 1 || progress < rt.progress {
                    // Wall-clock times at the current speed (source time when stopped).
                    let sp = if v.speed > 0.01 { v.speed } else { 1.0 };
                    rt.progress = progress;
                    rt.elapsed_s = pos / rate / sp;
                    rt.remaining_s = (len - pos).max(0.0) / rate / sp;
                    rt.duration_s = len / rate / sp;
                    rt.speed = v.speed;
                    rt.section = v.section;
                }
            });
        }
        out
    }

    fn is_playing(&self, cart: Uuid) -> Option<f32> {
        let key = self.keys.get(&cart)?;
        let rate = self.rate().max(1) as f32;
        let mut remaining: Option<f32> = None;
        self.for_each_voice(|v| {
            if v.cart == *key && v.phase != VoicePhase::Stopping {
                let r = (v.length_frames.saturating_sub(v.position_frames)) as f32 / rate;
                let r = if v.looping { f32::INFINITY } else { r };
                remaining = Some(remaining.map_or(r, |x: f32| x.min(r)));
            }
        });
        remaining
    }

    /// Whether a cart plays (and is not being stopped) on each output device.
    fn plays_on(&self, cart: Uuid) -> impl Fn(usize) -> bool + use<> {
        // (A bit for each: there are a handful at most.)
        let mut on = 0u64;
        if let Some(key) = self.keys.get(&cart) {
            for (i, e) in self.engines.iter().enumerate().take(64) {
                e.status().for_each_voice(|v| {
                    on |= u64::from(v.cart == *key && v.phase != VoicePhase::Stopping) << i;
                });
            }
        }
        move |i| i < 64 && on >> i & 1 == 1
    }

    /// The part a cart in sections is playing (its most advanced voice that is not
    /// stopping), if any.
    fn playing_section(&self, cart: Uuid) -> Option<VoiceSection> {
        let key = self.keys.get(&cart)?;
        let mut section = None;
        self.for_each_voice(|v| {
            if v.cart == *key && v.phase != VoicePhase::Stopping {
                section = Some(v.section);
            }
        });
        section
    }

    /// The sample rate the points of a playing cart are counted in: that of the file it
    /// plays, which may not be the one it has now. If that was converted since, the points
    /// were counted anew with it.
    fn rate_heard(&self, cart: Uuid) -> Option<u32> {
        let (file, rate) = self.started_with.get(&cart)?;
        let now = self.project.asset(file.id);
        let rates = now.map(|now| self.rates_since(file, now)).unwrap_or_default();
        Some(rates.last().map_or(*rate, |(_, to)| *to))
    }

    /// Starts a cart's Outro if it is playing Main (and has an Outro). True when it did.
    pub fn start_outro(&mut self, cart: Uuid) -> bool {
        let Some(s) = self
            .project
            .cart(cart)
            .and_then(|c| c.sections)
            .filter(|s| s.on && s.outro_on().is_some())
        else {
            return false;
        };
        if self.playing_section(cart) != Some(VoiceSection::Main) {
            return false;
        }
        let key = self.key(cart);
        let instantly = s.outro_starts == OutroStart::Instantly;
        // The Outro in buffer frames, as play_params gives a new voice.
        let rate = self.rate() as f64;
        let src = self.rate_heard(cart).unwrap_or(rate as u32).max(1) as f64;
        let at = |f: u64| (f as f64 * rate / src).round() as usize;
        let Some(o) = s.outro_on() else { return false };
        self.send(EngineCommand::Outro {
            cart: key,
            instantly,
            region: (at(o.in_frames), at(o.out_frames)),
        });
        let label = self.label(cart);
        self.log_push(Some(cart), label, LogKind::Info("Outro".into()));
        true
    }

    /// A press on a cart whose Outro follows its own trigger: during Main, the press
    /// starts the Outro. True when it did (the press does nothing else).
    fn press_starts_outro(&mut self, cart: Uuid) -> bool {
        self.project
            .cart(cart)
            .and_then(|c| c.sections)
            .is_some_and(|s| s.on && !s.outro_trigger)
            && self.start_outro(cart)
    }

    pub fn current_page(&self) -> usize {
        self.current_page
    }

    pub fn set_current_page(&mut self, page: usize) {
        if page < self.project.pages.len() {
            self.current_page = page;
        }
    }

    pub fn log(&self) -> &VecDeque<LogEntry> {
        &self.log
    }

    /// The disk reader's slowest step since last asked (for explaining a late read).
    pub fn take_slowest_read(&self) -> Option<(std::time::Duration, &'static str, String)> {
        self.streamer.take_slowest()
    }

    /// The latest play started (for matching a dropout to what was heard).
    pub fn last_start(&self) -> Option<&LastStart> {
        self.last_start.as_ref()
    }

    /// Handovers from head to disk and disk underruns of streamed plays since last asked.
    pub fn take_stream_reports(&self) -> Vec<bubble_engine::StreamReport> {
        self.streamer.take_reports()
    }

    /// Changes to entries already in the log (a start learning its voice).
    pub fn log_rev(&self) -> u64 {
        self.log_rev
    }

    /// Entries ever added (the log's own count, so a viewer can tell what is new).
    pub fn log_total(&self) -> u64 {
        self.log_total
    }

    pub fn clear_log(&mut self) {
        self.log.clear();
    }

    /// A dropout, for the playout log: what ran short.
    pub fn log_dropout(&mut self, what: String) {
        self.log_push(None, String::new(), LogKind::Dropout(what));
    }

    // ----- triggering -----------------------------------------------------

    /// Mouse/touch press on a cart.
    pub fn pointer_down(&mut self, cart: Uuid, button: MouseButton) {
        self.press(cart, button, self.machine.mouse_mode);
    }

    /// Left click or tap on a cart in Edit mode: plays and stops whatever the mouse
    /// setting, because there the right button opens quick edit instead of stopping.
    pub fn pointer_down_editing(&mut self, cart: Uuid) {
        self.press(cart, MouseButton::Primary, MouseMode::Toggle);
    }

    fn press(&mut self, cart: Uuid, button: MouseButton, mode: MouseMode) {
        if button == MouseButton::Primary && self.press_starts_outro(cart) {
            return;
        }
        match (mode, button) {
            (MouseMode::Toggle, MouseButton::Primary) => {
                if self.resume_if_slowed(cart) {
                } else if self.is_playing(cart).is_some() {
                    self.stop_cart(cart, true);
                } else {
                    self.trigger(cart, TriggerSource::Mouse, None);
                }
            }
            (MouseMode::LeftPlayRightStop, MouseButton::Primary) => {
                self.trigger(cart, TriggerSource::Mouse, None);
            }
            (MouseMode::LeftPlayRightStop, MouseButton::Secondary) => self.stop_cart(cart, true),
            // A click starts and stops: the right button does nothing.
            (MouseMode::Toggle, MouseButton::Secondary) => {}
        }
    }

    /// Mouse/touch release: stops hold-to-play carts.
    pub fn pointer_up(&mut self, cart: Uuid) {
        if self.project.cart(cart).is_some_and(|c| c.hold_to_play) {
            self.stop_cart(cart, true);
        }
    }

    /// Plays a cart using its settings. `velocity` (MIDI) scales gain when enabled.
    pub fn trigger(&mut self, cart: Uuid, source: TriggerSource, velocity: Option<u8>) -> bool {
        if self.resume_if_slowed(cart) {
            return true;
        }
        if matches!(
            source,
            TriggerSource::Key | TriggerSource::Midi | TriggerSource::Mouse
        ) && self.press_starts_outro(cart)
        {
            return true;
        }
        let Some((page_idx, row, col)) = self.project.cart_position(cart) else {
            return false;
        };
        let c = self.project.pages[page_idx]
            .cell(row, col)
            .expect("position from project")
            .cart
            .clone();
        self.trigger_cart(c, page_idx, source, velocity)
    }

    /// Keeps the file of the cart being edited in Cart Setup whole in memory (`None`
    /// when Cart Setup closes): its auditions and scrubbing then never wait for the disk.
    pub fn edit_in_memory(&mut self, asset: Option<Uuid>) {
        self.assets.edit_in_memory(asset);
    }

    /// Whether the file of `asset` is whole in memory for editing.
    pub fn editing_in_memory(&self, asset: Uuid) -> bool {
        self.assets
            .editing_audio(asset)
            .is_some_and(|a| !a.is_streamed())
    }

    /// Plays a cart with settings that are not saved yet (Cart Setup's preview), on
    /// the cart's own voice so its normal stop and meters apply.
    pub fn preview(&mut self, draft: &Cart) -> bool {
        let Some((page_idx, _, _)) = self.project.cart_position(draft.id) else {
            return false;
        };
        if let (Some(a), Some(t)) = (draft.asset, draft.trim) {
            self.assets.want_head(a, t.in_frames);
        }
        self.trigger_cart(draft.clone(), page_idx, TriggerSource::Ui, None)
    }

    fn trigger_cart(
        &mut self,
        c: Cart,
        page_idx: usize,
        source: TriggerSource,
        velocity: Option<u8>,
    ) -> bool {
        let cart = c.id;
        let label = display_label(&c, &self.project);
        if let Some(control) = c.control {
            return self.run_control(&c, control, page_idx, label, source);
        }
        let Some(asset) = c.asset else {
            return self.stop_by_press(&c);
        };
        let reject = match self.assets.state(asset) {
            Some(AssetState::Ready { .. }) => None,
            Some(AssetState::Missing { .. }) => Some("file missing"),
            Some(AssetState::Error { .. }) => Some("file cannot be decoded"),
            Some(AssetState::Loading { .. }) | None => Some("still loading"),
        };
        if self.engines.is_empty() {
            self.log_push_by(
                Some(cart),
                label,
                LogKind::Rejected("no audio output".into()),
                Some(source),
            );
            return false;
        }
        if let Some(r) = reject {
            if self.stop_by_press(&c) {
                return true;
            }
            self.log_push_by(Some(cart), label, LogKind::Rejected(r.into()), Some(source));
            return false;
        }
        let Some(AssetState::Ready {
            audio,
            source: info,
            ..
        }) = self.assets.state(asset)
        else {
            return false;
        };
        // Cart Setup's audition: from the whole file in memory once it is there.
        let audio = match source {
            TriggerSource::Ui => self
                .assets
                .editing_audio(asset)
                .unwrap_or_else(|| audio.clone()),
            _ => audio.clone(),
        };
        let route = self.route_for(&c);
        if route.engine >= self.engines.len() {
            if self.stop_by_press(&c) {
                return true;
            }
            self.log_push_by(
                Some(cart),
                label,
                LogKind::Rejected("output not available".into()),
                Some(source),
            );
            return false;
        }
        // An output under test plays nothing else until the test stops (D-75).
        let under_test = self
            .output_test()
            .and_then(|t| self.routes.get(t.output))
            .is_some_and(|tr| {
                tr.engine == route.engine
                    && route.offset < tr.offset + tr.channels
                    && tr.offset < route.offset + route.channels
            });
        if under_test {
            if self.stop_by_press(&c) {
                return true;
            }
            self.log_push_by(
                Some(cart),
                label,
                LogKind::Rejected("output being tested".into()),
                Some(source),
            );
            return false;
        }
        let (audio, info) = (audio, *info);
        // Its output may have been changed to one on another device as it played. The engine
        // there knows nothing of that, and would start it a second time.
        let plays_on = self.plays_on(cart);
        let elsewhere = |i: &usize| *i != route.engine && plays_on(*i);
        let retrigger = c.retrigger.unwrap_or(self.project.settings.default_retrigger);
        if (0..self.engines.len()).any(|i| elsewhere(&i)) {
            if self.stop_by_press(&c) {
                return true;
            }
            if retrigger == Retrigger::Ignore {
                self.log_push(Some(cart), label, LogKind::Ignored);
                return true;
            }
        }
        // Those that sound are known by the pages and groups as they are now, before this
        // stops any.
        self.follow_tiles();
        let page = self.page_tag(page_idx);
        let mut params = self.play_params(&c, page, info, velocity);
        params.group = self.group_tag(c.group);
        params.output_offset = route.offset;
        params.output_channels = route.channels;
        let key = self.key(cart);
        // The tile's own group, also when it is played with another not saved yet.
        let own = self.project.cart(cart).and_then(|c| c.group);
        let group = self.group_tag(own);
        self.places.insert(key, Place { page, group });
        // Exclusive group and stop-others also act on the other devices' voices.
        for i in (0..self.engines.len()).filter(|i| *i != route.engine) {
            if params.group != 0 {
                self.send_to(
                    i,
                    EngineCommand::Stop {
                        target: StopTarget::Group(params.group),
                        fade: None,
                    },
                );
            }
            let target = match params.stop_others {
                StopOthers::None => None,
                StopOthers::All => Some(StopTarget::All),
                StopOthers::Page => Some(StopTarget::Page(params.page)),
            };
            if let Some(target) = target {
                self.send_to(
                    i,
                    if params.stop_others_fade {
                        EngineCommand::Stop { target, fade: None }
                    } else {
                        EngineCommand::Kill { target }
                    },
                );
            }
        }
        // A streamed file's disk reader starts now, before the engine sees the Play;
        // the voice begins from the head in memory either way.
        let end = params.end_frame.unwrap_or(usize::MAX).min(audio.frames());
        let start = if params.start_frame < end {
            params.start_frame
        } else {
            0
        };
        // A press on a playing cart set to Toggle stop or Ignore starts nothing (the
        // engine stops it, or says it ignored it): the log says so then, not "started".
        let starts = !(plays_on(route.engine)
            && matches!(retrigger, Retrigger::ToggleStop | Retrigger::Ignore));
        let plays = self.project.asset(asset).cloned();
        let file = plays
            .as_ref()
            .map(|a| a.path.rsplit(['/', '\\']).next().unwrap_or(&a.path).to_string())
            .unwrap_or_default();
        let stream = self.streamer.open(&audio, start);
        if self.send_to(
            route.engine,
            EngineCommand::Play {
                cart: key,
                audio,
                stream,
                params,
            },
        ) {
            if retrigger == Retrigger::Restart {
                for i in (0..self.engines.len()).filter(elsewhere) {
                    self.send_to(i, EngineCommand::Kill { target: StopTarget::Cart(key) });
                }
            }
            let now = std::time::Instant::now();
            if starts {
                if let Some(a) = plays {
                    self.started_with.insert(cart, (a, info.sample_rate));
                }
                self.last_start = Some(LastStart {
                    at: now,
                    label: label.clone(),
                    file,
                });
                self.log_push(Some(cart), label, LogKind::Started(source));
            }
            self.recent_plays
                .retain(|(c, t)| *c != cart && now.duration_since(*t).as_millis() < 500);
            self.recent_plays.push((cart, now));
            true
        } else {
            false
        }
    }

    /// A press on a cart that cannot start now (its file is loading or has gone), or that
    /// plays on another device: one that plays on and is set to Toggle stop is stopped all
    /// the same, as the engine would, wherever it plays.
    fn stop_by_press(&mut self, c: &Cart) -> bool {
        let retrigger = c.retrigger.unwrap_or(self.project.settings.default_retrigger);
        let stops = retrigger == Retrigger::ToggleStop && self.is_playing(c.id).is_some();
        if stops {
            self.stop_cart(c.id, true);
        }
        stops
    }

    /// A control button: stops its group, its page, or everything (each cart with its
    /// own fade-out).
    fn run_control(
        &mut self,
        c: &Cart,
        control: Control,
        page_idx: usize,
        label: String,
        source: TriggerSource,
    ) -> bool {
        match control {
            Control::StopGroup => {
                let group = self.group_tag(c.group);
                if group == 0 {
                    self.log_push_by(
                        Some(c.id),
                        label,
                        LogKind::Rejected("no group set".into()),
                        Some(source),
                    );
                    return false;
                }
                self.follow_tiles();
                let target = StopTarget::Group(group);
                self.send(EngineCommand::Stop { target, fade: None });
            }
            Control::StopPage => self.stop_page(page_idx),
            Control::StopAll => self.stop_all(true),
        }
        // Not logged itself: a control button plays nothing, so as a play its row stayed
        // "Playing" for ever. The Playout Log shows what it stopped, each "Stopped".
        true
    }

    /// Makes a cell a control button (replacing what is there): red, labelled after
    /// what it does, and in `group` for Stop Group.
    pub fn create_control(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        control: Control,
        group: Option<Uuid>,
    ) -> Option<Uuid> {
        let (rows, cols) = self.project.pages.get(page).map(|p| (p.rows, p.cols))?;
        // (A group deleted since its menu was opened.)
        if row >= rows || col >= cols || group.is_some_and(|g| !self.has_group(g)) {
            return None;
        }
        self.checkpoint("control");
        let replaced = self.project.pages[page]
            .cells
            .iter()
            .find(|c| c.row == row && c.col == col)
            .map(|c| c.cart.id);
        if let Some(old) = replaced {
            // The cart it replaces stops at once (it went on sounding with no tile).
            self.stop_cart(old, false);
            self.forget_cart_bindings(old);
        }
        let p = &mut Arc::make_mut(&mut self.project).pages[page];
        p.cells.retain(|c| !(c.row == row && c.col == col));
        let mut cart = Cart::new();
        cart.control = Some(control);
        cart.label = match control {
            Control::StopGroup => "Stop".into(),
            Control::StopPage => "Stop Page".into(),
            Control::StopAll => "Stop All".into(),
        };
        cart.color = Some("#C62828".into());
        cart.group = group;
        let id = cart.id;
        p.cells.push(bubble_project::Cell { row, col, cart });
        self.key(id);
        Arc::make_mut(&mut self.project).prune_unused_assets();
        self.mark_dirty();
        Some(id)
    }

    fn play_params(
        &self,
        c: &Cart,
        page: u32,
        src: SourceInfo,
        velocity: Option<u8>,
    ) -> PlayParams {
        let rate = self.rate();
        let s = &self.project.settings;
        let mut gain = if c.muted { 0.0 } else { db_to_gain(c.gain_db) };
        if let Some(v) = velocity {
            gain *= v as f32 / 127.0;
        }
        let ratio = rate as f64 / src.sample_rate.max(1) as f64;
        let at = |f: u64| (f as f64 * ratio).round() as usize;
        let span = |t: bubble_project::Trim| (at(t.in_frames), at(t.out_frames));
        let sections = c.sections.filter(|s| s.on).map(|s| SectionPlan {
            intro: s.intro_on().is_some(),
            main: span(s.main),
            outro: s.outro_on().map(span),
        });
        let (start_frame, end_frame) = match (c.sections.filter(|s| s.on), c.trim) {
            (Some(s), _) => {
                let (a, b) = span(s.intro_on().unwrap_or(s.main));
                (a, Some(b))
            }
            (None, Some(t)) => (at(t.in_frames), Some(at(t.out_frames))),
            (None, None) => (0, None),
        };
        let (fade_in, fade_out) = engine_fades(c, s.default_fade_out_ms, rate);
        let retrigger = match c.retrigger.unwrap_or(s.default_retrigger) {
            Retrigger::Restart => bubble_engine::Retrigger::Restart,
            Retrigger::Overlap => bubble_engine::Retrigger::Overlap,
            Retrigger::ToggleStop => bubble_engine::Retrigger::ToggleStop,
            Retrigger::Ignore => bubble_engine::Retrigger::Ignore,
        };
        PlayParams {
            gain,
            pan: c.pan,
            start_frame,
            end_frame,
            looping: c.looping && sections.is_none(),
            sections,
            delay_frames: (c
                .play_delay_ms
                .min(bubble_project::validate::MAX_PLAY_DELAY_MS) as u64
                * rate as u64
                / 1000) as u32,
            fade_in,
            fade_out,
            retrigger,
            page,
            stop_others: match c.on_play.stop {
                StopScope::None => StopOthers::None,
                StopScope::All => StopOthers::All,
                StopScope::Page => StopOthers::Page,
            },
            stop_others_fade: c.on_play.stop_fade,
            speed: c.speed,
            // The group, and the cart's output route, are set by `trigger_cart`.
            ..PlayParams::default()
        }
    }

    /// Stops a cart (with its fade-out, or a 2 ms ramp when `fade` is false).
    pub fn stop_cart(&mut self, cart: Uuid, fade: bool) {
        let key = self.key(cart);
        let target = StopTarget::Cart(key);
        if fade {
            self.send(EngineCommand::Stop { target, fade: None });
        } else {
            self.send(EngineCommand::Kill { target });
        }
    }

    /// Stops at once every cart sounding on these outputs (0 = A; a letter not set up
    /// on this machine plays on A): their settings are about to change. Returns how
    /// many were stopped.
    pub fn kill_outputs(&mut self, outputs: &[usize]) -> usize {
        let mut sounding = std::collections::HashSet::new();
        self.for_each_voice(|v| {
            sounding.insert(v.cart);
        });
        let n = self.routes.len().max(1);
        let carts: Vec<Uuid> = self
            .project
            .pages
            .iter()
            .flat_map(|p| p.cells.iter().map(|c| &c.cart))
            .filter(|c| {
                let out = output_index(&c.output).filter(|i| *i < n).unwrap_or(0);
                outputs.contains(&out) && self.keys.get(&c.id).is_some_and(|k| sounding.contains(k))
            })
            .map(|c| c.id)
            .collect();
        for &c in &carts {
            self.stop_cart(c, false);
        }
        carts.len()
    }

    pub fn stop_page(&mut self, page: usize) {
        self.follow_tiles();
        let target = StopTarget::Page(self.page_tag(page));
        self.send(EngineCommand::Stop { target, fade: None });
    }

    /// The number the engine knows a page by.
    fn page_tag(&mut self, page: usize) -> u32 {
        let id = self.project.pages.get(page).map(|p| p.id);
        id.map_or(NO_PAGE, |id| self.tag(id))
    }

    /// The number the engine knows a group by; 0 for none, or one that is gone.
    fn group_tag(&mut self, group: Option<Uuid>) -> u32 {
        let there = group.filter(|g| self.has_group(*g));
        there.map_or(0, |id| self.tag(id))
    }

    fn tag(&mut self, id: Uuid) -> u32 {
        let next = self.tags.len() as u32 + 1;
        *self.tags.entry(id).or_insert(next)
    }

    /// Tells the engine which page and group every sounding tile is in, where that is
    /// another than it was told last. Called before each stop or play that goes by those,
    /// so it always acts on them as they are, whatever moved the tiles. (Moving or
    /// deleting pages and groups needs no telling: their numbers stay.)
    fn follow_tiles(&mut self) {
        let mut sounding: Vec<Uuid> = self.recent_plays.iter().map(|(id, _)| *id).collect();
        let by_key = &self.by_key;
        self.for_each_voice(|v| sounding.extend(by_key.get(&v.cart.0)));
        // (Without an engine nobody is told: what is noted stays for when it is back.)
        if sounding.is_empty() || self.engines.is_empty() {
            return;
        }
        let project = self.project.clone();
        for page in &project.pages {
            for cell in page.cells.iter().filter(|c| sounding.contains(&c.cart.id)) {
                let cart = self.key(cell.cart.id);
                let page = self.tag(page.id);
                let group = self.group_tag(cell.cart.group);
                let Some(told) = self.places.insert(cart, Place { page, group }) else {
                    continue;
                };
                // (Kept for later like a stop if the engine has no room.)
                if told.page != page {
                    self.send(EngineCommand::SetPage { cart, page });
                }
                if told.group != group {
                    self.send(EngineCommand::SetGroup { cart, group });
                }
            }
        }
    }

    /// Stops everything with each cart's fade (or immediately when `fade` is false).
    pub fn stop_all(&mut self, fade: bool) {
        // Stop all ends an output test too (D-75).
        self.test = None;
        if fade {
            self.send(EngineCommand::Stop {
                target: StopTarget::All,
                fade: None,
            });
        } else {
            self.send(EngineCommand::Kill {
                target: StopTarget::All,
            });
        }
    }

    fn play_next(&mut self, finished: Uuid) {
        let Some(next) = self
            .project
            .cart(finished)
            .and_then(|c| c.play_next.clone())
        else {
            return;
        };
        let target = if next == "next_cell" {
            self.project.cart_position(finished).and_then(|(p, r, c)| {
                let page = &self.project.pages[p];
                let idx = r as u32 * page.cols as u32 + c as u32 + 1;
                let (nr, nc) = (
                    (idx / page.cols as u32) as u16,
                    (idx % page.cols as u32) as u16,
                );
                page.cell(nr, nc).map(|cell| cell.cart.id)
            })
        } else {
            Uuid::parse_str(&next).ok()
        };
        if let Some(t) = target {
            self.trigger(t, TriggerSource::PlayNext, None);
        }
    }

    // ----- inputs ---------------------------------------------------------

    /// Output peaks per playing cart since the last call (linear, after gain/pan).
    /// Per channel of the cart's output: one for mono, two for stereo, six for 5.1.
    pub fn take_cart_peaks(&self) -> HashMap<Uuid, bubble_engine::VoicePeaks> {
        let mut out: HashMap<Uuid, bubble_engine::VoicePeaks> = HashMap::new();
        for e in &self.engines {
            e.status().take_voice_peaks(|k, peaks| {
                if let Some(id) = self.by_key.get(&k.0) {
                    let p = out.entry(*id).or_default();
                    for (a, b) in p.iter_mut().zip(peaks) {
                        *a = a.max(b);
                    }
                }
            });
        }
        out
    }

    /// The channels of a cart's output as it would play now: 1, 2 or 6.
    pub fn output_channels(&self, output: &str) -> u16 {
        let n = self.routes.len().max(1);
        output_index(output)
            .filter(|i| *i < n)
            .or(Some(0))
            .and_then(|i| self.routes.get(i))
            .map_or(2, |r| r.channels)
    }

    /// Moves a playing cart to `seconds` from the start of its file (kept within
    /// its In and Out), e.g. to audition a loop point without waiting for it.
    pub fn seek(&mut self, cart: Uuid, seconds: f64) {
        let key = self.key(cart);
        let frame = (seconds.max(0.0) * self.rate() as f64).round() as usize;
        self.send(EngineCommand::Seek { cart: key, frame });
    }

    /// Plays the Cart Setup draft from `seconds` from the start of its file.
    pub fn preview_at(&mut self, draft: &Cart, seconds: f64) -> bool {
        let started = self.preview(draft);
        if started {
            self.seek(draft.id, seconds);
        }
        started
    }

    /// Sets a playing cart's In and Out now (seconds from the file start; not saved).
    pub fn set_live_trim(&mut self, cart: Uuid, in_s: f64, out_s: f64) {
        let key = self.key(cart);
        let rate = self.rate() as f64;
        if let Some(a) = self.project.cart(cart).and_then(|c| c.asset)
            && let Some(AssetState::Ready { source, .. }) = self.assets.state(a)
        {
            let at = (in_s.max(0.0) * source.sample_rate as f64).round() as u64;
            self.assets.want_head(a, at);
        }
        let start = (in_s.max(0.0) * rate).round() as usize;
        let end = (out_s.max(0.0) * rate).round() as usize;
        self.send(EngineCommand::SetRegion {
            cart: key,
            start,
            end,
        });
    }

    /// Sets a playing cart's fades now (not saved), e.g. while auditioning in Cart
    /// Setup (`None`: no fade-in; the session's default fade-out).
    pub fn set_live_fades(
        &mut self,
        id: Uuid,
        fade_in: Option<FadeSpec>,
        fade_out: Option<FadeSpec>,
    ) {
        let key = self.key(id);
        let mut c = Cart::new();
        (c.fade_in, c.fade_out) = (fade_in, fade_out);
        let (fade_in, fade_out) =
            engine_fades(&c, self.project.settings.default_fade_out_ms, self.rate());
        self.send(EngineCommand::SetFades {
            cart: key,
            fade_in,
            fade_out,
        });
    }

    /// Turns looping on or off for a playing cart now (not saved).
    pub fn set_live_loop(&mut self, cart: Uuid, looping: bool) {
        let key = self.key(cart);
        self.send(EngineCommand::SetLoop { cart: key, looping });
    }

    /// Sets a playing cart's gain now (not saved), e.g. while auditioning in Cart Setup.
    pub fn set_live_gain(&mut self, cart: Uuid, gain_db: f32, muted: bool) {
        let key = self.key(cart);
        let gain = if muted { 0.0 } else { db_to_gain(gain_db) };
        self.send(EngineCommand::SetGain { cart: key, gain });
    }

    /// Sets a playing cart's pan now (not saved), e.g. while auditioning in Cart Setup.
    pub fn set_live_pan(&mut self, cart: Uuid, pan: f32) {
        let key = self.key(cart);
        self.send(EngineCommand::SetPan { cart: key, pan });
    }

    /// Speed bar: set a playing cart's speed now (not saved), ramping over `ramp_ms`.
    pub fn set_live_speed(&mut self, cart: Uuid, speed: f32, ramp_ms: u32) {
        self.slowed.remove(&cart);
        let key = self.key(cart);
        let ramp_frames = ((ramp_ms as u64 * self.rate() as u64) / 1000).max(1) as u32;
        self.send(EngineCommand::SetSpeed {
            cart: key,
            speed: speed.clamp(0.0, bubble_engine::mixer::MAX_SPEED),
            ramp_frames,
        });
    }

    /// Speed bar "stop like a record player": ramps to 0 over the cart's slow-down time.
    /// The cart keeps its place; playing it again (click, touch or trigger) carries on
    /// at its normal speed.
    pub fn slow_to_stop(&mut self, cart: Uuid) {
        let ms = self.project.cart(cart).map_or(2000, |c| c.slowdown_ms);
        self.set_live_speed(cart, 0.0, ms);
        self.slowed.insert(cart);
    }

    /// A cart that `x0` has brought to 0 % is finished: its voices end, so the next
    /// play (click, touch, hotkey, MIDI) starts again from the In point at real time.
    fn end_halted(&mut self) {
        if self.slowed.is_empty() {
            return;
        }
        if self.engines.is_empty() {
            return;
        }
        let mut moving: std::collections::HashSet<u32> = Default::default();
        let mut present: std::collections::HashSet<u32> = Default::default();
        self.for_each_voice(|v| {
            if v.phase != VoicePhase::Stopping {
                present.insert(v.cart.0);
                if v.speed > 1e-4 {
                    moving.insert(v.cart.0);
                }
            }
        });
        let slowed: Vec<Uuid> = self.slowed.iter().copied().collect();
        for id in slowed {
            let Some(k) = self.keys.get(&id).copied() else {
                self.slowed.remove(&id);
                continue;
            };
            if !present.contains(&k.0) {
                self.slowed.remove(&id);
            } else if !moving.contains(&k.0) {
                self.slowed.remove(&id);
                self.stop_cart(id, false);
            }
        }
    }

    /// Whether `x0` is slowing this cart.
    pub fn is_slowed(&self, cart: Uuid) -> bool {
        self.slowed.contains(&cart) && self.is_playing(cart).is_some()
    }

    /// A cart slowed by `x0` that is played again snaps back to real time (its preset
    /// speed) and carries on from where it is, instead of stopping or restarting.
    fn resume_if_slowed(&mut self, cart: Uuid) -> bool {
        if !self.slowed.remove(&cart) || self.is_playing(cart).is_none() {
            return false;
        }
        let speed = self.project.cart(cart).map_or(1.0, |c| c.speed);
        self.set_live_speed(cart, speed, 10);
        true
    }

    /// Speed bar `x1`: back to normal speed over the cart's speed-up time
    /// (spinning up like a record player; 0 = instant).
    pub fn speed_to_normal(&mut self, cart: Uuid) {
        self.slowed.remove(&cart);
        let ms = self.project.cart(cart).map_or(2000, |c| c.speedup_ms);
        self.set_live_speed(cart, 1.0, ms);
    }

    /// The action a newly learned trigger gets: a key or note plays the cart, and
    /// the cart's On Retrigger decides what pressing it again while it plays does
    /// (Toggle stop: play/stop; Restart: play/restart). Clicks and touches follow the
    /// session's mouse mode instead.
    pub fn default_trigger_action(&self) -> Action {
        Action::Play
    }

    /// Changes what an existing binding does.
    pub fn set_binding_action(&mut self, binding: Uuid, action: Action) {
        if self
            .project
            .bindings
            .iter()
            .any(|b| b.id == binding && b.action != action)
        {
            self.checkpoint("binding-action");
            if let Some(b) = Arc::make_mut(&mut self.project).bindings.iter_mut().find(|b| b.id == binding) {
                b.action = action;
            }
            self.mark_dirty();
        }
    }

    /// Stops every hold-to-play cart (e.g. when the window loses keyboard focus and
    /// key releases can no longer be seen).
    pub fn release_holds(&mut self) {
        let holds: Vec<Uuid> = self
            .project
            .carts()
            .filter(|(_, c)| c.cart.hold_to_play)
            .map(|(_, c)| c.cart.id)
            .collect();
        for id in holds {
            if self.is_playing(id).is_some() {
                self.stop_cart(id, true);
            }
        }
    }

    /// Starts learn mode: the next key or MIDI message becomes a binding.
    pub fn start_learn(&mut self, cart: Uuid, action: Action) {
        self.step_learn = None;
        self.learn = Some(Learn { cart, action });
    }

    pub fn cancel_learn(&mut self) {
        self.learn = None;
    }

    pub fn learning(&self) -> Option<Learn> {
        self.learn
    }

    /// Routes one input event. Returns true if it was consumed (bound or learned).
    pub fn handle_input(&mut self, ev: &InputEvent) -> bool {
        // The log names the key or message that played or was refused, as it was.
        self.input_name = source_from_event(ev).map(|s| crate::input::describe(&s));
        let consumed = self.route_input(ev);
        self.input_name = None;
        consumed
    }

    fn route_input(&mut self, ev: &InputEvent) -> bool {
        if let Some(which) = self.step_learn {
            if let Some(source) = source_from_event(ev) {
                self.set_step_source(which, source);
                self.step_learn = None;
                return true;
            }
            return false;
        }
        // A tile's Learn comes before Step to next's triggers, and refuses their keys
        // and notes (they are matched first, so the tile's would never play).
        if let Some(learn) = self.learn {
            if let Some(source) = source_from_event(ev) {
                self.learn = None;
                let st = &self.project.settings.step_to_next;
                let same = |s: &BindingSource| crate::input::describe(s) == crate::input::describe(&source);
                let taken = if st.play.iter().any(same) {
                    Some("Play")
                } else if st.reset.iter().any(same) {
                    Some("Reset")
                } else {
                    None
                };
                match taken {
                    Some(which) => self.info(format!(
                        "{} is Step to next's {which}: not learned",
                        crate::input::describe(&source)
                    )),
                    None => self.set_binding(learn.cart, source, learn.action),
                }
                return true;
            }
            return false;
        }
        // Step to next's Play and Reset (D-77), before the tiles' own triggers.
        let st = &self.project.settings.step_to_next;
        if st.enabled && self.step_show {
            let play = st.play.iter().map(|s| matches(s, ev)).max_by_key(|h| *h != Hit::No);
            let reset = st.reset.iter().map(|s| matches(s, ev)).max_by_key(|h| *h != Hit::No);
            let source = match ev {
                InputEvent::Key { .. } => TriggerSource::Key,
                InputEvent::Midi { .. } => TriggerSource::Midi,
            };
            if play.is_some_and(|h| h != Hit::No) || reset.is_some_and(|h| h != Hit::No) {
                if play == Some(Hit::Press) {
                    self.step_play(source);
                }
                if reset == Some(Hit::Press) {
                    self.step_reset();
                }
                return true;
            }
        }

        let velocity = match ev {
            InputEvent::Midi { event, .. } => Some(event.value),
            _ => None,
        };
        let source = match ev {
            InputEvent::Key { .. } => TriggerSource::Key,
            InputEvent::Midi { .. } => TriggerSource::Midi,
        };
        let mut actions: Vec<(Binding, Hit)> = Vec::new();
        for b in &self.project.bindings {
            let hit = matches(&b.source, ev);
            if hit != Hit::No {
                actions.push((b.clone(), hit));
            }
        }
        let consumed = !actions.is_empty();

        // Play presses from every matching binding are merged, so one input bound to
        // several carts (in one or many bindings) follows the duplicate policy.
        let mut play_targets: Vec<Uuid> = Vec::new();
        let mut play_vel = None;
        let mut policy = self.project.settings.duplicate_binding_policy;
        let mut overlap_key = String::new();
        for (b, hit) in &actions {
            if *hit == Hit::Press && b.action == Action::Play {
                for t in self.scoped_targets(b) {
                    if !play_targets.contains(&t) {
                        play_targets.push(t);
                    }
                }
                if b.velocity_to_gain {
                    play_vel = velocity;
                }
                if let Some(p) = b.policy {
                    policy = p;
                }
                overlap_key = crate::input::describe(&b.source);
            }
        }
        if !play_targets.is_empty() {
            if policy == DuplicatePolicy::Overlapped && play_targets.len() > 1 {
                if let Some(t) = self.pick_overlapped(&overlap_key, &play_targets) {
                    self.trigger(t, source, play_vel);
                }
            } else {
                for t in play_targets {
                    self.trigger(t, source, play_vel);
                }
            }
        }
        for (b, hit) in actions {
            if !(hit == Hit::Press && b.action == Action::Play) {
                self.run_binding(&b, hit, source, velocity);
            }
        }
        consumed
    }

    fn scoped_targets(&self, b: &Binding) -> Vec<Uuid> {
        let scope = b.scope.unwrap_or(self.project.settings.binding_scope);
        let page = self.current_page;
        b.targets
            .iter()
            .copied()
            .filter(|t| {
                scope == Scope::Global
                    || self.project.cart_position(*t).is_some_and(|p| p.0 == page)
            })
            .collect()
    }

    fn run_binding(&mut self, b: &Binding, hit: Hit, source: TriggerSource, vel: Option<u8>) {
        let page = self.current_page;
        let targets = self.scoped_targets(b);
        if hit == Hit::Release {
            for t in targets {
                if self.project.cart(t).is_some_and(|c| c.hold_to_play) {
                    self.stop_cart(t, true);
                }
            }
            return;
        }
        let vel = if b.velocity_to_gain { vel } else { None };
        match b.action {
            Action::Play => {
                for t in targets {
                    self.trigger(t, source, vel);
                }
            }
            Action::Stop => {
                for t in targets {
                    self.stop_cart(t, true);
                }
            }
            Action::Toggle => {
                for t in targets {
                    if self.resume_if_slowed(t) || self.press_starts_outro(t) {
                    } else if self.is_playing(t).is_some() {
                        self.stop_cart(t, true);
                    } else {
                        self.trigger(t, source, vel);
                    }
                }
            }
            Action::Pause => {}
            Action::StopPage => self.stop_page(page),
            Action::StopAll => self.stop_all(true),
            Action::Panic => self.stop_all(false),
            Action::NextPage => {
                let n = self.project.pages.len();
                self.current_page = (self.current_page + 1) % n;
            }
            Action::PrevPage => {
                let n = self.project.pages.len();
                self.current_page = (self.current_page + n - 1) % n;
            }
            Action::GotoPage => {}
            // Only for a cart whose Outro has a trigger of its own.
            Action::Outro => {
                for t in targets {
                    let own = self
                        .project
                        .cart(t)
                        .and_then(|c| c.sections)
                        .is_some_and(|s| s.outro_trigger);
                    if own {
                        self.start_outro(t);
                    }
                }
            }
        }
    }

    /// Overlapped policy: first target not playing, else least remaining.
    fn pick_overlapped(&mut self, key: &str, targets: &[Uuid]) -> Option<Uuid> {
        let start = *self.overlap_cursor.get(key).unwrap_or(&0) % targets.len();
        let order: Vec<Uuid> = targets[start..]
            .iter()
            .chain(&targets[..start])
            .copied()
            .collect();
        let choice = order
            .iter()
            .copied()
            .find(|t| self.is_playing(*t).is_none())
            .or_else(|| {
                order.iter().copied().min_by(|a, b| {
                    let ra = self.is_playing(*a).unwrap_or(0.0);
                    let rb = self.is_playing(*b).unwrap_or(0.0);
                    ra.total_cmp(&rb)
                })
            })?;
        let idx = targets.iter().position(|t| *t == choice).unwrap_or(0);
        self.overlap_cursor.insert(key.to_string(), idx + 1);
        Some(choice)
    }

    // ----- editing --------------------------------------------------------

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.edits += 1;
    }

    /// Records the project state before a change. Edits with the same `key`
    /// within one second are merged into one undo step (slider drags, typing).
    fn checkpoint(&mut self, key: &str) {
        if self.batch {
            return;
        }
        let now = std::time::Instant::now();
        if let Some((k, t)) = &self.last_checkpoint
            && k == key
            && now.duration_since(*t) < COALESCE
        {
            self.last_checkpoint = Some((key.to_string(), now));
            return;
        }
        self.last_checkpoint = Some((key.to_string(), now));
        self.undo.push(self.project.clone());
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
            self.undo_dropped += 1;
        }
        self.redo.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// How many undo steps there are.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Where the undo steps stand now, for [`Self::take_back_file`]: also once the oldest
    /// ones have made room for newer ones.
    pub fn undo_mark(&self) -> u64 {
        self.undo_dropped + self.undo.len() as u64
    }

    /// Takes back that a cart was given another file since `mark`: it was `was` then, with
    /// that `asset`. By undoing, if nothing else has changed since; otherwise only this
    /// cart goes back, as an edit of its own, to what it was just before the other file
    /// came: its own file may have been converted meanwhile, and its trims with it.
    pub fn take_back_file(&mut self, mark: u64, was: &Cart, asset: Option<&AssetRef>) {
        let replaced = |p: &Project| p.cart(was.id).is_some_and(|c| c.asset != was.asset);
        if !replaced(&self.project) {
            return;
        }
        let at = mark.checked_sub(self.undo_dropped).map(|n| n as usize);
        if let Some(at) = at
            && let Some(then) = self.undo.get(at)
            && !replaced(then)
            && same_but_for(then, &self.project, was)
        {
            while self.undo.len() > at {
                self.undo();
            }
            return;
        }
        let mut before = self.undo.iter().rev().filter_map(|p| p.cart(was.id));
        let before = before.find(|c| c.asset == was.asset);
        let mut back = before.unwrap_or(was).clone();
        back.group = back.group.filter(|g| self.has_group(*g));
        self.checkpoint("take-back");
        // As the session knows it now, if it was copied or moved meanwhile.
        let states = std::iter::once(&self.project).chain(self.undo.iter().rev());
        let known = was.asset.and_then(|id| states.filter_map(|p| p.asset(id)).next());
        let known = known.or(asset).cloned();
        let p = Arc::make_mut(&mut self.project);
        if let Some(a) = known
            && p.asset(a.id).is_none()
        {
            p.assets.push(a);
        }
        let cells = p.pages.iter_mut().flat_map(|p| p.cells.iter_mut());
        for cell in cells.filter(|c| c.cart.id == was.id) {
            cell.cart = back.clone();
        }
        p.prune_unused_assets();
        let dir = self.project_dir();
        self.assets.sync(&self.project, dir.as_deref());
        self.mark_dirty();
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo.pop() else {
            return false;
        };
        let cur = std::mem::replace(&mut self.project, prev);
        self.redo.push(cur.clone());
        self.after_history_change(&cur);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        let cur = std::mem::replace(&mut self.project, next);
        self.undo.push(cur.clone());
        self.after_history_change(&cur);
        true
    }

    /// `was`: the session just before.
    fn after_history_change(&mut self, was: &Project) {
        // An undo or redo can take away a cart that is playing (undo of a paste, redo of
        // a delete): it stops at once, or it would play on with no tile to stop it
        // (B-067).
        self.stop_orphans();
        self.last_checkpoint = None;
        self.mark_dirty();
        self.current_page = self
            .current_page
            .min(self.project.pages.len().saturating_sub(1));
        self.rebuild_keys();
        let dir = self.project_dir();
        // One that has another file again (Locate) is prepared from that.
        let before = files_by_id(was);
        let other = |a: &&AssetRef| before.get(&a.id).is_some_and(|b| b.path != a.path);
        let other: Vec<Uuid> = self.project.assets.iter().filter(other).map(|a| a.id).collect();
        self.assets.forget(&other);
        self.assets.sync(&self.project, dir.as_deref());
        // Re-apply live parameters, but only for carts with a voice sounding (or
        // stopping). Sending two commands per cart for the whole project would
        // overflow the engine's command queue on a big session and a trigger
        // arriving right after would be refused. A cart that is not playing picks
        // up its settings when it next starts.
        let mut playing: HashSet<u32> = HashSet::new();
        self.for_each_voice(|v| {
            playing.insert(v.cart.0);
        });
        let ids: Vec<Uuid> = playing
            .iter()
            .filter_map(|k| self.by_key.get(k).copied())
            .collect();
        for id in ids {
            if let Some(c) = self.project.cart(id).cloned() {
                let key = self.key(id);
                let gain = if c.muted { 0.0 } else { db_to_gain(c.gain_db) };
                self.send(EngineCommand::SetGain { cart: key, gain });
                // As a fresh start plays it: with Sections on, the cart's own Loop
                // is not used.
                self.send(EngineCommand::SetLoop {
                    cart: key,
                    looping: c.looping && !c.sections.is_some_and(|s| s.on),
                });
                let (fade_in, fade_out) =
                    engine_fades(&c, self.project.settings.default_fade_out_ms, self.rate());
                self.send(EngineCommand::SetFades {
                    cart: key,
                    fade_in,
                    fade_out,
                });
            }
        }
        self.apply_master();
    }

    /// Copies a cart (settings + asset reference) for pasting elsewhere.
    pub fn copy_cart(&self, cart: Uuid) -> Option<CartClip> {
        let c = self.project.cart(cart)?.clone();
        let asset = c.asset.and_then(|a| self.project.asset(a)).cloned();
        let dir = self.project_dir();
        // Where it was found, or is said to be: no look at the disk.
        let file = asset.as_ref().map(|a| {
            let at = self.assets.found_at(a.id).map(Path::to_path_buf);
            let at = at.unwrap_or_else(|| {
                bubble_project::Resolver::from_search_paths(dir.as_deref(), &[]).stored_location(a)
            });
            std::path::absolute(&at).unwrap_or(at)
        });
        let is = match asset.as_ref().and_then(|a| self.assets.state(a.id)) {
            Some(AssetState::Ready { is, .. }) => is.clone(),
            _ => None,
        };
        let from = ClipFrom {
            session: self.session_no,
            dir,
            file,
            is,
        };
        Some(CartClip {
            cart: c,
            asset,
            bindings: Vec::new(),
            given: Default::default(),
            shared: Vec::new(),
            from,
        })
    }

    /// The asset of this session that a paste of `clip` plays, if it has it already. `was`:
    /// the session before the paste took anything away.
    fn asset_here(&self, clip: &CartClip, was: &Project) -> Option<AssetRef> {
        let a = clip.asset.as_ref()?;
        let here = self.project.asset(a.id).or(was.asset(a.id))?;
        // A copy of the session (Save As, a backup) has the same ids, not surely for the
        // same files.
        let same = clip.from.session == self.session_no
            || (clip.from.dir.is_some()
                && clip.from.dir == self.project_dir()
                && here.path == a.path);
        same.then(|| here.clone())
    }

    /// Whether a paste of `clip` brings an audio file that is to be copied into the
    /// session's folder.
    fn brings_file(&self, clip: &CartClip) -> bool {
        let Some(file) = &clip.from.file else {
            return false;
        };
        if self.asset_here(clip, &self.project).is_some() {
            return false;
        }
        match self.project_dir() {
            Some(dir) => !bubble_project::session::is_inside(file, &dir),
            None => clip.from.session != self.session_no,
        }
    }

    /// Whether these carts cannot be pasted before the session has a folder: they bring
    /// audio files, which are kept there.
    pub fn paste_needs_folder<'a>(&self, clips: impl IntoIterator<Item = &'a CartClip>) -> bool {
        self.path.is_none() && clips.into_iter().any(|c| self.brings_file(c))
    }

    /// The files of the carts pasted since the last call, to be copied into the session's
    /// folder. Until they are ([`Self::arrive`]) the carts play them where they are.
    pub fn take_pasted(&mut self) -> Vec<PastedFile> {
        std::mem::take(&mut self.pasted)
    }

    /// Those of `files` that carts, or ones undo or redo bring back, still wait for a copy of
    /// in the session's folder.
    pub fn to_be_copied(&self, mut files: Vec<PastedFile>) -> Vec<PastedFile> {
        // Each step gone through once, however many files there are: this is under the lock.
        let mut looked_for: HashSet<Uuid> = files.iter().map(|f| f.asset).collect();
        let mut waiting = HashSet::new();
        for p in std::iter::once(&self.project).chain(&self.undo).chain(&self.redo) {
            if looked_for.is_empty() {
                break;
            }
            for a in p.assets.iter().filter(|a| a.pasted) {
                if looked_for.remove(&a.id) {
                    waiting.insert(a.id);
                }
            }
        }
        files.retain(|f| waiting.contains(&f.asset));
        files
    }

    /// The asset a pasted cart plays, added to the session if it is not there.
    fn paste_asset(&mut self, clip: &CartClip, was: &Project) -> Option<Uuid> {
        let (a, file) = (clip.asset.as_ref()?, clip.from.file.as_ref()?);
        let brings = self.brings_file(clip);
        let dir = self.project_dir();
        let mut new = a.clone();
        if let Some(here) = self.asset_here(clip, was) {
            new = here;
        } else if brings {
            // Another session's path would name another file here, or none.
            let path = bubble_project::resolve::to_portable(file);
            let known = clip.from.is.clone().or(a.fingerprint.clone());
            let same = |x: &&AssetRef| x.pasted && x.path == path && x.fingerprint == known;
            let same = self.project.assets.iter().find(same);
            new.id = same.map_or_else(Uuid::new_v4, |x| x.id);
            let hint = a.absolute_hint.as_ref();
            let hint = hint.filter(|h| h.platform == bubble_project::Platform::current());
            let mut places = vec![file.clone()];
            places.extend(hint.map(|h| PathBuf::from(&h.path)).filter(|h| h != file));
            if !self.pasted.iter().any(|p| p.asset == new.id) {
                self.pasted.push(PastedFile {
                    asset: new.id,
                    places,
                    fingerprint: known.clone(),
                });
            }
            new.path = path;
            new.fingerprint = known;
            // Never another file that took its place, also if Bubble stops before the
            // copy is made.
            new.pasted = true;
        } else if clip.from.dir != dir || self.project.asset(a.id).is_some() {
            new.id = Uuid::new_v4();
            new.pasted = false;
            if let Some(path) = dir.and_then(|d| bubble_project::resolve::relative_path(file, &d)) {
                new.path = path;
            }
        }
        let id = new.id;
        if self.project.asset(id).is_none() {
            Arc::make_mut(&mut self.project).assets.push(new);
        }
        Some(id)
    }

    /// The files of pasted carts are in the session's folder. Not an undo step, and what
    /// undo and redo bring back plays them there too.
    ///
    /// Triggers wait for this too: as [`Self::replace_files`], made ready by
    /// [`Arrived::put_in`].
    pub fn arrive(&mut self, arrived: Arrived) {
        let Arrived { moves, others } = arrived;
        let moves = self.looked_at_here(moves);
        let put = Put { arrived: moves.refs, ..Put::default() };
        self.put_in_steps(moves.steps, &put);
        self.are_here(put.arrived, &others, &moves.moves);
    }

    /// `prepared`, looked at again if the session has moved folders since: the paths would be
    /// wrong.
    fn looked_at_here(&self, prepared: PreparedMoves) -> PreparedMoves {
        let dir = self.project_dir();
        if prepared.dir == dir {
            return prepared;
        }
        free_apart(prepared.steps);
        let again = Self::prepare_moves(dir.as_deref(), &prepared.moves);
        PreparedMoves { of: prepared.of, collecting: prepared.collecting, ..again }
    }

    /// Puts files into what undo and redo bring back: `made` of it already, where it was.
    fn put_in_steps(&mut self, made: Vec<Remade>, put: &Put) {
        for p in put_steps(self.undo.iter_mut().chain(&mut self.redo), made) {
            put_files_in(p, put);
            self.steps_late += 1;
        }
    }

    /// The files of pasted carts, copied as `moves` says, now play from the session's folder.
    /// `others` had another file in their place.
    fn are_here(
        &mut self,
        arrived: HashMap<Uuid, AssetRef>,
        others: &[Uuid],
        moves: &[(Uuid, PathBuf)],
    ) {
        let dir = self.project_dir();
        // Looked up again: the other file is not played.
        for id in others {
            if self.project.asset(*id).is_some_and(|a| a.pasted) {
                self.assets.arm(&self.project, dir.as_deref(), *id);
            }
        }
        let waiting = |a: &&AssetRef| a.pasted && arrived.contains_key(&a.id);
        let here: Vec<Uuid> = self.project.assets.iter().filter(waiting).map(|a| a.id).collect();
        if here.is_empty() {
            return;
        }
        let put = Put { arrived, ..Put::default() };
        put_files_in(&mut self.project, &put);

        // If the session had this very file: one asset for both.
        let files: HashMap<Uuid, &PathBuf> = moves.iter().map(|(id, file)| (*id, file)).collect();
        let mut at: HashMap<&str, Vec<Uuid>> = HashMap::new();
        for a in &self.project.assets {
            at.entry(&a.path).or_default().push(a.id);
        }
        let mut follow = HashMap::new();
        let mut twins: HashMap<Uuid, Uuid> = HashMap::new();
        for id in here {
            let (Some(file), Some(same)) =
                (files.get(&id), at.get_mut(put.arrived[&id].path.as_str()))
            else {
                continue;
            };
            if let Some(twin) = same.iter().copied().find(|a| *a != id) {
                same.retain(|a| *a != id);
                twins.insert(id, twin);
            } else {
                follow.insert(id, (*file).clone());
            }
        }
        if !twins.is_empty() {
            // (A twin may have one too.)
            let last = |mut id: Uuid| {
                while let Some(twin) = twins.get(&id) {
                    id = *twin;
                }
                id
            };
            let p = Arc::make_mut(&mut self.project);
            for cell in p.pages.iter_mut().flat_map(|p| p.cells.iter_mut()) {
                cell.cart.asset = cell.cart.asset.map(last);
            }
            p.prune_unused_assets();
            let mut arm = HashMap::new();
            for id in twins.keys() {
                let twin = last(*id);
                if !follow.contains_key(&twin)
                    && !matches!(self.assets.state(twin), Some(AssetState::Ready { .. }))
                {
                    arm.insert(twin, files[id].clone());
                }
            }
            let arm = arm.into_iter().map(|(id, file)| (id, file, false)).collect();
            self.assets.arm_files(&self.project, arm);
        }
        self.assets.follow(&self.project, follow);
        self.assets.sync(&self.project, dir.as_deref());
        self.mark_dirty();
    }

    /// Copies a cart that is about to be cut, with its triggers, so that pasting it
    /// gives it back its hot keys and MIDI notes (cutting the cell removes them).
    pub fn cut_cart(&self, cart: Uuid) -> Option<CartClip> {
        let mut clip = self.copy_cart(cart)?;
        clip.bindings = self
            .project
            .bindings
            .iter()
            .filter(|b| b.targets.contains(&cart))
            .map(|b| {
                let mut b = b.clone();
                let others = b.targets.iter().copied().filter(|t| *t != cart).collect();
                clip.shared.push((b.id, others));
                b.targets = vec![cart];
                b
            })
            .collect();
        Some(clip)
    }

    /// Pastes a copied cart into a cell (replacing what is there). A copy's bindings
    /// are not copied, so the pasted cart never steals the original's triggers; a cut
    /// cart takes its own back, unless a trigger has since been given to another cart.
    /// They go with the first paste that can have them. Later ones are copies while the
    /// tile of that one has them: not once it is undone or deleted, or its session has gone
    /// without being saved.
    ///
    /// From another session, its audio file is still to be copied into this one's folder:
    /// see [`Self::take_pasted`].
    pub fn paste_cart(&mut self, page: usize, row: u16, col: u16, clip: &CartClip) -> Option<Uuid> {
        let was = self.project.clone();
        self.paste_into(page, row, col, clip, &was)
    }

    fn has_group(&self, id: Uuid) -> bool {
        self.project.groups.iter().any(|g| g.id == id)
    }

    /// Whether `clip` comes from this session, opened again since or not.
    fn copied_here(&self, clip: &CartClip) -> bool {
        clip.from.session == self.session_no
            || (clip.from.dir.is_some() && clip.from.dir == self.project_dir())
    }

    /// Whether `clip` can be pasted here. A Stop Group button is for one of its session's
    /// groups: it is not pasted where that is not, so not into another session (D-88). A
    /// copy of its session has the group.
    pub fn can_paste(&self, clip: &CartClip) -> bool {
        clip.cart.control != Some(Control::StopGroup)
            || clip.from.session == self.session_no
            || clip.cart.group.is_some_and(|g| self.has_group(g))
    }

    fn paste_into(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        clip: &CartClip,
        was: &Project,
    ) -> Option<Uuid> {
        let (rows, cols) = self.project.pages.get(page).map(|p| (p.rows, p.cols))?;
        if row >= rows || col >= cols || !self.can_paste(clip) {
            return None;
        }
        self.checkpoint("paste");
        let mut cart = clip.cart.clone();
        cart.id = Uuid::new_v4();
        cart.play_next = cart.play_next.filter(|n| n == "next_cell");
        cart.group = cart.group.filter(|g| self.has_group(*g));
        // Its file may have been converted since it was copied.
        if let (Some(a), Some(here)) = (&clip.asset, self.asset_here(clip, was)) {
            for (from, to) in self.rates_since(a, &here) {
                rescale_points(&mut cart, from, to);
            }
        }
        cart.asset = self.paste_asset(clip, was);
        // The cart pasted over stops and loses its triggers, as when its cell is cleared
        // (it went on sounding with no tile).
        let replaced = self.project.pages[page]
            .cells
            .iter()
            .find(|c| c.row == row && c.col == col)
            .map(|c| c.cart.id);
        if let Some(old) = replaced {
            // Removed: stopped at once, not faded (owner, B-067).
            self.stop_cart(old, false);
            self.forget_cart_bindings(old);
        }
        let p = &mut Arc::make_mut(&mut self.project).pages[page];
        p.cells.retain(|c| !(c.row == row && c.col == col));
        p.cells.push(bubble_project::Cell {
            row,
            col,
            cart: cart.clone(),
        });
        // A cut cart that is back (the cut was undone) keeps its triggers: this paste
        // is then a copy, so no key ends up on two carts. (A copy of the session has the
        // same ids for tiles and triggers of its own.)
        let here = self.copied_here(clip);
        let cut_back = here && self.project.cart(clip.cart.id).is_some();
        // Another session's own keys and notes come first, however they are heard.
        let taken: Vec<BindingSource> = if here {
            Vec::new()
        } else {
            let step = &self.project.settings.step_to_next;
            let theirs = self.project.bindings.iter().map(|b| &b.source);
            theirs.chain(&step.play).chain(&step.reset).cloned().collect()
        };
        let mut given = clip.given.lock().unwrap_or_else(|e| e.into_inner());
        for b in clip.bindings.iter().filter(|_| !cut_back) {
            if given.get(&b.id).is_some_and(|g| g.holds(&self.project)) {
                continue;
            }
            let edits = self.edits + 1;
            let now = |binding| Given { session: was.id, cart: cart.id, binding, edits, free: false };
            // On another cart than it was on with the cut one: an earlier paste is back, as
            // when the session was saved with it and opened again.
            let others = clip.shared.iter().find(|(id, _)| *id == b.id).map(|(_, o)| o);
            let elsewhere = |t: &Uuid| others.is_none_or(|o| !o.contains(t));
            let now_on = self.project.bindings.iter().find(|x| here && x.id == b.id);
            if now_on.is_some_and(|x| x.targets.iter().any(elsewhere)) {
                continue;
            }
            if taken.iter().any(|s| crate::input::overlap(s, &b.source)) {
                continue;
            }
            let project = Arc::make_mut(&mut self.project);
            let step = &project.settings.step_to_next;
            let stepping = step.play.iter().chain(&step.reset).any(|s| {
                crate::input::describe(s) == crate::input::describe(&b.source)
            });
            if stepping {
                continue;
            }
            if let Some(same) = project.bindings.iter_mut().find(|x| here && x.id == b.id) {
                // The original also fired other carts, and still does: add this one back.
                if !same.targets.contains(&cart.id) {
                    same.targets.push(cart.id);
                }
                given.insert(b.id, now(b.id));
            } else if !project.bindings.iter().any(|x| x.source == b.source) {
                let mut own = b.clone();
                own.targets = vec![cart.id];
                if !here {
                    own.id = Uuid::new_v4();
                }
                given.insert(b.id, now(own.id));
                project.bindings.push(own);
            }
        }
        drop(given);
        if !clip.bindings.is_empty() {
            let gave = Arc::downgrade(&clip.given);
            self.gave.retain(|g| g.strong_count() > 0 && !g.ptr_eq(&gave));
            self.gave.push(gave);
        }
        self.key(cart.id);
        Arc::make_mut(&mut self.project).prune_unused_assets();
        let dir = self.project_dir();
        self.assets.sync(&self.project, dir.as_deref());
        self.mark_dirty();
        Some(cart.id)
    }

    /// Copies selected attributes from `from` onto each target cart.
    pub fn paste_attributes(&mut self, from: &Cart, targets: &[Uuid], what: AttrSet) {
        self.checkpoint("paste-attrs");
        // A group of another session says nothing here: the carts stay in their own.
        let strange = from.group.is_some_and(|g| !self.has_group(g));
        self.batch = true;
        for t in targets {
            self.edit_cart(*t, |c| {
                if what.gain {
                    c.gain_db = from.gain_db;
                    c.muted = from.muted;
                }
                if what.pan {
                    c.pan = from.pan;
                }
                if what.fades {
                    c.fade_in = from.fade_in;
                    c.fade_out = from.fade_out;
                }
                if what.colour {
                    c.color = from.color.clone();
                }
                if what.looping {
                    c.looping = from.looping;
                }
                if what.behaviour {
                    c.retrigger = from.retrigger;
                    c.on_play = from.on_play;
                    if !strange {
                        c.group = from.group;
                    }
                    c.hold_to_play = from.hold_to_play;
                }
            });
        }
        self.batch = false;
    }

    /// [`Self::replace_cart`] with the file the points of `was` and `now` are counted in: it
    /// may have been converted since.
    pub fn replace_cart_of(&mut self, mut was: Cart, mut now: Cart, file: Option<&AssetRef>) {
        let has = file.and_then(|f| self.project.asset(f.id));
        if let (Some(file), Some(has)) = (file, has) {
            for (from, to) in self.rates_since(file, has) {
                rescale_points(&mut was, from, to);
                rescale_points(&mut now, from, to);
            }
        }
        self.replace_cart(&was, now);
    }

    /// A cart edited as a whole, as `was` when that began: what `now` changed is changed in
    /// the cart as it is by this time, and the rest of it stays, as another edit may have
    /// come first. Its file may have been replaced since: what belongs to the file stays
    /// that one's.
    pub fn replace_cart(&mut self, was: &Cart, now: Cart) {
        fn take<T: PartialEq>(to: &mut T, was: &T, now: T) {
            if now != *was {
                *to = now;
            }
        }
        // Each by name, so that none can be forgotten.
        let Cart {
            id, asset: _, trim, sections, on_play, label, color, output, gain_db, muted,
            pan, fade_in, fade_out, fade_out_at_end, looping, retrigger, play_next, group,
            hold_to_play, play_delay_ms, speed, slowdown_ms, speedup_ms, control, notes,
            extra,
        } = now;
        self.edit_cart(id, |c| {
            if c.asset == was.asset {
                take(&mut c.trim, &was.trim, trim);
                take(&mut c.sections, &was.sections, sections);
            }
            take(&mut c.on_play.stop, &was.on_play.stop, on_play.stop);
            take(&mut c.on_play.stop_fade, &was.on_play.stop_fade, on_play.stop_fade);
            take(&mut c.label, &was.label, label);
            take(&mut c.color, &was.color, color);
            take(&mut c.output, &was.output, output);
            take(&mut c.gain_db, &was.gain_db, gain_db);
            take(&mut c.muted, &was.muted, muted);
            take(&mut c.pan, &was.pan, pan);
            take(&mut c.fade_in, &was.fade_in, fade_in);
            take(&mut c.fade_out, &was.fade_out, fade_out);
            take(&mut c.fade_out_at_end, &was.fade_out_at_end, fade_out_at_end);
            take(&mut c.looping, &was.looping, looping);
            take(&mut c.retrigger, &was.retrigger, retrigger);
            take(&mut c.play_next, &was.play_next, play_next);
            take(&mut c.group, &was.group, group);
            take(&mut c.hold_to_play, &was.hold_to_play, hold_to_play);
            take(&mut c.play_delay_ms, &was.play_delay_ms, play_delay_ms);
            take(&mut c.speed, &was.speed, speed);
            take(&mut c.slowdown_ms, &was.slowdown_ms, slowdown_ms);
            take(&mut c.speedup_ms, &was.speedup_ms, speedup_ms);
            take(&mut c.control, &was.control, control);
            take(&mut c.notes, &was.notes, notes);
            take(&mut c.extra, &was.extra, extra);
        });
    }

    /// Edits a cart and applies live parameters (gain, pan, loop) to playing voices.
    pub fn edit_cart(&mut self, cart: Uuid, f: impl FnOnce(&mut Cart)) {
        let Some(c) = self.project.cart(cart) else {
            return;
        };
        let mut after = c.clone();
        f(&mut after);
        // A Stop Group button is for a group: it is given another, not none (Paste
        // Attributes from a tile without one). One that has lost its group stays so.
        if after.control == Some(Control::StopGroup) && after.group.is_none() {
            after.group = c.group;
        }
        // Never a file or a group the session does not have (any more): it could not be
        // saved, nor its autosave opened.
        if after.asset.is_some_and(|a| self.project.asset(a).is_none()) {
            (after.asset, after.trim, after.sections) = (c.asset, c.trim, c.sections);
        }
        if after.group.is_some_and(|g| !self.has_group(g)) {
            after.group = c.group;
        }
        if *c == after {
            return;
        }
        let before = c.clone();
        self.checkpoint(&format!("cart:{cart}"));
        *Arc::make_mut(&mut self.project).cart_mut(cart).expect("exists") = after.clone();
        self.mark_dirty();
        let key = self.key(cart);
        if before.gain_db != after.gain_db || before.muted != after.muted {
            let gain = if after.muted {
                0.0
            } else {
                db_to_gain(after.gain_db)
            };
            self.send(EngineCommand::SetGain { cart: key, gain });
        }
        if before.pan != after.pan {
            self.send(EngineCommand::SetPan {
                cart: key,
                pan: after.pan,
            });
        }
        if before.speed != after.speed {
            let ramp = (self.rate() / 20).max(1); // 50 ms
            self.send(EngineCommand::SetSpeed {
                cart: key,
                speed: after.speed,
                ramp_frames: ramp,
            });
        }
        // A playing cart takes its new fades now (quick edit, Cart Setup's OK). Only
        // when it sounds: a paste of fades onto hundreds of carts would otherwise fill
        // the engine's command queue and a trigger right after would be refused.
        if (before.fade_in != after.fade_in || before.fade_out != after.fade_out)
            && self.sounding(key)
        {
            let rate = self.rate();
            let (fade_in, fade_out) =
                engine_fades(&after, self.project.settings.default_fade_out_ms, rate);
            self.send(EngineCommand::SetFades {
                cart: key,
                fade_in,
                fade_out,
            });
        }
        // The cart's own Loop as a fresh start would use it: not with Sections on.
        let loops = |c: &Cart| c.looping && !c.sections.is_some_and(|s| s.on);
        if loops(&before) != loops(&after) {
            self.send(EngineCommand::SetLoop {
                cart: key,
                looping: loops(&after),
            });
        }
    }

    pub fn edit_settings(&mut self, f: impl FnOnce(&mut bubble_project::ProjectSettings)) {
        self.checkpoint("settings");
        let before = self.project.settings.clone();
        f(&mut Arc::make_mut(&mut self.project).settings);
        if before != self.project.settings {
            self.mark_dirty();
            self.apply_master();
        }
        // Playing carts that use the default fade-out take the new one now (only those
        // sounding: one command per cart of a big session would overflow the queue).
        if before.default_fade_out_ms != self.project.settings.default_fade_out_ms {
            let mut playing: HashSet<u32> = HashSet::new();
            self.for_each_voice(|v| {
                playing.insert(v.cart.0);
            });
            for k in playing {
                let Some(c) = self.by_key.get(&k).and_then(|id| self.project.cart(*id)) else {
                    continue;
                };
                if c.fade_out.is_none() {
                    let (fade_in, fade_out) =
                        engine_fades(c, self.project.settings.default_fade_out_ms, self.rate());
                    self.send(EngineCommand::SetFades {
                        cart: CartKey(k),
                        fade_in,
                        fade_out,
                    });
                }
            }
        }
    }

    pub fn rename_project(&mut self, name: &str) {
        self.checkpoint("rename-project");
        if self.project.name != name {
            Arc::make_mut(&mut self.project).name = name.to_string();
            self.mark_dirty();
        }
    }

    /// Assigns an audio file to a grid cell (creating the cart if needed).
    ///
    /// Looks at the file under the lock; the app looks first, off it
    /// ([`Self::prepare_file`]), and calls [`Self::assign_prepared`].
    pub fn assign_file(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        file: &Path,
    ) -> Result<Uuid, ControlError> {
        let prepared = Self::prepare_file(self.project_dir().as_deref(), file);
        self.assign_prepared(page, row, col, prepared)
    }

    /// Looks at a file about to be assigned: where it is, and its fingerprint (which
    /// reads up to 2 MiB). Takes no lock; `dir` is [`Self::project_dir`].
    pub fn prepare_file(dir: Option<&Path>, file: &Path) -> std::io::Result<PreparedFile> {
        let abs = std::path::absolute(file)?;
        let asset = make_asset_ref(dir, &abs);
        Ok(PreparedFile {
            abs,
            dir: dir.map(Path::to_path_buf),
            asset,
        })
    }

    /// [`Self::assign_file`] for a file looked at already.
    pub fn assign_prepared(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        prepared: std::io::Result<PreparedFile>,
    ) -> Result<Uuid, ControlError> {
        if !self.has_cell((page, row, col)) {
            return Err(ControlError::Invalid("no such page or tile".into()));
        }
        self.checkpoint("assign");
        let prepared = prepared?;
        let dir = self.project_dir();
        let abs = prepared.abs.clone();
        // Reuse an existing asset for the same file.
        // From where the assets were found when armed: this holds the session's lock, so
        // it does not go back to the disk for every asset.
        let existing = self
            .project
            .assets
            .iter()
            .find(|a| self.assets.found_at(a.id) == Some(abs.as_path()))
            .map(|a| a.id);
        let (asset_id, is_new) = match existing {
            Some(id) => (id, false),
            None => {
                // Made off the lock, unless the session has moved folders since.
                let a = if prepared.dir == dir {
                    prepared.asset?
                } else {
                    make_asset_ref(dir.as_deref(), &abs)?
                };
                let id = a.id;
                Arc::make_mut(&mut self.project).assets.push(a);
                (id, true)
            }
        };
        let stem = abs
            .file_stem()
            .map(|s| label_from_file_name(&s.to_string_lossy()))
            .unwrap_or_default();
        let cart = Arc::make_mut(&mut self.project).pages[page].ensure_cart(row, col);
        let old_asset = cart.asset.replace(asset_id);
        if cart.label.is_empty() || old_asset.is_some() {
            cart.label = stem;
        }
        // Sections belong to the old file; the new one's own, if marked, come when
        // it has loaded.
        if old_asset.is_some_and(|a| a != asset_id) {
            cart.sections = None;
        }
        let cart_id = cart.id;
        self.key(cart_id);
        Arc::make_mut(&mut self.project).prune_unused_assets();
        self.mark_dirty();
        // Armed from where the file is already known to be: no second look at the disk.
        if is_new {
            self.assets
                .arm_found(&self.project, asset_id, abs, false);
        } else {
            self.assets
                .rearm_known(&self.project, dir.as_deref(), asset_id);
        }
        Ok(cart_id)
    }

    /// After a file was assigned to a cart: its label stays `label`, not the file's name.
    /// Part of the same undo step.
    pub fn keep_label(&mut self, cart: Uuid, label: String) {
        if self.project.cart(cart).is_some_and(|c| c.label != label) {
            Arc::make_mut(&mut self.project).cart_mut(cart).expect("exists").label = label;
            self.mark_dirty();
        }
    }

    /// Assigns files from (row, col) on: the first to that cell, the rest to the next
    /// empty cells by cart number, carrying on into the following pages (cart numbers
    /// run on from page to page), and adding pages like the last one when they run out.
    pub fn assign_files(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        files: &[PathBuf],
    ) -> Vec<Result<Uuid, String>> {
        let dir = self.project_dir();
        let prepared = files
            .iter()
            .map(|f| Self::prepare_file(dir.as_deref(), f))
            .collect();
        self.assign_files_prepared(page, row, col, prepared)
    }

    /// [`Self::assign_files`] for files looked at already ([`Self::prepare_file`]). Nothing
    /// comes back, and none is assigned, if the page or its cell is not there.
    pub fn assign_files_prepared(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        prepared: Vec<std::io::Result<PreparedFile>>,
    ) -> Vec<Result<Uuid, String>> {
        if !self.has_cell((page, row, col)) || prepared.is_empty() {
            return vec![];
        }
        let cells = self.free_cells_after(page, row, col, prepared.len() - 1);
        let mut out = Vec::new();
        let total = prepared.len();
        for (f, (p, r, c)) in prepared
            .into_iter()
            .zip(std::iter::once((page, row, col)).chain(cells))
        {
            out.push(self.assign_prepared(p, r, c, f).map_err(|e| e.to_string()));
        }
        // Past the last page there is no room (a session has at most MAX_PAGES).
        let full = format!(
            "no room: a session has at most {} pages",
            bubble_project::validate::MAX_PAGES
        );
        out.resize(total, Err(full));
        out
    }

    /// The next `n` empty cells after (row, col) on `page`, in cart-number order across
    /// the pages after it, adding pages (the last page's grid) when there are too few.
    fn free_cells_after(
        &mut self,
        page: usize,
        row: u16,
        col: u16,
        n: usize,
    ) -> Vec<(usize, u16, u16)> {
        let mut out = Vec::new();
        let mut p = page;
        let mut start = row as u32 * self.project.pages[page].cols as u32 + col as u32 + 1;
        while out.len() < n {
            if p >= self.project.pages.len() {
                let (rows, cols) = self
                    .project
                    .pages
                    .last()
                    .map_or((4, 6), |l| (l.rows, l.cols));
                let name = format!("Page {}", self.project.pages.len() + 1);
                // No more pages can be added: the files left over are not placed.
                if self.add_page(&name, rows, cols).is_none() {
                    break;
                }
            }
            let pg = &self.project.pages[p];
            let cols = pg.cols as u32;
            for i in start..pg.rows as u32 * cols {
                let (r, c) = ((i / cols) as u16, (i % cols) as u16);
                if pg.cell(r, c).is_none() && out.len() < n {
                    out.push((p, r, c));
                }
            }
            p += 1;
            start = 0;
        }
        out
    }

    /// Removes the cart in a cell (bindings targeting it are cleaned up).
    pub fn clear_cell(&mut self, page: usize, row: u16, col: u16) {
        self.checkpoint("clear");
        let Some(p) = Arc::make_mut(&mut self.project).pages.get_mut(page) else {
            return;
        };
        let Some(i) = p.cells.iter().position(|c| c.row == row && c.col == col) else {
            return;
        };
        let cart = p.cells.remove(i).cart.id;
        // Removed (Cut, Delete, Clear …): stopped at once, not faded (owner, B-067).
        self.stop_cart(cart, false);
        self.forget_cart_bindings(cart);
        Arc::make_mut(&mut self.project).prune_unused_assets();
        self.mark_dirty();
    }

    /// Takes a cart out of every binding's targets, and drops bindings left with
    /// nothing to act on.
    fn forget_cart_bindings(&mut self, cart: Uuid) {
        for b in &mut Arc::make_mut(&mut self.project).bindings {
            b.targets.retain(|t| *t != cart);
        }
        Arc::make_mut(&mut self.project).bindings.retain(|b| {
            !b.targets.is_empty() || !(needs_targets(b.action) || b.action == Action::Outro)
        });
    }

    /// Whether a page has this cell. (Its rows and columns may have become fewer since the
    /// cell was chosen.) A tile outside the grid is not shown, and the session cannot be saved.
    fn has_cell(&self, (page, row, col): (usize, u16, u16)) -> bool {
        self.project.pages.get(page).is_some_and(|p| row < p.rows && col < p.cols)
    }

    /// Moves or swaps the carts of two cells (on any pages). Nothing is done without a cart
    /// to move or a cell to move it to.
    pub fn move_cell(&mut self, from: (usize, u16, u16), to: (usize, u16, u16)) {
        let there = |(p, r, c): (usize, u16, u16)| {
            self.project.pages.get(p).is_some_and(|p| p.cell(r, c).is_some())
        };
        if from == to || !there(from) || !self.has_cell(from) || !self.has_cell(to) {
            return;
        }
        self.checkpoint("move");
        let take = |p: &mut Page, r: u16, c: u16| {
            p.cells
                .iter()
                .position(|x| x.row == r && x.col == c)
                .map(|i| p.cells.remove(i))
        };
        let Some(a) = Arc::make_mut(&mut self.project)
            .pages
            .get_mut(from.0)
            .and_then(|p| take(p, from.1, from.2))
        else {
            return;
        };
        let b = Arc::make_mut(&mut self.project)
            .pages
            .get_mut(to.0)
            .and_then(|p| take(p, to.1, to.2));
        if let Some(mut b) = b {
            b.row = from.1;
            b.col = from.2;
            Arc::make_mut(&mut self.project).pages[from.0].cells.push(b);
        }
        let mut a = a;
        a.row = to.1;
        a.col = to.2;
        Arc::make_mut(&mut self.project).pages[to.0].cells.push(a);
        self.mark_dirty();
    }

    /// Adds a page at the end; `None` when the session has the most pages it can have
    /// (`MAX_PAGES`). The grid is kept within `MAX_ROWS` × `MAX_COLS`.
    pub fn add_page(&mut self, name: &str, rows: u16, cols: u16) -> Option<usize> {
        if !self.can_add_page() {
            return None;
        }
        self.checkpoint("add-page");
        let rows = rows.clamp(1, bubble_project::validate::MAX_ROWS);
        let cols = cols.clamp(1, bubble_project::validate::MAX_COLS);
        Arc::make_mut(&mut self.project).pages.push(Page::new(name, rows, cols));
        self.mark_dirty();
        Some(self.project.pages.len() - 1)
    }

    /// Whether another page can be added (fewer than `MAX_PAGES`).
    pub fn can_add_page(&self) -> bool {
        self.project.pages.len() < bubble_project::validate::MAX_PAGES
    }

    /// Removes a page and its carts. The last page cannot be removed.
    pub fn remove_page(&mut self, page: usize) -> Result<(), ControlError> {
        if self.project.pages.len() <= 1 {
            return Err(ControlError::Invalid(
                "a project needs at least one page".into(),
            ));
        }
        self.checkpoint("remove-page");
        self.batch = true;
        let cells: Vec<(u16, u16)> = self.project.pages[page]
            .cells
            .iter()
            .map(|c| (c.row, c.col))
            .collect();
        for (r, c) in cells {
            self.clear_cell(page, r, c);
        }
        self.batch = false;
        Arc::make_mut(&mut self.project).pages.remove(page);
        self.current_page = self.current_page.min(self.project.pages.len() - 1);
        self.mark_dirty();
        Ok(())
    }

    /// Appends another project's pages to this one (e.g. an imported SpotOn session):
    /// its audio references, carts and triggers come along; its exclusive groups map
    /// onto this session's by position (G1 → G1), adding groups where needed. One undo
    /// step. Returns the index of the first added page.
    pub fn append_project(&mut self, other: Project) -> Result<usize, String> {
        // All or nothing: a session has at most MAX_PAGES pages.
        let max = bubble_project::validate::MAX_PAGES;
        let (have, adding) = (self.project.pages.len(), other.pages.len());
        if have + adding > max {
            return Err(format!(
                "Nothing was added: its {adding} page{} and this session's {have} would be more than {max} pages",
                if adding == 1 { "" } else { "s" }
            ));
        }
        self.checkpoint("append");
        let first = self.project.pages.len();
        let mut group_map: HashMap<Uuid, Uuid> = HashMap::new();
        for (i, g) in other.groups.iter().enumerate() {
            let id = match self.project.groups.get(i) {
                Some(mine) => mine.id,
                None => {
                    Arc::make_mut(&mut self.project).groups.push(g.clone());
                    g.id
                }
            };
            group_map.insert(g.id, id);
        }
        for a in other.assets {
            if self.project.asset(a.id).is_none() {
                Arc::make_mut(&mut self.project).assets.push(a);
            }
        }
        for mut page in other.pages {
            for cell in &mut page.cells {
                cell.cart.group = cell.cart.group.and_then(|g| group_map.get(&g).copied());
                self.key(cell.cart.id);
            }
            Arc::make_mut(&mut self.project).pages.push(page);
        }
        Arc::make_mut(&mut self.project).bindings.extend(other.bindings);
        let dir = self.project_dir();
        self.assets.sync(&self.project, dir.as_deref());
        self.mark_dirty();
        Ok(first)
    }

    /// Moves carts from one output to another (`from` = `None`: from any output).
    /// Control buttons are left alone. One undo step; returns how many changed.
    pub fn reassign_outputs(
        &mut self,
        from: Option<&str>,
        to: &str,
        scope: &ReassignScope,
    ) -> usize {
        self.checkpoint("reassign-outputs");
        let mut n = 0;
        let starts: Vec<u32> = (0..self.project.pages.len())
            .map(|p| self.project.cell_number(p, 0, 0))
            .collect();
        for (pi, page) in Arc::make_mut(&mut self.project).pages.iter_mut().enumerate() {
            let cols = page.cols as u32;
            for cell in &mut page.cells {
                let c = &mut cell.cart;
                let number = starts[pi] + cell.row as u32 * cols + cell.col as u32;
                let in_scope = match scope {
                    ReassignScope::All => true,
                    ReassignScope::Page(p) => *p == pi,
                    ReassignScope::Group(g) => c.group == Some(*g),
                    ReassignScope::Buttons { page, first, last } => {
                        *page == pi && (*first..=*last).contains(&number)
                    }
                };
                if in_scope
                    && c.control.is_none()
                    && from.is_none_or(|f| c.output == f)
                    && c.output != to
                {
                    c.output = to.to_string();
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.mark_dirty();
            self.info(format!("Moved {n} tile(s) to Output {to}"));
        }
        n
    }

    /// Changes carts' output letters all at once (`B → A` and `C → B` together, never
    /// one after the other), e.g. when outputs are removed or reordered on this
    /// machine. Control buttons are left alone. One undo step; returns how many changed.
    pub fn remap_outputs(&mut self, map: &HashMap<String, String>) -> usize {
        let affected = self
            .project
            .carts()
            .filter(|(_, c)| c.cart.control.is_none() && map.contains_key(&c.cart.output))
            .count();
        if affected == 0 {
            return 0;
        }
        self.checkpoint("remap-outputs");
        for cell in Arc::make_mut(&mut self.project)
            .pages
            .iter_mut()
            .flat_map(|p| p.cells.iter_mut())
        {
            let c = &mut cell.cart;
            if c.control.is_none()
                && let Some(to) = map.get(&c.output)
            {
                c.output = to.clone();
            }
        }
        self.mark_dirty();
        self.info(format!(
            "{affected} tile(s) followed their outputs to new letters"
        ));
        affected
    }

    /// Copies a page's layout and carts.
    pub fn copy_page(&self, page: usize) -> Option<PageClip> {
        let p = self.project.pages.get(page)?;
        Some(PageClip {
            name: p.name.clone(),
            rows: p.rows,
            cols: p.cols,
            carts: p
                .cells
                .iter()
                .filter_map(|c| Some((c.row, c.col, self.copy_cart(c.cart.id)?)))
                .collect(),
        })
    }

    /// Clears every cart on a page, keeping its name and grid. One undo step.
    pub fn clear_page(&mut self, page: usize) {
        let Some(p) = self.project.pages.get(page) else {
            return;
        };
        let cells: Vec<(u16, u16)> = p.cells.iter().map(|c| (c.row, c.col)).collect();
        if cells.is_empty() {
            return;
        }
        self.checkpoint("clear-page");
        self.batch = true;
        for (r, c) in cells {
            self.clear_cell(page, r, c);
        }
        self.batch = false;
        self.mark_dirty();
    }

    /// Replaces a page with a copied one: its carts are cleared, the layout becomes
    /// the copy's, and the copied carts are pasted (without their triggers). One
    /// undo step.
    pub fn paste_page(&mut self, page: usize, clip: &PageClip) {
        if page >= self.project.pages.len() {
            return;
        }
        self.checkpoint("paste-page");
        self.batch = true;
        let was = self.project.clone();
        let cells: Vec<(u16, u16)> = self.project.pages[page]
            .cells
            .iter()
            .map(|c| (c.row, c.col))
            .collect();
        for (r, c) in cells {
            self.clear_cell(page, r, c);
        }
        {
            let p = &mut Arc::make_mut(&mut self.project).pages[page];
            p.rows = clip.rows;
            p.cols = clip.cols;
        }
        for (r, c, cart) in &clip.carts {
            self.paste_into(page, *r, *c, cart, &was);
        }
        self.batch = false;
        self.mark_dirty();
    }

    /// Moves a page to a new position in the page order (current page follows it).
    pub fn move_page(&mut self, from: usize, to: usize) {
        let n = self.project.pages.len();
        if from >= n || to >= n || from == to {
            return;
        }
        self.checkpoint("move-page");
        let current = self.project.pages[self.current_page].id;
        let p = Arc::make_mut(&mut self.project).pages.remove(from);
        Arc::make_mut(&mut self.project).pages.insert(to, p);
        if let Some(i) = self.project.pages.iter().position(|p| p.id == current) {
            self.current_page = i;
        }
        self.mark_dirty();
    }

    pub fn rename_page(&mut self, page: usize, name: &str) {
        if self.project.pages.get(page).is_some_and(|p| p.name != name) {
            self.checkpoint(&format!("rename-page:{page}"));
        }
        if let Some(p) = Arc::make_mut(&mut self.project).pages.get_mut(page)
            && p.name != name
        {
            p.name = name.to_string();
            self.mark_dirty();
        }
    }

    /// Resizes a page grid; refuses if carts would fall outside.
    pub fn resize_page(&mut self, page: usize, rows: u16, cols: u16) -> Result<(), ControlError> {
        let p = self
            .project
            .pages
            .get(page)
            .ok_or_else(|| ControlError::Invalid("no such page".into()))?;
        // Within 10 rows by 20 columns; an older page beyond that may still shrink.
        let (max_r, max_c) = bubble_project::validate::grid_limit(p.rows, p.cols);
        if !(1..=max_r).contains(&rows) || !(1..=max_c).contains(&cols) {
            return Err(ControlError::Invalid(format!(
                "a grid has at most {max_r} rows and {max_c} columns"
            )));
        }
        if p.cells.iter().any(|c| c.row >= rows || c.col >= cols) {
            return Err(ControlError::Invalid(
                "tiles would fall outside the new grid; move or clear them first".into(),
            ));
        }
        if (p.rows, p.cols) != (rows, cols) {
            self.checkpoint(&format!("resize-page:{page}"));
            let p = &mut Arc::make_mut(&mut self.project).pages[page];
            p.rows = rows;
            p.cols = cols;
            self.mark_dirty();
        }
        Ok(())
    }

    /// Creates (or finds) an exclusive group by name.
    pub fn ensure_group(&mut self, name: &str) -> Uuid {
        self.checkpoint("group");
        if let Some(g) = self.project.groups.iter().find(|g| g.name == name) {
            return g.id;
        }
        let id = Uuid::new_v4();
        Arc::make_mut(&mut self.project).groups.push(ExclusiveGroup {
            id,
            name: name.into(),
            color: None,
            extra: Extra::new(),
        });
        self.mark_dirty();
        id
    }

    /// Replaces the exclusive group list (rename, add, remove). Carts that referred to
    /// a removed group lose their group.
    pub fn set_groups(&mut self, groups: Vec<ExclusiveGroup>) {
        if groups == self.project.groups {
            return;
        }
        self.checkpoint("groups");
        let ids: std::collections::HashSet<Uuid> = groups.iter().map(|g| g.id).collect();
        Arc::make_mut(&mut self.project).groups = groups;
        for page in &mut Arc::make_mut(&mut self.project).pages {
            for cell in &mut page.cells {
                if cell.cart.group.is_some_and(|g| !ids.contains(&g)) {
                    cell.cart.group = None;
                }
            }
        }
        self.mark_dirty();
    }

    /// Adds an unnamed group (shown as "G<n>") and returns its id.
    /// Tests output `output` (D-75): stops at once whatever plays on it, then loops the
    /// signal, one voice per channel through its attenuation and limiter as a tile
    /// plays. One test at a time: another output's stops first. False when the output
    /// is not available.
    pub fn start_output_test(&mut self, output: usize, signal: bubble_engine::TestSignal) -> bool {
        let Some((channels, rate)) = self.output_test_shape(output) else {
            return false;
        };
        let buffers = bubble_engine::test_buffers(signal, channels, rate);
        self.start_output_test_with(output, signal, buffers)
    }

    /// The tested output's channels and the rate, to build its buffers with the lock
    /// let go (they take a moment on a slow tablet; MIDI waits for the lock).
    pub fn output_test_shape(&self, output: usize) -> Option<(u16, u32)> {
        let route = self.routes.get(output)?;
        (route.engine < self.engines.len()).then(|| (route.channels, self.rate()))
    }

    /// [`Self::start_output_test`] with the buffers built already (one per channel, at
    /// the rate from [`Self::output_test_shape`]).
    pub fn start_output_test_with(
        &mut self,
        output: usize,
        signal: bubble_engine::TestSignal,
        buffers: Vec<Vec<f32>>,
    ) -> bool {
        let Some(route) = self.routes.get(output).copied() else {
            return false;
        };
        if route.engine >= self.engines.len() {
            return false;
        }
        // Checked before anything is stopped: a test that cannot start must not have cut
        // the tiles playing on this output (the routes may have changed since the buffers
        // were made).
        if buffers.len() != route.channels as usize {
            return false;
        }
        let muted = match &self.test {
            // Switching Tone and Ident keeps the mutes; a new output starts with none.
            Some(t) if t.output == output => t.muted.clone(),
            _ => vec![false; route.channels as usize],
        };
        self.stop_output_test();
        // Whatever plays on this output stops now (another output sharing its channels
        // is stopped too: it would sound over the test).
        let mut keys = Vec::new();
        self.engines[route.engine].status().for_each_voice(|v| keys.push(v.cart));
        let span = |r: &Route| r.offset..r.offset + r.channels;
        for k in keys {
            let Some(id) = self.by_key.get(&k.0).copied() else { continue };
            let Some(cart) = self.project.cart(id).cloned() else { continue };
            let r = self.route_for(&cart);
            let (a, b) = (span(&r), span(&route));
            if r.engine == route.engine && a.start < b.end && b.start < a.end {
                self.send_to(route.engine, EngineCommand::Kill { target: StopTarget::Cart(k) });
            }
        }
        let rate = self.rate();
        for (c, buf) in buffers.into_iter().enumerate() {
            let audio = bubble_engine::Playable::resident(bubble_engine::SampleBuffer::from_interleaved(
                rate, 1, buf,
            ));
            let params = PlayParams {
                gain: if muted.get(c).copied().unwrap_or(false) { 0.0 } else { 1.0 },
                looping: true,
                // No page or group: Stop page leaves it, Stop all ends it.
                page: u32::MAX,
                output_offset: route.offset + c as u16,
                output_channels: 1,
                ..PlayParams::default()
            };
            self.send_to(
                route.engine,
                EngineCommand::Play {
                    cart: CartKey(TEST_KEY + c as u32),
                    audio,
                    stream: None,
                    params,
                },
            );
        }
        self.test = Some(OutputTest {
            output,
            signal,
            muted,
            started: std::time::Instant::now(),
        });
        true
    }

    /// Mutes or unmutes one channel of the running test (ramped, the loop carries on).
    pub fn mute_test_channel(&mut self, channel: usize, muted: bool) {
        let Some(t) = &mut self.test else { return };
        let Some(m) = t.muted.get_mut(channel) else { return };
        *m = muted;
        let engine = self.routes.get(t.output).map_or(0, |r| r.engine);
        self.send_to(
            engine,
            EngineCommand::SetGain {
                cart: CartKey(TEST_KEY + channel as u32),
                gain: if muted { 0.0 } else { 1.0 },
            },
        );
    }

    /// Ends the test, if one runs (at once, with the anti-click ramp).
    pub fn stop_output_test(&mut self) {
        let Some(t) = self.test.take() else { return };
        let engine = self.routes.get(t.output).map_or(0, |r| r.engine);
        for c in 0..t.muted.len().max(6) {
            self.send_to(
                engine,
                EngineCommand::Kill {
                    target: StopTarget::Cart(CartKey(TEST_KEY + c as u32)),
                },
            );
        }
    }

    /// The running test: which output, what, and its mutes. None once its voices are
    /// gone however that happened (a tile's Stop others, a device lost), after the
    /// moment they take to start.
    pub fn output_test(&self) -> Option<&OutputTest> {
        let t = self.test.as_ref()?;
        let sounding = (0..t.muted.len() as u32).any(|c| self.sounding(CartKey(TEST_KEY + c)));
        (sounding || t.started.elapsed() < std::time::Duration::from_millis(500)).then_some(t)
    }

    // ----- Step to next (D-77) ---------------------------------------------

    /// Where the border's place is kept: the page shown (Active page) or the range.
    fn step_slot(&self) -> usize {
        match self.project.settings.step_to_next.scope {
            bubble_project::StepScope::ActivePage => self.current_page,
            bubble_project::StepScope::Range => usize::MAX,
        }
    }

    /// The tiles Step to next plays, in number order: those in scope that can play.
    /// Empty and muted tiles, missing or refused files, and tiles another tile's Play
    /// next starts are skipped; control tiles play.
    fn step_tiles(&self) -> Vec<StepTile> {
        let st = &self.project.settings.step_to_next;
        let p = &self.project;
        // Tiles a Play next will start.
        let mut chained: HashSet<Uuid> = HashSet::new();
        for (pi, page) in p.pages.iter().enumerate() {
            for cell in &page.cells {
                match cell.cart.play_next.as_deref() {
                    Some("next_cell") => {
                        let idx = cell.row as u32 * page.cols as u32 + cell.col as u32 + 1;
                        let (r, c) = ((idx / page.cols as u32) as u16, (idx % page.cols as u32) as u16);
                        if let Some(n) = p.pages[pi].cell(r, c) {
                            chained.insert(n.cart.id);
                        }
                    }
                    Some(id) => {
                        if let Ok(id) = Uuid::parse_str(id) {
                            chained.insert(id);
                        }
                    }
                    None => {}
                }
            }
        }
        let mut out = Vec::new();
        for (pi, page) in p.pages.iter().enumerate() {
            if st.scope == bubble_project::StepScope::ActivePage && pi != self.current_page {
                continue;
            }
            for cell in &page.cells {
                let number = p.cell_number(pi, cell.row, cell.col);
                if st.scope == bubble_project::StepScope::Range && !(st.from..=st.to).contains(&number) {
                    continue;
                }
                let c = &cell.cart;
                let plays = c.control.is_some()
                    || (!c.muted
                        && c.asset.is_some_and(|a| {
                            !matches!(
                                self.assets.state(a),
                                Some(AssetState::Missing { .. } | AssetState::Error { .. })
                            )
                        }));
                if plays && !chained.contains(&c.id) {
                    out.push(StepTile { number, page: pi, cart: c.id });
                }
            }
        }
        out.sort_by_key(|t| t.number);
        out
    }

    /// Whether Step to next can be used: on, and (Range) From not after To with a
    /// tile that can play between them. Settings shows the numbers in red otherwise.
    pub fn step_valid(&self) -> bool {
        self.step_usable().is_some()
    }

    /// The tiles in scope, when the range is sound and one of them can play (one scan).
    fn step_usable(&self) -> Option<Vec<StepTile>> {
        let st = &self.project.settings.step_to_next;
        let range_ok = st.scope == bubble_project::StepScope::ActivePage || st.from <= st.to;
        let tiles = if range_ok { self.step_tiles() } else { Vec::new() };
        (!tiles.is_empty()).then_some(tiles)
    }

    /// The tile the border marks, at index `i` of `tiles`.
    fn step_mark_in(&self, tiles: &[StepTile]) -> Option<usize> {
        let first = tiles.first()?;
        let pos = self.step_pos.get(&self.step_slot()).copied().unwrap_or(first.number);
        Some(match tiles.iter().position(|t| t.number >= pos) {
            Some(i) => i,
            None if self.project.settings.step_to_next.looping => 0,
            None => tiles.len() - 1,
        })
    }

    /// The tile to play next (the white border), when Step to next is on and usable.
    pub fn step_mark(&self) -> Option<Uuid> {
        if !self.project.settings.step_to_next.enabled {
            return None;
        }
        let tiles = self.step_usable()?;
        self.step_mark_in(&tiles).map(|i| tiles[i].cart)
    }

    /// Play: plays the marked tile as any trigger would and moves the border on at
    /// once (to the first again with Loop; without, it stays on the last). A range
    /// crossing pages shows the page of the tile that plays.
    pub fn step_play(&mut self, source: TriggerSource) -> bool {
        if !self.project.settings.step_to_next.enabled {
            return false;
        }
        let Some(tiles) = self.step_usable() else { return false };
        let Some(i) = self.step_mark_in(&tiles) else { return false };
        let t = tiles[i];
        let next = match tiles.get(i + 1) {
            Some(n) => n.number,
            None if self.project.settings.step_to_next.looping => tiles[0].number,
            None => t.number,
        };
        let slot = self.step_slot();
        self.step_pos.insert(slot, next);
        if t.page != self.current_page {
            self.set_current_page(t.page);
        }
        self.trigger(t.cart, source, None)
    }

    /// Puts the border on `cart` when Step to next can play it (Edit mode's selection
    /// on the way back to Show mode). Returns whether it moved there.
    pub fn step_set(&mut self, cart: Uuid) -> bool {
        if !self.project.settings.step_to_next.enabled {
            return false;
        }
        let Some(t) = self.step_usable().and_then(|ts| ts.into_iter().find(|t| t.cart == cart)) else {
            return false;
        };
        let slot = self.step_slot();
        self.step_pos.insert(slot, t.number);
        if t.page != self.current_page {
            self.set_current_page(t.page);
        }
        true
    }

    /// Reset: the border back to the first tile; nothing stops.
    pub fn step_reset(&mut self) {
        let slot = self.step_slot();
        self.step_pos.remove(&slot);
    }

    /// Show or Edit mode, from the window: Step to next's Play and Reset keys and notes
    /// do nothing in Edit mode (D-77).
    pub fn set_show_mode(&mut self, show: bool) {
        self.step_show = show;
    }

    /// Left and Right outside Edit mode: the border one tile back or on, in number
    /// order, or across pages in a range that crosses them (the window follows).
    /// Returns false when Step to next is not in use (the arrows then do nothing).
    pub fn step_move(&mut self, delta: i32) -> bool {
        if !self.project.settings.step_to_next.enabled {
            return false;
        }
        let Some(tiles) = self.step_usable() else { return false };
        let Some(i) = self.step_mark_in(&tiles) else { return false };
        let j = (i as i64 + delta as i64).clamp(0, tiles.len() as i64 - 1) as usize;
        self.step_go(tiles[j]);
        true
    }

    /// Up and Down outside Edit mode: the border to the tile above or below in the same
    /// column, past cells it cannot play, and on to the next or previous page when the
    /// range crosses pages. Stays where it is when there is none that way. Returns false
    /// when Step to next is not in use.
    pub fn step_move_row(&mut self, down: bool) -> bool {
        if !self.project.settings.step_to_next.enabled {
            return false;
        }
        let Some(tiles) = self.step_usable() else { return false };
        let Some(i) = self.step_mark_in(&tiles) else { return false };
        let from = tiles[i];
        let Some((page, row, col)) = self.project.cart_position(from.cart) else { return true };
        let by_number: HashMap<u32, StepTile> = tiles.iter().map(|t| (t.number, *t)).collect();
        let p = &self.project;
        let range = p.settings.step_to_next.scope == bubble_project::StepScope::Range;
        // The cells of this column, from the tile on, the way the arrow points.
        let mut cells: Vec<(usize, u16)> = Vec::new();
        let pages: Vec<usize> = if !range {
            vec![page]
        } else if down {
            (page..p.pages.len()).collect()
        } else {
            (0..=page).rev().collect()
        };
        for pi in pages {
            let rows = p.pages[pi].rows;
            if col >= p.pages[pi].cols {
                continue;
            }
            let all: Vec<u16> = if down { (0..rows).collect() } else { (0..rows).rev().collect() };
            for r in all {
                let past = if down { r > row } else { r < row };
                if pi != page || past {
                    cells.push((pi, r));
                }
            }
        }
        let to = cells
            .into_iter()
            .find_map(|(pi, r)| by_number.get(&p.cell_number(pi, r, col)).copied());
        if let Some(to) = to {
            self.step_go(to);
        }
        true
    }

    /// The border to `to`, showing its page.
    fn step_go(&mut self, to: StepTile) {
        let slot = self.step_slot();
        self.step_pos.insert(slot, to.number);
        if to.page != self.current_page {
            self.set_current_page(to.page);
        }
    }

    /// Waits for the next key or note for Play or Reset (Settings' Learn).
    pub fn learn_step(&mut self, which: Option<StepTrigger>) {
        self.step_learn = which;
        self.step_refused = None;
        if which.is_some() {
            self.learn = None;
        }
    }

    pub fn step_learning(&self) -> Option<StepTrigger> {
        self.step_learn
    }

    /// Why the last Learn was refused ("In use by tile 12"), once.
    pub fn take_step_refused(&mut self) -> Option<String> {
        self.step_refused.take()
    }

    /// Takes `source` for Play or Reset, unless a tile (or the other trigger) uses it.
    fn set_step_source(&mut self, which: StepTrigger, source: BindingSource) {
        let same = |a: &BindingSource| crate::input::describe(a) == crate::input::describe(&source);
        let tile = self.project.bindings.iter().find(|b| same(&b.source)).map(|b| {
            b.targets
                .first()
                .and_then(|id| self.project.cart_position(*id))
                .map(|(p, r, c)| self.project.cell_number(p, r, c))
        });
        let st = &self.project.settings.step_to_next;
        let other = match which {
            StepTrigger::Play => &st.reset,
            StepTrigger::Reset => &st.play,
        };
        if let Some(n) = tile {
            self.step_refused = Some(match n {
                Some(n) => format!("In use by tile {n}"),
                None => "In use by a tile".into(),
            });
            return;
        }
        if other.iter().any(same) {
            self.step_refused = Some(match which {
                StepTrigger::Play => "In use by Reset".into(),
                StepTrigger::Reset => "In use by Play".into(),
            });
            return;
        }
        self.checkpoint("step-trigger");
        let kind = std::mem::discriminant(&source);
        let st = &mut Arc::make_mut(&mut self.project).settings.step_to_next;
        let list = match which {
            StepTrigger::Play => &mut st.play,
            StepTrigger::Reset => &mut st.reset,
        };
        // One key and one note each: a new one replaces the old of its kind.
        list.retain(|s| std::mem::discriminant(s) != kind);
        list.push(source);
        self.mark_dirty();
    }

    /// Removes Play's or Reset's key (`key`) or MIDI note.
    pub fn clear_step_trigger(&mut self, which: StepTrigger, key: bool) {
        let is = |s: &BindingSource| matches!(s, BindingSource::Key { .. }) == key;
        let st = &self.project.settings.step_to_next;
        let list = match which {
            StepTrigger::Play => &st.play,
            StepTrigger::Reset => &st.reset,
        };
        if !list.iter().any(is) {
            return;
        }
        self.checkpoint("step-trigger");
        let st = &mut Arc::make_mut(&mut self.project).settings.step_to_next;
        match which {
            StepTrigger::Play => st.play.retain(|s| !is(s)),
            StepTrigger::Reset => st.reset.retain(|s| !is(s)),
        }
        self.mark_dirty();
    }

    /// Moves every tile of group `from` to group `to` (one undo step); returns how many.
    pub fn move_group(&mut self, from: Uuid, to: Uuid) -> usize {
        let has = |id| self.project.groups.iter().any(|g| g.id == id);
        let matched = self.project.carts().any(|(_, c)| c.cart.group == Some(from));
        if from == to || !has(from) || !has(to) || !matched {
            return 0;
        }
        self.checkpoint("move-group");
        let mut n = 0;
        for page in &mut Arc::make_mut(&mut self.project).pages {
            for cell in &mut page.cells {
                if cell.cart.group == Some(from) {
                    cell.cart.group = Some(to);
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.mark_dirty();
            self.info(format!("Moved {n} tile(s) to another group"));
        }
        n
    }

    pub fn add_group(&mut self) -> Uuid {
        self.checkpoint("group");
        let id = Uuid::new_v4();
        Arc::make_mut(&mut self.project).groups.push(ExclusiveGroup {
            id,
            name: String::new(),
            color: None,
            extra: Extra::new(),
        });
        self.mark_dirty();
        id
    }

    /// Bindings that target `cart`.
    pub fn bindings_for(&self, cart: Uuid) -> Vec<&Binding> {
        self.project
            .bindings
            .iter()
            .filter(|b| b.targets.contains(&cart))
            .collect()
    }

    /// Sets the single binding of this source kind (key or MIDI) for `cart`: its
    /// trigger, or (with [`Action::Outro`]) its Outro's, each kept apart.
    pub fn set_binding(&mut self, cart: Uuid, source: BindingSource, action: Action) {
        self.checkpoint("binding");
        let same_kind =
            |s: &BindingSource| std::mem::discriminant(s) == std::mem::discriminant(&source);
        let outro = action == Action::Outro;
        self.unbind(cart, |b| {
            same_kind(&b.source) && (b.action == Action::Outro) == outro
        });
        Arc::make_mut(&mut self.project).bindings.push(Binding {
            id: Uuid::new_v4(),
            source,
            action,
            targets: vec![cart],
            policy: None,
            scope: None,
            velocity_to_gain: false,
            extra: Extra::new(),
        });
        self.mark_dirty();
    }

    /// Removes bindings of `cart` (all kinds when `key` is None, else key or MIDI only),
    /// its trigger's or (`outro`) its Outro's.
    pub fn clear_bindings(&mut self, cart: Uuid, key: Option<bool>, outro: bool) {
        self.checkpoint("binding-clear");
        let changed = self.unbind(cart, |b| {
            let is_key = matches!(b.source, BindingSource::Key { .. });
            key.is_none_or(|k| k == is_key) && (b.action == Action::Outro) == outro
        });
        if changed {
            self.mark_dirty();
        }
    }

    /// Puts `cart`'s bindings back as `saved` (from [`Self::bindings_for`]) had them:
    /// Tile setup's Cancel, so a key or note learned or cleared there comes undone
    /// (B-108). Does nothing when they already match.
    pub fn restore_bindings(&mut self, cart: Uuid, saved: &[Binding]) {
        // Another session came in meanwhile (Restore from Backup): not this one's cart.
        if self.project.cart(cart).is_none() {
            return;
        }
        let key = |b: &Binding| (b.id, b.source.clone(), b.action);
        let mut now: Vec<_> = self.bindings_for(cart).into_iter().map(key).collect();
        let mut was: Vec<_> = saved.iter().map(key).collect();
        now.sort_by_key(|k| k.0);
        was.sort_by_key(|k| k.0);
        if now == was {
            return;
        }
        self.checkpoint("binding-restore");
        self.unbind(cart, |_| true);
        let p = Arc::make_mut(&mut self.project);
        for b in saved {
            match p.bindings.iter_mut().find(|x| x.id == b.id) {
                Some(x) => {
                    if !x.targets.contains(&cart) {
                        x.targets.push(cart);
                    }
                }
                None => p.bindings.push(Binding {
                    targets: vec![cart],
                    ..b.clone()
                }),
            }
        }
        self.mark_dirty();
    }

    /// Takes `cart` off every binding `which` picks: a binding shared with other carts
    /// (an imported hotkey for several carts) keeps them, one for this cart alone goes.
    /// Returns whether anything changed.
    fn unbind(&mut self, cart: Uuid, which: impl Fn(&Binding) -> bool) -> bool {
        let mut changed = false;
        for b in Arc::make_mut(&mut self.project).bindings.iter_mut() {
            if b.targets.contains(&cart) && which(b) {
                b.targets.retain(|t| *t != cart);
                changed = true;
            }
        }
        // Bindings with targets of their own kind (page changes, Stop All) never had any;
        // a cart's trigger or Outro left with none goes (as `forget_cart_bindings`).
        Arc::make_mut(&mut self.project).bindings.retain(|b| {
            !b.targets.is_empty() || !(needs_targets(b.action) || b.action == Action::Outro)
        });
        changed
    }

    /// Other carts bound to the same source (duplicate warning in the UI).
    pub fn duplicates_of(&self, source: &BindingSource, except: Uuid) -> Vec<Uuid> {
        self.project
            .bindings
            .iter()
            .filter(|b| &b.source == source)
            .flat_map(|b| b.targets.iter().copied())
            .filter(|t| *t != except)
            .collect()
    }

    /// Points a missing asset at `file` and auto-relinks others from the same move.
    ///
    /// Looks at the disk under the lock; the app uses [`Self::prepare_relink`] off it and
    /// [`Self::relink_prepared`].
    pub fn relink(&mut self, asset: Uuid, file: &Path) -> Result<usize, ControlError> {
        let prepared = Self::prepare_relink(&self.project, self.project_dir().as_deref(), asset, file)?;
        self.relink_prepared(prepared)
    }

    /// Works out a relink on a copy of the session, which fingerprints the new file and
    /// looks for the other missing ones (a folder walk). Takes no lock: pass
    /// [`Self::project_shared`] and [`Self::project_dir`].
    pub fn prepare_relink(
        project: &Project,
        dir: Option<&Path>,
        asset: Uuid,
        file: &Path,
    ) -> Result<PreparedRelink, ControlError> {
        let mut copy = project.clone();
        let report = relink(&mut copy, dir, asset, file)?;
        let changes = report
            .relinked
            .iter()
            .filter_map(|id| copy.asset(*id).cloned())
            .collect();
        Ok(PreparedRelink {
            asset,
            file: file.to_path_buf(),
            dir: dir.map(Path::to_path_buf),
            changes,
        })
    }

    /// Applies a relink worked out by [`Self::prepare_relink`]: only copies the new
    /// places over, so it is quick.
    pub fn relink_prepared(&mut self, prepared: PreparedRelink) -> Result<usize, ControlError> {
        self.checkpoint("relink");
        let dir = self.project_dir();
        // The session moved folders since: the paths would be wrong, so work it out again.
        let prepared = if prepared.dir == dir {
            prepared
        } else {
            Self::prepare_relink(&self.project, dir.as_deref(), prepared.asset, &prepared.file)?
        };
        let mut relinked = Vec::new();
        for r in prepared.changes {
            if let Some(a) = Arc::make_mut(&mut self.project).asset_mut(r.id) {
                a.path = r.path;
                a.absolute_hint = r.absolute_hint;
                a.pasted = false;
                // Only the file chosen was fingerprinted; the others kept theirs.
                if r.id == prepared.asset {
                    a.fingerprint = r.fingerprint;
                }
                relinked.push(r.id);
            }
        }
        for id in &relinked {
            self.assets.arm(&self.project, dir.as_deref(), *id);
        }
        self.mark_dirty();
        self.info(format!("Relinked {} file(s)", relinked.len()));
        Ok(relinked.len())
    }

    /// The file each asset resolves to, for assets that can be found.
    pub fn asset_files(&self) -> Vec<(Uuid, PathBuf)> {
        asset_files_of(&self.project, self.project_dir().as_deref())
    }

    /// Assets whose files live outside the session folder (to be collected into it).
    pub fn external_assets(&self) -> Vec<(Uuid, PathBuf)> {
        let Some(dir) = self.project_dir() else {
            return Vec::new();
        };
        self.asset_files()
            .into_iter()
            .filter(|(_, p)| !bubble_project::session::is_inside(p, &dir))
            .collect()
    }

    /// The session's files from elsewhere have been copied into its folder: as
    /// [`Self::retarget_prepared`], and those of pasted carts as [`Self::arrive`].
    pub fn collected(&mut self, prepared: PreparedMoves) {
        self.replace_files(prepared.collecting(), &[]);
    }

    /// Points assets at copies of their files (same audio), e.g. after collecting them
    /// into the session's Audio folder. Not an undo step: the audio is unchanged, and
    /// what undo and redo bring back plays the copies too.
    ///
    /// Fingerprints the files under the lock; the app uses [`Self::prepare_moves`] off it.
    pub fn retarget_assets(&mut self, moves: &[(Uuid, PathBuf)]) {
        let prepared = Self::prepare_moves(self.project_dir().as_deref(), moves);
        self.retarget_prepared(prepared);
    }

    /// Looks at the files assets are to move to (fingerprints, up to 2 MiB each). Takes
    /// no lock; `dir` is [`Self::project_dir`].
    pub fn prepare_moves(dir: Option<&Path>, moves: &[(Uuid, PathBuf)]) -> PreparedMoves {
        let refs = moves
            .iter()
            .filter_map(|(id, file)| Some((*id, make_asset_ref(dir, file).ok()?)))
            .collect();
        PreparedMoves {
            dir: dir.map(Path::to_path_buf),
            moves: moves.to_vec(),
            refs,
            of: None,
            collecting: false,
            steps: Vec::new(),
            put: Put::default(),
        }
    }

    /// [`Self::prepare_moves`] for converted files.
    pub fn prepare_conversions(dir: Option<&Path>, done: &[Conversion]) -> PreparedMoves {
        let moves: Vec<_> = done.iter().map(|d| (d.asset, d.file.clone())).collect();
        Self::prepare_moves(dir, &moves)
    }

    /// [`Self::retarget_assets`] for files looked at already.
    pub fn retarget_prepared(&mut self, prepared: PreparedMoves) {
        self.replace_files(prepared, &[]);
    }

    /// Whether what was made ready for undo and redo can be put in as it is: if an asset has
    /// been given another file since, it is better made again, off the lock.
    pub fn still_fits(&self, prepared: &PreparedMoves, done: &[Conversion]) -> bool {
        prepared.steps.is_empty()
            || prepared.dir == self.project_dir()
                && what_goes_in(&self.project, prepared, done).0.is_as(&prepared.put)
    }

    /// How many undo and redo steps files were put into under the lock, as they were not made
    /// ready before it.
    pub fn steps_put_in_late(&self) -> usize {
        self.steps_late
    }

    /// The files of `prepared` take the place of those the session has, `done` of them
    /// converted. What undo and redo bring back plays them too.
    ///
    /// Triggers wait for this (it is under the lock), and there may be hundreds of files
    /// and a hundred steps: the steps are made ready off it ([`PreparedMoves::put_in`]), and
    /// one that was not is gone through once, for all the files together.
    fn replace_files(&mut self, prepared: PreparedMoves, done: &[Conversion]) {
        let prepared = self.looked_at_here(prepared);
        let (put, others) = what_goes_in(&self.project, &prepared, done);
        // Not where it was made from other files than the session has now.
        let made = if put.is_as(&prepared.put) {
            prepared.steps
        } else {
            free_apart(prepared.steps);
            Vec::new()
        };
        self.put_in_steps(made, &put);
        let Put { mut files, arrived } = put;
        self.are_here(arrived, &others, &prepared.moves);
        self.converted.extend(done.iter().filter_map(|d| files.get(&d.asset)).cloned());
        files.retain(|_, f| f.was.path != f.is.path || f.rates.is_some());
        let put = Put { files, ..Put::default() };
        put_files_in(&mut self.project, &put);
        let mut files = put.files;
        files.retain(|_, f| f.was.path != f.is.path);
        if files.is_empty() {
            return;
        }
        // Known to be there, just looked at. The others play what they did.
        let moved = prepared.moves.into_iter().filter(|(id, _)| files.contains_key(id));
        let found = moved.map(|(id, file)| (id, file, false)).collect();
        self.assets.arm_files(&self.project, found);
        self.mark_dirty();
    }

    /// The sample rates (from, to) `file` was converted between until its asset had the file
    /// `now`: points counted in it are put right with [`rescale_points`], one after the
    /// other.
    pub fn rates_since(&self, file: &AssetRef, now: &AssetRef) -> Vec<(u32, u32)> {
        let mut at = file;
        let mut rates = Vec::new();
        for f in &self.converted {
            if same_source(at, now) {
                break;
            }
            if f.was.id == now.id && same_source(at, &f.was) {
                at = &f.is;
                rates.extend(f.rates);
            }
        }
        rates
    }

    /// Points assets at converted copies of their files (WAV at another sample
    /// rate). Points in a file are stored in its frames, so every cart using a converted
    /// asset has its trim and sections rescaled from `from_rate` to `to_rate`. Not an undo
    /// step: what undo and redo bring back plays the converted file too, so it is changed
    /// in the same way.
    pub fn apply_conversions(&mut self, done: &[Conversion]) {
        let prepared = Self::prepare_conversions(self.project_dir().as_deref(), done);
        self.apply_conversions_prepared(done, prepared);
    }

    /// [`Self::apply_conversions`] for files looked at already
    /// ([`Self::prepare_conversions`]).
    pub fn apply_conversions_prepared(&mut self, done: &[Conversion], prepared: PreparedMoves) {
        self.replace_files(prepared, done);
        self.mark_dirty();
    }

    /// Re-resolves and reloads every asset (e.g. after files were edited).
    pub fn refresh_assets(&mut self) {
        self.rearm();
    }

    // ----- helpers --------------------------------------------------------

    /// Stops at once every voice whose cart is no longer in the session: those the
    /// engine shows, and those sent a Play too recently for its status to show yet.
    fn stop_orphans(&mut self) {
        let mut gone: Vec<CartKey> = Vec::new();
        let by_key = &self.by_key;
        let project = &self.project;
        self.for_each_voice(|v| {
            let orphan = by_key
                .get(&v.cart.0)
                .is_none_or(|id| project.cart(*id).is_none());
            if orphan && !gone.contains(&v.cart) {
                gone.push(v.cart);
            }
        });
        let now = std::time::Instant::now();
        self.recent_plays
            .retain(|(_, t)| now.duration_since(*t).as_millis() < 500);
        for (id, _) in &self.recent_plays {
            if self.project.cart(*id).is_none()
                && let Some(k) = self.keys.get(id)
                && !gone.contains(k)
            {
                gone.push(*k);
            }
        }
        for key in gone {
            self.send(EngineCommand::Kill {
                target: StopTarget::Cart(key),
            });
        }
    }

    fn rebuild_keys(&mut self) {
        let ids: Vec<Uuid> = self.project.carts().map(|(_, c)| c.cart.id).collect();
        for id in ids {
            self.key(id);
        }
    }

    fn key(&mut self, cart: Uuid) -> CartKey {
        if let Some(k) = self.keys.get(&cart) {
            return *k;
        }
        let k = CartKey(self.next_key);
        self.next_key += 1;
        self.keys.insert(cart, k);
        self.by_key.insert(k.0, cart);
        k
    }

    fn label(&self, cart: Uuid) -> String {
        self.project
            .cart(cart)
            .map(|c| display_label(c, &self.project))
            .unwrap_or_default()
    }

    fn info(&mut self, msg: String) {
        self.log_push(None, String::new(), LogKind::Info(msg));
    }

    fn log_push(&mut self, cart: Option<Uuid>, label: String, kind: LogKind) {
        self.log_push_by(cart, label, kind, None);
    }

    /// As `log_push`, with what triggered it (a refused cart).
    fn log_push_by(
        &mut self,
        cart: Option<Uuid>,
        label: String,
        kind: LogKind,
        source: Option<TriggerSource>,
    ) {
        self.log_total += 1;
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry {
            time: SystemTime::now(),
            cart,
            label,
            input: if matches!(kind, LogKind::Started(_) | LogKind::Rejected(_)) {
                self.input_name.clone()
            } else {
                None
            },
            kind,
            voice: None,
            source,
        });
    }
}

fn needs_targets(a: Action) -> bool {
    matches!(
        a,
        Action::Play | Action::Stop | Action::Toggle | Action::Pause
    )
}

/// A new cart's label from its file name: underscores read as spaces.
/// "Prepared_to_Misbehave_Inst" gives "Prepared to Misbehave Inst".
pub fn label_from_file_name(stem: &str) -> String {
    let spaced = stem.replace('_', " ");
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The file of each asset found on disk. Looks at the disk, so call it with a copy of
/// the project, not holding the session's lock.
pub fn asset_files_of(project: &Project, dir: Option<&Path>) -> Vec<(Uuid, PathBuf)> {
    let mut resolver = bubble_project::Resolver::new(dir, project);
    project
        .assets
        .iter()
        .filter_map(|a| resolver.resolve(a).path().map(|p| (a.id, p.to_path_buf())))
        .collect()
}

/// Points an asset at the file `r` was made for.
fn point_at(a: &mut AssetRef, r: &AssetRef) {
    a.path.clone_from(&r.path);
    a.absolute_hint.clone_from(&r.absolute_hint);
    a.fingerprint.clone_from(&r.fingerprint);
    a.pasted = false;
}

/// Whether an asset has the same audio in two states of a session: its file is the same one,
/// or a copy of it.
fn same_source(a: &AssetRef, b: &AssetRef) -> bool {
    a.path == b.path
        || matches!((&a.fingerprint, &b.fingerprint), (Some(x), Some(y))
            if x.algo == y.algo && x.size == y.size && x.head_tail == y.head_tail)
}

/// A file that takes the place of another in the session.
#[derive(Clone, Debug)]
struct NewFile {
    was: AssetRef,
    is: AssetRef,
    /// The sample rates of the two, where the points in the file have to be counted anew.
    rates: Option<(u32, u32)>,
}

fn files_by_id(p: &Project) -> HashMap<Uuid, &AssetRef> {
    p.assets.iter().map(|a| (a.id, a)).collect()
}

/// Whether an asset has the file it had in `of`: what was made of that is for this one.
fn still_has(of: Option<&HashMap<Uuid, &AssetRef>>, a: &AssetRef) -> bool {
    of.is_none_or(|of| of.get(&a.id).is_some_and(|was| same_source(a, was)))
}

/// The files of `prepared` that take the place of one `now` has.
fn new_files(
    now: &Project,
    prepared: &PreparedMoves,
    done: &[Conversion],
) -> HashMap<Uuid, NewFile> {
    let rates: HashMap<Uuid, (u32, u32)> = done
        .iter()
        .filter(|d| d.from_rate != 0 && d.from_rate != d.to_rate)
        .map(|d| (d.asset, (d.from_rate, d.to_rate)))
        .collect();
    let of = prepared.of.as_deref().map(files_by_id);
    // One that cannot be read stays as it was, points and all.
    let new = |a: &AssetRef| {
        if !still_has(of.as_ref(), a) {
            return None;
        }
        let is = prepared.refs.get(&a.id)?.clone();
        Some((a.id, NewFile { was: a.clone(), is, rates: rates.get(&a.id).copied() }))
    };
    now.assets.iter().filter_map(new).collect()
}

/// The files of `prepared` for a session that is as `now`, and which of the pasted carts'
/// had another file in their place by the time they were copied.
fn what_goes_in(now: &Project, prepared: &PreparedMoves, done: &[Conversion]) -> (Put, Vec<Uuid>) {
    let mut put = Put { files: new_files(now, prepared, done), ..Put::default() };
    let mut others = Vec::new();
    if prepared.collecting {
        for a in now.assets.iter().filter(|a| a.pasted) {
            let Some(r) = prepared.refs.get(&a.id) else { continue };
            put.files.remove(&a.id);
            if is_other(a.fingerprint.as_ref(), r.fingerprint.as_ref()) {
                others.push(a.id);
            } else {
                put.arrived.insert(a.id, r.clone());
            }
        }
    }
    (put, others)
}

impl Put {
    /// Whether the same files take the place of the same ones. (What else a session says of
    /// a file, once it is loaded, changes nothing.)
    fn is_as(&self, other: &Put) -> bool {
        let same = |x: &NewFile, y: &NewFile| {
            (&x.was.path, &x.was.fingerprint) == (&y.was.path, &y.was.fingerprint)
                && x.is == y.is
                && x.rates == y.rates
        };
        let (a, b) = (&self.files, &other.files);
        a.len() == b.len()
            && a.iter().all(|(id, x)| b.get(id).is_some_and(|y| same(x, y)))
            && self.arrived == other.arrived
    }

    /// What takes the place of the file of `a`, and the rates that was converted between.
    fn file_for(&self, a: &AssetRef) -> Option<(&AssetRef, Option<(u32, u32)>)> {
        // Not a pasted one that has been given another file since (Locate), or whose copy an
        // earlier paste brought.
        if a.pasted
            && let Some(r) = self.arrived.get(&a.id)
        {
            return Some((r, None));
        }
        self.files.get(&a.id).filter(|f| same_source(a, &f.was)).map(|f| (&f.is, f.rates))
    }
}

/// Has a state of the session play the files of `put` where it had the audio they take the
/// place of: not where that is from before an asset was given another file (Locate).
fn put_files_in(p: &mut Arc<Project>, put: &Put) {
    if !p.assets.iter().any(|a| put.file_for(a).is_some()) {
        return;
    }
    let p = Arc::make_mut(p);
    let mut rates: HashMap<Uuid, (u32, u32)> = HashMap::new();
    for a in &mut p.assets {
        let Some((is, converted)) = put.file_for(a) else { continue };
        point_at(a, is);
        if let Some(r) = converted {
            a.meta = None;
            rates.insert(a.id, r);
        }
    }
    if rates.is_empty() {
        return;
    }
    for cart in p.pages.iter_mut().flat_map(|p| p.cells.iter_mut()).map(|c| &mut c.cart) {
        if let Some((from, to)) = cart.asset.and_then(|a| rates.get(&a)) {
            rescale_points(cart, *from, *to);
        }
    }
}

/// Every point of a cart whose file was converted, counted at its new rate.
pub fn rescale_points(cart: &mut Cart, from: u32, to: u32) {
    let scale = |start: &mut u64, end: &mut u64| {
        let at = |f: u64| (f as f64 * to as f64 / from as f64).round() as u64;
        *start = at(*start);
        *end = at(*end).max(*start + 1);
    };
    if let Some(t) = &mut cart.trim {
        scale(&mut t.in_frames, &mut t.out_frames);
    }
    if let Some(s) = &mut cart.sections {
        scale(&mut s.main.in_frames, &mut s.main.out_frames);
        for part in [&mut s.intro, &mut s.outro].into_iter().flatten() {
            scale(&mut part.in_frames, &mut part.out_frames);
        }
    }
}

/// Whether a file is known to be another one than it was.
pub fn is_other(was: Option<&Fingerprint>, is: Option<&Fingerprint>) -> bool {
    let (Some(was), Some(is)) = (was, is) else { return false };
    was.algo == is.algo && (was.size != is.size || was.head_tail != is.head_tail)
}

/// Whether two states of a session have the same pages, tiles and settings, whatever file
/// and settings `cart` has.
fn same_but_for(a: &Project, b: &Project, cart: &Cart) -> bool {
    let rest = |p: &Project| {
        let mut pages = p.pages.clone();
        for cell in pages.iter_mut().flat_map(|p| p.cells.iter_mut()) {
            if cell.cart.id == cart.id {
                cell.cart = cart.clone();
            }
        }
        pages
    };
    a.settings == b.settings && a.groups == b.groups && rest(a) == rest(b)
}

/// Label shown on a cart: explicit label, else asset title, else file name.
pub fn display_label(c: &Cart, p: &Project) -> String {
    if !c.label.is_empty() {
        return c.label.clone();
    }
    c.asset
        .and_then(|a| p.asset(a))
        .map(|a| {
            a.meta
                .as_ref()
                .and_then(|m| m.title.clone())
                .unwrap_or_else(|| {
                    a.path
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&a.path)
                        .to_string()
                })
        })
        .unwrap_or_default()
}

/// A session's name is its file's name: saved under a new one, the name inside the
/// file follows, so an older Bubble or another tool reading it agrees.
fn name_after_file(project: &mut Project, path: &Path) {
    if let Some(stem) = path.file_stem() {
        project.name = stem.to_string_lossy().into_owned();
    }
}

/// A cart's fade-in and fade-out for the engine, at `rate`. Every fade is the S-curve
/// (raised cosine), the reference player's own shape for its "Log" fades (D-69):
/// linear in dB dropped too soon and clipped the ends of songs. The curve stored with
/// a fade is kept in the session but not used (owner: no choice of curve).
fn engine_fades(c: &Cart, default_fade_out_ms: u32, rate: u32) -> (Fade, Fade) {
    let fade = |f: FadeSpec| Fade {
        frames: (f.ms as u64 * rate as u64 / 1000) as u32,
        curve: FadeCurve::RaisedCosine,
    };
    (
        c.fade_in.map(fade).unwrap_or(Fade::NONE),
        fade(c.fade_out.unwrap_or(FadeSpec::ms(default_fade_out_ms))),
    )
}

#[cfg(test)]
mod limiter_tests {
    use super::*;

    fn route(engine: usize, offset: u16, channels: u16) -> Route {
        Route {
            engine,
            offset,
            channels,
        }
    }

    #[test]
    fn each_output_is_its_own_limiter_group_on_its_device() {
        // A on Ch 1-2 and C on Ch 3-8 (5.1) of engine 0; B on engine 1.
        let routes = [route(0, 0, 2), route(1, 0, 2), route(0, 2, 6)];
        let g = limiter_groups(&routes, 0);
        assert_eq!(&g[..9], &[1, 1, 2, 2, 2, 2, 2, 2, 0]);
        let g = limiter_groups(&routes, 1);
        assert_eq!(&g[..3], &[1, 1, 0]);
    }

    #[test]
    fn outputs_sharing_channels_share_a_limiter_and_silent_ones_take_none() {
        // Two missing outputs on the stand-in's Ch 1-2, a third with nowhere to play.
        let routes = [route(0, 0, 2), route(0, 0, 2), Route::SILENT];
        let g = limiter_groups(&routes, 0);
        assert_eq!(&g[..3], &[1, 1, 0]);
    }

    #[test]
    fn channels_past_the_last_limiter_are_cut_off_not_a_panic() {
        let last = bubble_engine::LIMIT_CHANNELS as u16;
        let g = limiter_groups(&[route(0, last - 1, 6)], 0);
        assert_eq!(g[bubble_engine::LIMIT_CHANNELS - 1], 1);
        // Many outputs: group numbers stop below the table's size.
        let many: Vec<Route> = (0..last).map(|c| route(0, c, 1)).collect();
        let g = limiter_groups(&many, 0);
        assert!(g.iter().all(|x| (*x as usize) < bubble_engine::LIMIT_CHANNELS));
    }
}
