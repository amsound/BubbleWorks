//! Bubble's application state and logic: the open session, audio outputs, MIDI,
//! file dialogs, background jobs, autosave and recovery, and the [`Intent`]s an
//! interface sends. An interface owns a [`Core`], draws from [`Core::snapshot`], and
//! answers the questions in [`Core::prompts`]; nothing here draws.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bubble_control::{
    Arrived, AssetState, AttrSet, CartClip, CartRuntime, ControlError, Controller, InputEvent, MouseButton,
    PreparedFile, PreparedMoves, PreparedRelink, SaveAsDone, TriggerSource,
};
use bubble_engine::device::{AudioOutput, OutputDeviceInfo, list_output_devices};
use bubble_project::{Action, AssetRef, Cart, Project, ProjectSettings};
use uuid::Uuid;

use crate::autosave::recovery_dir;
use crate::dialogs::{FileDialogs, Purpose};
use crate::midi::MidiInputs;
use crate::prefs::Prefs;
use crate::writer::{WriteDone, WriteJob, Writer};
use crate::{cloud, crash};

mod after_save;
pub mod audio_out;
pub mod dropouts;
pub mod midi_link;
pub mod cleanup;
pub mod convert;
pub mod session;
mod tile_setup;

pub use after_save::AfterSave;
pub use session::{AfterCreate, Incoming, Job, JobControl, JobResult, NewSession, Tile, saved_text};
pub use tile_setup::TileSetup;

/// A project being read in the background: (path, opened at start-up?, result).
pub type PendingOpen = (
    PathBuf,
    bool,
    std::sync::mpsc::Receiver<Result<(Project, bubble_control::assets::Resolved), String>>,
);

pub const AUTOSAVE_EVERY: Duration = Duration::from_secs(30);
/// How often a version is kept for Restore from Backup while there are new edits.
const BACKUP_EVERY: Duration = Duration::from_secs(5 * 60);
/// An edit is autosaved once this long has passed without another.
pub const AUTOSAVE_QUIET: Duration = Duration::from_secs(2);

/// What the disk said about an intent, found before the session's lock was taken
/// ([`Core::prepare`]).
enum Prepared {
    Nothing,
    Files(Vec<std::io::Result<PreparedFile>>),
    Relink(Result<PreparedRelink, ControlError>),
    Moves(PreparedMoves),
    Arrived(Arrived),
    // Boxed: by far the largest result, and the others are passed often.
    SaveAs(Box<Result<SaveAsDone, ControlError>>),
    /// A new session's folder (and its file) made on the helper thread.
    NewSession(Result<NewSessionDone, String>),
    /// A backup read and decoded, with where its audio files are.
    Restore(Result<(Box<Project>, bubble_control::assets::Resolved), String>),
}

/// A new session's folder, made off the interface thread ([`Core::make_new_session`]).
struct NewSessionDone {
    /// The session's file (not written yet for an import or a Save As, which go on from
    /// the empty folder).
    file: PathBuf,
    /// The empty session, for one that is opened at once (an empty session, or one files
    /// are copied into).
    project: Option<Box<Project>>,
    /// Why its file could not be written, if so.
    write_error: Option<String>,
}

/// A disk check running on a helper thread for the intent at the head of the line.
struct Preparing {
    /// The session it was started for.
    key: (u64, Option<PathBuf>),
    /// How many edits that session had then (see [`Controller::edit_count`]).
    edits: u64,
    /// How many jobs had been asked for then.
    jobs: u64,
    since: Instant,
    label: &'static str,
    /// Nobody asked for it (see [`is_unasked`]).
    unasked: bool,
    /// Another session comes of it (see [`changes_session`]).
    changes: bool,
    /// What was being done and where, for saying so if it is given up on.
    action: &'static str,
    folder: String,
    /// The intent and what was found; nothing if another session was open when the
    /// helper looked.
    rx: std::sync::mpsc::Receiver<(Intent, Option<Prepared>)>,
}

/// A disk check that has not answered after this long is given up on (a network
/// folder that is gone): its late answer is ignored and the intents behind it go on.
const PREPARE_GIVE_UP: Duration = Duration::from_secs(15);


/// How often files are made ready again as the session was edited meanwhile.
const PREPARE_AGAIN: u32 = 3;

/// Said while a change waits to be asked about again (see [`Core::raise_later`]).
const ASKS_AGAIN: &str =
    "Edited meanwhile: BubbleWorks asks again when nothing is playing";

/// Why a backup that was removed is not restored.
const BACKUP_GONE: &str = "It is no longer there.";

/// How long a disk check runs before the interface says it is busy with it.
const PREPARE_SHOWN_AFTER: Duration = Duration::from_millis(300);

/// Whether an intent needs the disk looked at before it can be applied.
fn needs_disk(intent: &Intent) -> bool {
    matches!(
        intent,
        Intent::AssignFiles(..)
            | Intent::Relink(..)
            | Intent::Retarget(..)
            | Intent::Converted(..)
            | Intent::Arrived(..)
            | Intent::SaveAsWith(..)
            | Intent::CreateSession(..)
            | Intent::RestoreBackup(..)
    )
}

/// The places of pages an edit goes by.
fn page_places(intent: &mut Intent) -> Vec<&mut usize> {
    use bubble_control::ReassignScope as Scope;
    match intent {
        Intent::AssignFiles(p, ..)
        | Intent::ClearCell(p, ..)
        | Intent::Paste(p, ..)
        | Intent::CreateControl(p, ..)
        | Intent::PastePage(p, _)
        | Intent::ClearPage(p)
        | Intent::RemovePage(p)
        // (Where a page is moved to is a place, whatever page is there.)
        | Intent::MovePage(p, _)
        | Intent::ReassignOutputs(.., Scope::Page(p) | Scope::Buttons { page: p, .. }) => vec![p],
        Intent::MoveCell((a, ..), (b, ..)) => vec![a, b],
        _ => Vec::new(),
    }
}

/// The place of the tile an edit is of: the first of [`page_places`].
fn tile_place(intent: &mut Intent) -> Option<(&mut usize, &mut u16, &mut u16)> {
    match intent {
        Intent::AssignFiles(p, r, c, _) | Intent::ClearCell(p, r, c) | Intent::MoveCell((p, r, c), _) => {
            Some((p, r, c))
        }
        _ => None,
    }
}

/// An edit waiting in line, and the session it was made for.
struct Waiting {
    session: u64,
    intent: Intent,
    /// The pages it is about, for each of [`page_places`]: those before it in line may move
    /// or delete some. `None` for a place that had no page yet.
    pages: Vec<Option<Uuid>>,
    /// The tile it is of, as shown when it was made: those before it in line may move or
    /// delete that too, or take its row away.
    tile: Option<session::Tile>,
}

/// Intents that put another session in place of the open one, or save it as another. Once
/// one is on its way, leaving the session is agreed: nothing else is asked about it.
fn changes_session(intent: &Intent) -> bool {
    matches!(
        intent,
        Intent::CreateSession(..)
            | Intent::RestoreBackup(..)
            | Intent::Open(..)
            | Intent::CloseSession
    )
}

/// The change to ask about again if the session was edited while `intent` was prepared;
/// nothing if no session is about to take its place. A new session has its file by now, so
/// it only has to be opened.
fn takes_place(intent: &Intent, prepared: &Prepared) -> Option<PendingAction> {
    match (intent, prepared) {
        (Intent::RestoreBackup(chosen), Prepared::Restore(Ok(_))) => {
            Some(PendingAction::Restore(chosen.clone()))
        }
        (Intent::CreateSession(..), Prepared::NewSession(Ok(done)))
            if done.project.is_some() && done.write_error.is_none() =>
        {
            Some(PendingAction::Open(done.file.clone()))
        }
        _ => None,
    }
}

/// Intents nobody waits for: files Bubble collects or converts by itself, triggers put
/// back as Tile setup closed, and a key that waited to be learned.
fn is_unasked(intent: &Intent) -> bool {
    matches!(
        intent,
        Intent::Retarget(..)
            | Intent::Converted(..)
            | Intent::Arrived(..)
            | Intent::RestoreBindings(..)
            | Intent::TakeBackFile(..)
            | Intent::Input(..)
    )
}

/// Intents that play, stop or preview, and never wait behind a disk check: they work
/// on what is already loaded, and a trigger must never wait for a disk. (Hot keys and
/// MIDI do not come through intents at all.)
fn is_live(intent: &Intent) -> bool {
    matches!(
        intent,
        Intent::PointerDown(..)
            | Intent::EditPress(..)
            | Intent::PointerUp(..)
            | Intent::StopAll(..)
            | Intent::StopPage(..)
            | Intent::SetPage(..)
            | Intent::Trigger(..)
            | Intent::KillCart(..)
            | Intent::Input(..)
            | Intent::ReleaseHolds
            // Learning starts and ends at once, so the key pressed next is learned and
            // does not trigger. (The key itself waits in line while learning, see
            // `Core::apply`: it records an edit.)
            | Intent::LearnDefault(..)
            | Intent::LearnOutro(..)
            | Intent::LearnStep(..)
            | Intent::CancelLearn
            | Intent::LiveSpeed(..)
            | Intent::SpeedNormal(..)
            | Intent::SlowToStop(..)
            | Intent::LiveGain(..)
            | Intent::LivePan(..)
            | Intent::LiveSpeedRamp(..)
            | Intent::LiveLoop(..)
            | Intent::LiveFades(..)
            | Intent::LiveTrim(..)
            | Intent::Seek(..)
            | Intent::PreviewAt(..)
            | Intent::Preview(..)
    )
}

/// Test aid: a disk that takes its time to answer, to see the busy line.
fn test_prepare_delay() {
    if let Some(ms) = std::env::var("BUBBLE_TEST_SLOW_PREPARE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// How the log says that a problem is kept for a quiet moment (see [`Core::hold_error`]); the
/// problem's own words follow.
pub const HELD_LINE: &str = "to be said once nothing plays: ";

/// One of a tile's speeds (Speed Bar).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpeedField {
    /// What it starts at.
    Preset(f32),
    /// How long x0 takes, in ms.
    SlowDown(u32),
    /// How long x1 takes, in ms.
    SpeedUp(u32),
}

/// One of the session's settings, to be set to this whatever it is by then: another edit
/// may still be waiting, which what is shown does not have yet.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingEdit {
    ConvertToWav(bool),
    DefaultFadeOut(u32),
    DefaultRetrigger(bubble_project::Retrigger),
    Duplicates(bubble_project::DuplicatePolicy),
    BindingScope(bubble_project::Scope),
    Typeface(Option<String>),
    LabelSize(f32),
    SmallSize(f32),
    HAlign(bubble_project::HAlign),
    VAlign(bubble_project::VAlign),
    /// Step to next on, or off.
    StepOn(bool),
    StepLoop(bool),
    /// With the last tile there is: a first range is every one of them.
    StepScope(bubble_project::StepScope, u32),
    StepFrom(u32),
    StepTo(u32),
}

impl SettingEdit {
    fn apply(self, s: &mut ProjectSettings) {
        let step = &mut s.step_to_next;
        match self {
            SettingEdit::ConvertToWav(on) => s.convert_to_wav = on,
            SettingEdit::DefaultFadeOut(ms) => s.default_fade_out_ms = ms,
            SettingEdit::DefaultRetrigger(r) => s.default_retrigger = r,
            SettingEdit::Duplicates(d) => s.duplicate_binding_policy = d,
            SettingEdit::BindingScope(b) => s.binding_scope = b,
            SettingEdit::Typeface(f) => s.display.font = f,
            SettingEdit::LabelSize(v) => s.display.label_size = v,
            SettingEdit::SmallSize(v) => s.display.small_size = v,
            SettingEdit::HAlign(a) => s.display.h_align = a,
            SettingEdit::VAlign(a) => s.display.v_align = a,
            SettingEdit::StepOn(on) => step.enabled = on,
            SettingEdit::StepLoop(on) => step.looping = on,
            SettingEdit::StepScope(scope, last) => {
                step.scope = scope;
                if scope == bubble_project::StepScope::Range && step.from == 0 && step.to == 0 {
                    (step.from, step.to) = (1, last);
                }
            }
            SettingEdit::StepFrom(n) => step.from = n,
            SettingEdit::StepTo(n) => step.to = n,
        }
    }
}

/// The page a menu, a question or a file panel is about. Not its place: the pages may change
/// meanwhile. With its session, as a copy of a session has pages with the same ids.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageAt {
    pub session: u64,
    pub id: Uuid,
}

fn place_of_page(c: &Controller, id: Uuid) -> Option<usize> {
    c.project().pages.iter().position(|p| p.id == id)
}

/// Changes requested by the UI during a frame, applied after rendering.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // short-lived, a few per frame
pub enum Intent {
    RestoreBackup(crate::backups::Chosen),
    PointerDown(Uuid, MouseButton),
    /// A left click or tap on a cart in Edit mode (plays and stops).
    EditPress(Uuid),
    PointerUp(Uuid),
    StopAll(bool),
    StopPage(usize),
    SetPage(usize),
    AssignFiles(usize, u16, u16, Vec<PathBuf>),
    ClearCell(usize, u16, u16),
    MoveCell((usize, u16, u16), (usize, u16, u16)),
    /// A cart edited as a whole: as it was when that began, and as it is to be.
    ReplaceCart(Box<Cart>, Box<Cart>),
    /// The same with OK in Tile setup, and the file the tile's points are counted in.
    ReplaceCartOf(Box<Cart>, Box<Cart>, Option<Box<AssetRef>>),
    /// Set to this value whatever it is by then: another edit may still be waiting.
    SetSpeed(Uuid, SpeedField),
    RenameGroup(Uuid, String),
    RemoveGroup(Uuid),
    AddGroup,
    SetBindingAction(Uuid, Action),
    LiveSpeed(Uuid, f32),
    /// Speed bar x1: ramp back to normal speed over the cart's speed-up time.
    SpeedNormal(Uuid),
    SlowToStop(Uuid),
    ReleaseHolds,
    /// Learn a trigger with the default action for the current mouse mode.
    LearnDefault(Uuid),
    /// Learn the trigger that starts a cart's Outro.
    LearnOutro(Uuid),
    /// Remove the triggers of a cart's Outro.
    ClearOutroTrigger(Uuid),
    Setting(SettingEdit),
    AddPage,
    MovePage(usize, usize),
    ReassignOutputs(Option<String>, String, bubble_control::ReassignScope),
    /// Every tile of one group into another (Settings > Groups > Move tiles…).
    MoveGroup(uuid::Uuid, uuid::Uuid),
    /// Step to next's Learn for Play or Reset (None: cancel), and clearing one.
    LearnStep(Option<bubble_control::StepTrigger>),
    /// Its key (true) or its MIDI note (false).
    ClearStep(bubble_control::StepTrigger, bool),
    /// Add an imported project's pages to this session.
    Append(Project),
    CreateControl(usize, u16, u16, bubble_project::Control, Option<Uuid>),
    PastePage(usize, bubble_control::PageClip),
    /// The audio of pasted tiles is in the session's folder.
    Arrived(Arrived),
    RemovePage(usize),
    /// Clears every cart on a page (one undo step).
    ClearPage(usize),
    /// These two by the page itself: its place may be another by the time they are made.
    RenamePage(Uuid, String),
    /// To so many rows, columns or both: the other stays as it is by then.
    ResizePage(Uuid, Option<u16>, Option<u16>),
    CancelLearn,
    ClearBindings(Uuid, Option<bool>),
    /// A cart's bindings back as they were (Tile setup's Cancel, B-108).
    RestoreBindings(Uuid, Vec<bubble_project::Binding>),
    /// Tile setup was cancelled as a file it replaced was still being looked at.
    TakeBackFile(Box<TileSetup>),
    Relink(Uuid, PathBuf),
    Refresh,
    Input(InputEvent),
    Open(PathBuf),
    Save,
    /// Make a new session: its folder inside this one, its name as typed, whether audio
    /// added to it is converted to WAV, and what to do once it exists. The folder and
    /// file are made on a helper thread ([`Core::prepare`]).
    CreateSession(PathBuf, String, bool, AfterCreate),
    /// (The session each of these three has last is the open one as the work on its files
    /// began: what was made of a file that is no longer the asset's is not used.)
    SaveAsWith(PathBuf, Vec<(Uuid, PathBuf)>, Arc<Project>),
    Retarget(Vec<(Uuid, PathBuf)>, Arc<Project>),
    /// Assets converted to WAV: repoint them and rescale their trims.
    Converted(Vec<bubble_control::Conversion>, Arc<Project>),
    Trigger(Uuid),
    /// Play a cart with unsaved Cart Setup settings.
    LiveGain(Uuid, f32, bool),
    /// A playing cart's pan now, not saved (Cart Setup while it plays).
    LivePan(Uuid, f32),
    LiveSpeedRamp(Uuid, f32, u32),
    /// Cart Setup: turn looping on or off on the playing preview.
    LiveLoop(Uuid, bool),
    /// Cart Setup: new fade-in and fade-out for the playing preview.
    LiveFades(Uuid, Option<bubble_project::FadeSpec>, Option<bubble_project::FadeSpec>),
    /// Cart Setup: new In and Out (seconds) for the playing preview.
    LiveTrim(Uuid, f64, f64),
    /// Cart Setup: move the playing preview to seconds from the file start.
    Seek(Uuid, f64),
    /// Cart Setup: start the preview at seconds from the file start.
    PreviewAt(Cart, f64),
    /// Stop a cart at once, ignoring its fade-out.
    KillCart(Uuid),
    Preview(Cart),
    Undo,
    Redo,
    /// Close the session (its unsaved changes already answered for): an empty,
    /// untitled one takes its place, and nothing reopens at the next launch.
    CloseSession,
    Paste(usize, u16, u16, CartClip),
    PasteAttrs(Cart, Vec<Uuid>, AttrSet),
}

pub struct Snapshot {
    /// Shared with the controller: taking a snapshot does not copy the session.
    pub project: std::sync::Arc<Project>,
    pub runtime: HashMap<Uuid, CartRuntime>,
    pub page: usize,
    pub dirty: bool,
    pub path: Option<PathBuf>,
    pub learning: Option<bubble_control::Learn>,
    /// The tile Step to next plays next (its white border), when it is in use.
    pub step_mark: Option<Uuid>,
    pub pending: usize,
    pub missing: Vec<Uuid>,
    pub asset_info: HashMap<Uuid, String>,
    pub can_undo: bool,
    pub can_redo: bool,
}

#[derive(Clone)]
pub enum PendingAction {
    New,
    Open(PathBuf),
    /// Import a SpotOn session or package into a new session.
    Import(PathBuf),
    /// File ▸ Close Session: an empty cart wall, as at a first launch.
    Close,
    /// File ▸ Restore from Backup: that version, into the session.
    Restore(crate::backups::Chosen),
    /// File ▸ Open…: the Open panel, once leaving the session open is agreed. What is
    /// chosen then opens without asking again.
    Browse,
    /// A new session, or an import into one, with its panel already answered: edits made
    /// while that was up were asked about first.
    Create(Box<NewSession>),
    /// Unsaved work found at start-up or beside a session: its file, and that session's.
    Recover(PathBuf, Option<PathBuf>),
}

impl PendingAction {
    /// For the log.
    fn name(&self) -> &'static str {
        match self {
            PendingAction::New => "New Session",
            PendingAction::Open(_) => "Open",
            PendingAction::Import(_) => "Import",
            PendingAction::Close => "Close Session",
            PendingAction::Restore(_) => "Restore from Backup",
            PendingAction::Browse => "Open\u{2026}",
            PendingAction::Create(_) => "New Session",
            PendingAction::Recover(..) => "Restore unsaved changes",
        }
    }
}

/// The person agreed to leave the open session, before the Open panel. It goes with that
/// one change, in the panel's request and then the import question, and ends with it. It is
/// for the session as it was: one opened since, or an edit made since, is asked about.
#[derive(Clone, Debug, PartialEq)]
pub struct Agreement {
    session: (u64, Option<PathBuf>),
    edits: u64,
    /// Edits were on their way in then (see [`Core::work_coming`]).
    coming: bool,
}

/// A file to import: into the open session, or into a new one?
#[derive(Clone, Debug)]
pub struct ImportChoice {
    pub file: PathBuf,
    /// Leaving the session was agreed before the file was chosen.
    pub(crate) agreed: Option<Agreement>,
}

/// Files and when each was written.
type WrittenAt = Vec<(PathBuf, jiff::civil::DateTime)>;

/// Questions and messages for the person using Bubble. The interface shows whichever
/// are set and answers through the [`Core`] methods named on each field.
#[derive(Default)]
pub struct Prompts {
    /// A problem to report (dismiss by setting it to `None`).
    pub error: Option<String>,
    /// Autosaves found at start-up: (autosave file, session it belongs to).
    pub recover: Vec<(PathBuf, Option<PathBuf>)>,
    /// When each of those was written, once a helper thread has looked.
    recover_times: std::collections::HashMap<PathBuf, jiff::civil::DateTime>,
    looking_at_times: Option<(Instant, std::sync::mpsc::Receiver<WrittenAt>)>,
    /// A SpotOn file to import: add to the open session ([`Core::import_into_current`])
    /// or start a new one ([`Core::import_as_new`]).
    pub import_choice: Option<ImportChoice>,
    /// Output devices whose system volume is below full or muted, when they opened:
    /// (device name, "-12 dB"). Answer with [`Core::set_full_volume`] or by clearing it.
    pub volume_low: Option<Vec<(String, String)>>,
    /// A problem nobody asked about (the cloud-folder warning, last time's crash
    /// report) or is waiting for any more (work dropped with its session), held
    /// back as a modal until nothing is playing: (short text for the alerts in the page
    /// bar, full text for the alert box). [`Core::release_held`] turns it into
    /// `error` when the interface says it is a quiet moment.
    pub held: Option<(String, String)>,
    /// Files to offer converting to WAV ([`Core::start_conversion`]).
    pub convert_offer: Option<convert::ToConvert>,
    /// Unsaved changes would be lost: confirm with [`Core::perform`].
    pub confirm_discard: Option<PendingAction>,
    /// Leaving the open session, which has nothing to save: asked first, before any
    /// file panel, whether or not carts are playing (answer with [`Core::perform`]).
    pub confirm_change: Option<PendingAction>,
    /// Tile setup has edits not kept, and closes with the session: its own question, asked
    /// before this goes on.
    pub confirm_setup: Option<AfterSave>,
    /// The New Session form ([`Core::create_session`] when confirmed).
    pub new_session: Option<NewSession>,
}

/// How often the engines' reports are handled, and the wait for the session's lock
/// worth a line in the log.
const EVENT_PUMP_EVERY: Duration = Duration::from_millis(10);
const LOCK_WAIT_LOGGED: Duration = Duration::from_millis(20);
/// A hold of the session lock this long on the interface thread is logged (with where
/// it was taken): a hot key or MIDI trigger waits that long behind it.
const LOCK_HOLD_LOGGED: Duration = Duration::from_millis(15);

/// The session lock, held and timed: dropping it logs a hold longer than
/// `LOCK_HOLD_LOGGED`, with the line that took it and what for (at most once a second,
/// unless a longer one comes). Used like the guard it wraps; see also [`timed`].
pub struct Held<'a> {
    guard: MutexGuard<'a, Controller>,
    since: Instant,
    at: &'static std::panic::Location<'static>,
    what: Option<String>,
}

impl<'a> Held<'a> {
    #[track_caller]
    fn new(guard: MutexGuard<'a, Controller>) -> Self {
        Held {
            guard,
            since: Instant::now(),
            at: std::panic::Location::caller(),
            what: None,
        }
    }
}

impl std::ops::Deref for Held<'_> {
    type Target = Controller;
    fn deref(&self) -> &Controller {
        &self.guard
    }
}

impl std::ops::DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Controller {
        &mut self.guard
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        if held < LOCK_HOLD_LOGGED {
            return;
        }
        // At most once a second (ms since the first slow hold, plus one; 0: never),
        // unless this hold is longer than the one last logged: the worst is never hidden.
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        static LAST: AtomicU64 = AtomicU64::new(0);
        static LAST_HELD: AtomicU64 = AtomicU64::new(0);
        let now = BASE.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
        let ms = held.as_millis() as u64;
        let last = LAST.load(Relaxed);
        if last != 0 && now < last + 1000 && ms <= LAST_HELD.load(Relaxed) {
            return;
        }
        LAST.store(now, Relaxed);
        LAST_HELD.store(ms, Relaxed);
        crate::log::info(&format!(
            "session lock held {} ms at {}:{}{}",
            held.as_millis(),
            self.at.file().rsplit(['/', '\\']).next().unwrap_or(""),
            self.at.line(),
            self.what.as_deref().map(|w| format!(" ({w})")).unwrap_or_default()
        ));
    }
}

/// Locks the session, timed (see [`Held`]), past a poisoned lock: for the threads that
/// lock it themselves (hot keys, MIDI, the event pump).
#[track_caller]
pub fn timed(ctrl: &Mutex<Controller>) -> Held<'_> {
    Held::new(ctrl.lock().unwrap_or_else(|p| p.into_inner()))
}

/// The start of `value`'s debug text (its kind and first fields), at most 60 characters,
/// without formatting the rest (an intent may carry a whole clipboard).
fn debug_start(value: &impl std::fmt::Debug) -> String {
    struct Cap(String);
    impl std::fmt::Write for Cap {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            for ch in s.chars() {
                if self.0.len() >= 60 {
                    return Err(std::fmt::Error);
                }
                self.0.push(ch);
            }
            Ok(())
        }
    }
    let mut cap = Cap(String::new());
    let _ = std::fmt::write(&mut cap, format_args!("{value:?}"));
    cap.0
}

/// The saved file of the session open now (`Some(None)`: an untitled one), noted every
/// frame; `None` until the first frame. A relaunch reopens this, not the file Bubble
/// was started with (which may have been closed since).
static OPEN_SESSION: Mutex<Option<Option<PathBuf>>> = Mutex::new(None);

pub fn note_open_session(path: Option<PathBuf>) {
    let mut now = OPEN_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if now.as_ref() != Some(&path) {
        *now = Some(path);
    }
}

/// See [`OPEN_SESSION`]: what a relaunch should open. `None`: the interface never got
/// going, so nothing was opened (or closed) and the launch arguments still stand.
pub fn open_session_file() -> Option<Option<PathBuf>> {
    OPEN_SESSION.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// When edits were last seen, for the autosave.
struct AutosaveState {
    seen: u64,
    changed: Instant,
    /// Since when there have been edits not yet autosaved.
    waiting: Option<Instant>,
    /// Autosaves that failed in a row, with no edit in between (0 when the last one
    /// worked or there has been an edit since). Sets how long the next try waits.
    failures: u32,
}

impl AutosaveState {
    /// An autosave failed: try again after a growing wait, whether or not there is
    /// another edit, so the latest state is written once the disk is back.
    fn failed(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let now = Instant::now();
        // Both clocks start again, so the wait counts from the failure.
        self.changed = now;
        self.waiting = Some(now);
    }

    /// How long the timer waits before writing: the usual quiet time, or the longer
    /// wait after failures.
    fn quiet(&self) -> Duration {
        AUTOSAVE_QUIET.max(crate::autosave::retry_delay(self.failures))
    }
}

/// How the session was before one being loaded, to go back to on Cancel.
pub(crate) struct Revert {
    project: Arc<Project>,
    /// Its undo and redo, once the other session has taken its place.
    history: bubble_control::History,
    path: Option<PathBuf>,
    dirty: bool,
    saved_at: Option<std::time::SystemTime>,
    last_project: Option<PathBuf>,
}

/// Everything Bubble does that is not drawing. Fields are public so interfaces can show
/// them; change them through the methods.
pub struct Core {
    pub ctrl: Arc<Mutex<Controller>>,
    /// Output peaks per playing cart (linear), gathered by every snapshot and kept
    /// until a meter takes them: a snapshot taken for another reason must not lose
    /// them.
    peaks: Mutex<HashMap<Uuid, bubble_engine::VoicePeaks>>,
    /// The disk check under way for the intent at the head of the line, if any.
    preparing: Option<Preparing>,
    /// Intents made after it, in order.
    waiting: std::collections::VecDeque<Waiting>,
    /// How long a disk check may take before it is given up on, and a pause added to
    /// it (a test aid for a disk that is slow or gone).
    prepare_give_up: Duration,
    /// See [`PREPARE_AGAIN`].
    prepared_again: u32,
    prepare_delay: Duration,
    /// For tests: the next helper waits for the first before it looks, and sends the
    /// second once it has answered.
    #[cfg(test)]
    prepare_gate: Option<(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>)>,
    /// What happens to a pasted file after the next copy job has looked at it.
    #[cfg(test)]
    after_look: Option<fn(&Path)>,
    /// Audio outside the session's folder being looked for (see [`Core::look_outside`]).
    outside: Option<session::Outside>,
    /// For tests: the next look for it waits while this is held.
    #[cfg(test)]
    outside_hold: tests::Hold,
    /// The session's files being looked over for ones to convert to WAV.
    wav_look: Option<convert::WavLook>,
    /// For tests: how often the session's files were looked up on the interface thread.
    #[cfg(test)]
    looked_up: std::sync::atomic::AtomicUsize,
    /// For tests: the next look for them waits while this is held.
    #[cfg(test)]
    wav_hold: tests::Hold,
    /// To go back to if the session being loaded is cancelled.
    pub(crate) revert: Option<Revert>,
    /// Cancelled: on the way back to the session before. The dialog stays until there.
    pub reverting: bool,
    /// The open session's versions for Restore from Backup, newest first.
    pub backup_versions: Vec<(PathBuf, jiff::civil::DateTime)>,
    backups_of: Option<Uuid>,
    /// What the button in the page bar lists.
    pub(crate) alerts: crate::alerts::AlertList,
    /// Closing waits for this job to finish (said in the alerts).
    pub closing_after_job: Option<String>,
    /// When a version was last kept for Restore from Backup, and at which edit.
    backup_at: Instant,
    backup_edits: u64,
    /// Times audio was late or missing this run.
    pub dropouts: u64,
    /// Dropouts by kind, late callbacks and the slowest handover this run.
    pub audio_health: dropouts::AudioHealth,
    dropout_watch: dropouts::DropoutWatch,
    /// The low-volume devices last asked about (`Prompts::volume_low`), so the same
    /// ones are not asked about again each time outputs reopen.
    volume_asked: Vec<String>,
    /// Writes sessions, autosaves and preferences on its own thread.
    pub writer: Writer,
    /// Windows wants to end the session and has been held back.
    session_end_asked: Arc<std::sync::atomic::AtomicBool>,
    /// The autosave on its way to the disk, if any: the next waits for it.
    autosave_flight: crate::autosave::InFlight,
    /// What to do once the save being written has succeeded (a failed one does neither,
    /// so unsaved work is not thrown away), and the session it is for. Set with
    /// [`Core::follow_save`].
    after_save: Option<after_save::Following>,
    /// The sessions' files on their way to the disk, in order, and how many were ever sent.
    saves: Vec<after_save::SaveSent>,
    save_count: u64,
    /// A change whose session was edited again while it was being saved, and that session:
    /// asked about again at a quiet moment (see [`Core::raise_later`]).
    ask_again: Option<(u64, AfterSave)>,
    /// The same for quitting: the interface should ask its question again now.
    pub quit_again: bool,
    /// What Tile setup changed in the session, while it is open. Gone once another
    /// session took the place of its own: the window closes then.
    pub tile_setup: Option<TileSetup>,
    /// How often Tile setup was opened, and which of those were cancelled.
    setups: u64,
    setups_cancelled: Vec<u64>,
    /// The one the last file handed on to its tile was chosen in, if in any.
    setup_landing: Option<Option<u64>>,
    /// How many times files were asked for, and how many it were when the label of a cart
    /// was last typed.
    files_asked: u64,
    labels_typed: std::collections::HashMap<Uuid, u64>,
    /// The cart that keeps its label though another file is about to come to it.
    keeps_label: Option<Uuid>,
    /// A file someone opened while a question about leaving the session was up: asked
    /// about once that is dealt with (see [`Core::raise_later`]).
    later: Option<PathBuf>,
    /// When a menu choice was last refused because an agreed save was still being written,
    /// with nothing on screen to show why (see `problems`).
    refused_saving: Option<Instant>,
    /// Jobs asked for while another ran, in order (see [`Core::when_free`]).
    queued: std::collections::VecDeque<session::Queued>,
    /// How many jobs were asked for, and how many have started.
    jobs_asked: u64,
    jobs_started: u64,
    /// Since when the running job, told to stop, has held up those waiting.
    job_stopping: Option<Instant>,
    /// The edits the session had when making a new session's folder began.
    edits_before: Option<u64>,
    /// Recovery files dealt with in this run: not offered again.
    recovered: Vec<PathBuf>,
    /// "Don't save" was the answer for this session: its autosaves, which go once another
    /// one has taken its place for good.
    given_up: Option<(u64, Vec<PathBuf>)>,
    /// The session was saved as part of quitting: the interface should close now.
    pub quit_after_save: bool,
    /// One running stream per output device (output A's device first).
    pub audio: Vec<AudioOutput>,
    /// The device each stream was asked for ("" = system default), parallel to `audio`.
    pub audio_keys: Vec<String>,
    /// Devices that are missing, and the check for their return.
    pub watch: audio_out::DeviceWatch,
    pub audio_error: Option<String>,
    /// Outputs that could not be opened ("Output B: …").
    pub output_errors: Vec<String>,
    pub midi: MidiInputs,
    pub midi_ports: Vec<String>,
    /// MIDI being listed, opened and closed, and the device watch ([`midi_link`]).
    pub(crate) midi_state: midi_link::MidiState,
    pub prefs: Prefs,
    pub prompts: Prompts,
    /// A cart the interface should select (`Some(None)`: clear the selection).
    pub select: Option<Option<Uuid>>,
    autosave: AutosaveState,
    /// Wakes the interface (e.g. when a background job finishes).
    pub repaint: Arc<dyn Fn() + Send + Sync>,
    pub files: FileDialogs,
    pub clipboard: Option<CartClip>,
    /// Copied page (Copy Page / Paste Page).
    pub page_clip: Option<bubble_control::PageClip>,
    /// Session Settings' count of unused audio files (see [`cleanup`]).
    pub cleanup: cleanup::Cleanup,
    /// Session being read in the background.
    pub opening: Option<PendingOpen>,
    /// OK was pressed in Tile setup while that was read.
    kept_while_opening: bool,
    /// Identifies this run's untitled recovery file.
    pub session_id: u64,
    pub started: Instant,
    /// A session or SpotOn file named on the command line, opened on the first frame.
    pub open_at_start: Option<PathBuf>,
    /// Requests from later launches (see [`crate::instance`]).
    pub requests: std::sync::mpsc::Receiver<crate::instance::Request>,
    /// When the open session started loading its audio (logged once it is ready).
    pub loading_since: Option<Instant>,
    /// Most audio files seen waiting at once, for the "n of total" progress.
    pub loading_total: usize,
    /// The last autosave or preferences save failed (shown until one succeeds).
    pub autosave_problem: Option<String>,
    /// An autosave has been taking a long time (shown, quietly, until it ends).
    pub autosave_slow: Option<String>,
    pub prefs_problem: Option<String>,
    /// The open session is in a cloud-synced folder (logged), when that was last
    /// checked, and whether the fuller alert was shown for this session.
    pub cloud_status: Option<String>,
    pub cloud_checked: Option<Instant>,
    cloud_job: Option<std::sync::mpsc::Receiver<Option<cloud::CloudCheck>>>,
    pub cloud_alerted: bool,
    /// Set when the user chose to quit without saving.
    pub discard_on_exit: bool,
    pub devices: Vec<OutputDeviceInfo>,
    /// A device scan running on a helper thread (enumeration can take seconds on
    /// Windows with Bluetooth or virtual devices).
    pub devices_scan: Option<std::sync::mpsc::Receiver<Option<Vec<OutputDeviceInfo>>>>,
    /// Background copy/import in progress.
    pub job: Option<Job>,
    /// Collect outside audio into the session once nothing else is running.
    pub want_collect: bool,
    /// A WAV conversion check is due (`true`: offer it first).
    pub wav_check: Option<bool>,
    /// When the session file was last written (for the title).
    pub saved_at: Option<std::time::SystemTime>,
}

impl Core {
    /// A core with an untitled session and nothing opened yet; call [`Core::start`]
    /// once the interface exists. `repaint` wakes the interface from other threads.
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let ctrl = Arc::new(Mutex::new(Controller::new(
            Controller::new_project("Untitled"),
            None,
        )));
        let core = Core {
            ctrl,
            peaks: Mutex::new(HashMap::new()),
            audio: Vec::new(),
            audio_keys: Vec::new(),
            watch: Default::default(),
            audio_error: None,
            output_errors: Vec::new(),
            midi: MidiInputs::empty(),
            // Listed in `start`, after the window is up (it can take a while).
            midi_ports: Vec::new(),
            midi_state: midi_link::MidiState::new(),
            preparing: None,
            waiting: Default::default(),
            prepare_give_up: PREPARE_GIVE_UP,
            prepared_again: 0,
            prepare_delay: Duration::ZERO,
            #[cfg(test)]
            prepare_gate: None,
            #[cfg(test)]
            after_look: None,
            outside: None,
            #[cfg(test)]
            outside_hold: Default::default(),
            wav_look: None,
            #[cfg(test)]
            looked_up: Default::default(),
            #[cfg(test)]
            wav_hold: Default::default(),
            revert: None,
            reverting: false,
            backup_versions: Vec::new(),
            backups_of: None,
            alerts: Default::default(),
            closing_after_job: None,
            backup_at: Instant::now(),
            backup_edits: 0,
            dropouts: 0,
            audio_health: Default::default(),
            dropout_watch: Default::default(),
            volume_asked: Vec::new(),
            writer: Writer::new(repaint.clone()),
            session_end_asked: Arc::default(),
            autosave_flight: Default::default(),
            after_save: None,
            saves: Vec::new(),
            save_count: 0,
            ask_again: None,
            quit_again: false,
            tile_setup: None,
            setups: 0,
            setups_cancelled: Vec::new(),
            setup_landing: None,
            files_asked: 0,
            labels_typed: Default::default(),
            keeps_label: None,
            later: None,
            refused_saving: None,
            queued: Default::default(),
            jobs_asked: 0,
            jobs_started: 0,
            job_stopping: None,
            edits_before: None,
            recovered: Vec::new(),
            given_up: None,
            quit_after_save: false,
            prefs: Prefs::load(),
            prompts: Prompts::default(),
            select: None,
            autosave: AutosaveState {
                seen: 0,
                changed: Instant::now(),
                waiting: None,
                failures: 0,
            },
            files: FileDialogs::new(repaint.clone()),
            clipboard: None,
            page_clip: None,
            cleanup: Default::default(),
            opening: None,
            kept_while_opening: false,
            session_id: crate::autosave::new_session_id(),
            started: Instant::now(),
            open_at_start: None,
            requests: {
                let r = repaint.clone();
                crate::instance::watch(move || r())
            },
            loading_since: None,
            loading_total: 0,
            autosave_problem: None,
            autosave_slow: None,
            prefs_problem: None,
            cloud_status: None,
            cloud_checked: None,
            cloud_job: None,
            cloud_alerted: false,
            discard_on_exit: false,
            devices: Vec::new(),
            devices_scan: None,
            job: None,
            want_collect: false,
            wav_check: None,
            saved_at: None,
            repaint,
        };
        core.apply_machine();
        core
    }

    /// Gives the controller this machine's output level, limiter and mouse mode.
    pub fn apply_machine(&self) {
        let m = self.prefs.machine();
        self.lock().set_machine(m);
    }

    /// Changes this machine's output level, limiter or mouse mode, and keeps it.
    pub fn edit_machine(&mut self, f: impl FnOnce(&mut Prefs)) {
        f(&mut self.prefs);
        self.apply_machine();
        self.save_prefs();
    }

    /// Start-up: crash reporting, audio, MIDI, recovery of unsaved work, and the
    /// session to open (a file given at launch, or the last one).
    pub fn start(&mut self) {
        let t = Instant::now();
        // Each step is timed in the log: the window waits for none of them, but a slow
        // device shows here (Windows took 11 s before the window existed).
        let step = |what: &str, since: Instant| {
            crate::log::info(&format!(
                "start-up: {what} in {:.2} s",
                since.elapsed().as_secs_f32()
            ));
        };
        crash::install(self.ctrl.clone(), self.session_id);
        #[cfg(any(windows, target_os = "macos"))]
        crash::install_native(self.ctrl.clone(), self.session_id);
        self.scan_devices();
        // Opened in the background; `watch_audio` takes them when ready.
        self.open_audio();
        self.start_event_pump();
        // Listed and opened in the background; `poll_midi` takes them when ready.
        self.open_midi();
        self.watch_midi();
        let s = Instant::now();
        self.find_recoverable();
        step("recovery files checked", s);
        if let Some(report) = crash::take_unreported() {
            self.hold_error(
                "BubbleWorks quit unexpectedly last time (details when nothing is playing)",
                format!(
                "BubbleWorks quit unexpectedly last time.\n\nA crash report was saved to:\n{}\n\n\
                 Any unsaved work it could keep is offered for recovery.",
                report.display()
                ),
            );
        }
        // A file given at launch (dropped on BubbleWorks.exe, Open With → BubbleWorks) opens
        // instead of the last session; the graphics audit (a test aid) names its own.
        // On a Mac a file from the Finder comes through the app, not the arguments.
        let handed_over = crate::instance::take_launch_file();
        self.open_at_start = std::env::var_os("BUBBLE_AUDIT_SESSION")
            .map(PathBuf::from)
            .or_else(|| std::env::args_os().skip(1).map(PathBuf::from).find(|p| p.is_file()))
            .or(handed_over);
        if self.open_at_start.is_none()
            && let Some(p) = self.prefs.last_project.clone()
        {
            self.start_open(p, true);
        }
        step("all of start-up", t);
    }

    /// Takes a finished device scan, if any.
    pub fn poll_devices(&mut self) {
        if let Some(rx) = &self.devices_scan
            && let Ok(list) = rx.try_recv()
        {
            if let Some(list) = list {
                self.devices = list;
            }
            self.devices_scan = None;
        }
    }

    /// Lists the output devices on a helper thread; the result arrives on a later frame.
    pub fn scan_devices(&mut self) {
        if self.devices_scan.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = self.repaint.clone();
        // A thread that cannot start (the system out of resources) skips this scan; it
        // must never end Bubble, which a panic on this thread would.
        let started = std::thread::Builder::new()
            .name("bubble-devices".into())
            .spawn(move || {
                // A scan that fails keeps the list from before.
                let _ = tx.send(list_output_devices().ok());
                repaint();
            });
        match started {
            Ok(_) => self.devices_scan = Some(rx),
            Err(e) => crate::log::info(&format!("device scan not started: {e}")),
        }
    }

    /// Warns when the open session lives in a cloud-synced folder, and clearly when
    /// any of its audio is online-only (checked on open and every minute).
    pub fn check_cloud(&mut self) {
        if let Some(rx) = &self.cloud_job {
            match rx.try_recv() {
                Ok(found) => {
                    self.cloud_job = None;
                    self.apply_cloud_check(found);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.cloud_job = None,
            }
            return;
        }
        if self.opening.is_some()
            || self
                .cloud_checked
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.cloud_checked = Some(Instant::now());
        let (project, dir, path) = {
            let c = self.lock();
            (
                c.project().clone(),
                c.project_dir(),
                c.path().map(Path::to_path_buf),
            )
        };
        let Some(path) = path else {
            self.cloud_status = None;
            return;
        };
        // Every audio file is looked at on disk, perhaps a slow or missing one.
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = self.repaint.clone();
        let spawned = std::thread::Builder::new()
            .name("bubble-cloud-check".into())
            .spawn(move || {
                let audio: Vec<PathBuf> = bubble_control::asset_files_of(&project, dir.as_deref())
                    .into_iter()
                    .map(|(_, p)| p)
                    .collect();
                let _ = tx.send(cloud::check(&path, &audio));
                repaint();
            });
        if spawned.is_ok() {
            self.cloud_job = Some(rx);
        }
    }

    fn apply_cloud_check(&mut self, found: Option<cloud::CloudCheck>) {
        let status = found.as_ref().map(|c| c.status.clone());
        if status != self.cloud_status
            && let Some(s) = &status
        {
            crate::log::info(s);
        }
        self.cloud_status = status;
        if let Some(alert) = found.and_then(|c| c.alert)
            && !self.cloud_alerted
        {
            self.cloud_alerted = true;
            // Found by a background check: never over a show. The page bar's alerts say so
            // meanwhile.
            self.hold_error(
                "Session audio is online-only in a cloud folder (details when nothing is playing)",
                alert,
            );
        }
    }

    /// Keeps an unrequested problem for a quiet moment (see [`Prompts::held`]); a second
    /// one waits behind the first, joined to it. Logged at once: Bubble may close before then.
    pub fn hold_error(&mut self, short: &str, full: String) {
        crate::log::info(&format!("{HELD_LINE}{full}"));
        match &mut self.prompts.held {
            Some((s, f)) => {
                // A line, and a row in the alerts, each.
                if !s.lines().any(|l| l == short) {
                    s.push('\n');
                    s.push_str(short);
                }
                f.push_str("\n\n");
                f.push_str(&full);
            }
            None => self.prompts.held = Some((short.to_string(), full)),
        }
    }

    /// The interface found nothing playing for a while: a held problem may now be
    /// shown as an alert (after any alert already up is answered).
    pub fn release_held(&mut self) {
        if self.prompts.error.is_none()
            && let Some((_, full)) = self.prompts.held.take()
        {
            self.prompts.error = Some(full);
        }
    }

    /// Saves preferences; a failure is logged and shown in the alerts until a
    /// later save succeeds.
    pub fn save_prefs(&mut self) {
        if let Some((path, bytes)) = self.prefs.encoded() {
            self.writer.submit(WriteJob::Prefs { path, bytes });
        }
    }

    /// Handles the engines' reports on a thread of its own: Play Next must not wait for
    /// the interface. Also logs when the session's lock made it wait, the same wait a
    /// MIDI trigger would have had.
    fn start_event_pump(&self) {
        let ctrl = Arc::downgrade(&self.ctrl);
        let repaint = self.repaint.clone();
        let spawned = std::thread::Builder::new()
            .name("bubble-events".into())
            .spawn(move || {
                let mut logged = None::<Instant>;
                while let Some(ctrl) = ctrl.upgrade() {
                    let t = Instant::now();
                    let mut c = timed(&ctrl);
                    let waited = t.elapsed();
                    let any = c.pump_events();
                    drop(c);
                    drop(ctrl);
                    if any {
                        repaint();
                    }
                    if waited > LOCK_WAIT_LOGGED
                        && logged.is_none_or(|l: Instant| l.elapsed() > Duration::from_secs(1))
                    {
                        logged = Some(Instant::now());
                        crate::log::info(&format!("session lock waited {} ms", waited.as_millis()));
                    }
                    std::thread::sleep(EVENT_PUMP_EVERY);
                }
            });
        if let Err(e) = spawned {
            crate::log::info(&format!(
                "no event thread ({e}); events follow the interface"
            ));
        }
    }

    /// Takes the results of finished file writes. Call once per frame.
    pub fn poll_writes(&mut self) {
        self.save_when_ready();
        self.remove_given_up();
        for done in self.writer.finished() {
            match done {
                WriteDone::Session { path, result } => {
                    let ok = result.is_ok();
                    let same = {
                        let mut c = self.lock();
                        c.save_finished(&path, ok);
                        c.path() == Some(path.as_path())
                    };
                    match result {
                        Ok(()) => {
                            if same {
                                self.saved_at = Some(std::time::SystemTime::now());
                            }
                        }
                        Err(e) => {
                            crate::log::info(&format!("save failed: {e}"));
                            self.prompts.error = Some(e);
                        }
                    }
                    self.save_done(&path, ok);
                }
                WriteDone::Backup => self.backups_of = None,
                WriteDone::Autosave(result) => {
                    self.autosave_flight.finish();
                    match result {
                        Ok(()) => {
                            self.autosave.failures = 0;
                            if self.autosave_problem.take().is_some() {
                                crate::log::info("autosave works again");
                            }
                        }
                        Err(e) => {
                            let msg = format!("Autosave failed: {e}");
                            // A disk that keeps failing is said once, not at every try.
                            if self.autosave_problem.as_ref() != Some(&msg) {
                                crate::log::info(&msg);
                            }
                            self.autosave_problem = Some(msg);
                            // The edits are still unprotected: ask again after a wait.
                            self.autosave.failed();
                        }
                    }
                }
                WriteDone::Prefs(result) => match result {
                    Ok(()) => self.prefs_problem = None,
                    Err(e) => {
                        let msg = format!("Preferences could not be saved: {e}");
                        crate::log::info(&msg);
                        self.prefs_problem = Some(msg);
                    }
                },
            }
        }
    }

    /// Keeps unsaved work when Windows ends the session (restart, log off): it does not
    /// wait for Bubble, so this writes on the spot.
    pub fn saver_for_session_end(&self) -> impl Fn() + Send + Sync + 'static {
        let (ctrl, id) = (self.ctrl.clone(), self.session_id);
        move || {
            crate::log::info("Windows is ending the session");
            for _ in 0..20 {
                match crash::autosave_now(&ctrl, id) {
                    busy if busy.starts_with(crash::BUSY) => {
                        std::thread::sleep(Duration::from_millis(50))
                    }
                    done => {
                        crate::log::info(&format!("unsaved work: {done}"));
                        return;
                    }
                }
            }
        }
    }

    /// Asked when the system wants to end Bubble (Windows ending the session; macOS
    /// quitting it from the Dock, a script or logging out): whether to hold it back. It always
    /// does, so the interface can ask (save, or simply quit), having autosaved any
    /// unsaved work first in case the user makes Windows go on anyway. A shutdown
    /// Windows will not wait for is not held.
    pub fn holder_for_session_end(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let (ctrl, id) = (self.ctrl.clone(), self.session_id);
        let (held, repaint) = (self.session_end_asked.clone(), self.repaint.clone());
        move || {
            let dirty = match ctrl.try_lock() {
                Ok(c) => c.is_dirty(),
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().is_dirty(),
                // Busy for a moment: better to ask than to lose work.
                Err(std::sync::TryLockError::WouldBlock) => true,
            };
            // Held back whether or not there is work to save: quitting is always
            // asked, as a show may be running.
            if dirty {
                let saved = crash::autosave_now(&ctrl, id);
                crate::log::info(&format!(
                    "holding back the system's quit or shutdown; autosave: {saved}"
                ));
            } else {
                crate::log::info("holding back the system's quit or shutdown to ask first");
            }
            held.store(true, std::sync::atomic::Ordering::SeqCst);
            repaint();
            true
        }
    }

    /// Whether a shutdown has just been held back, for the interface to ask.
    pub fn session_end_held(&self) -> bool {
        self.session_end_asked
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits for files still being written (Bubble is quitting).
    pub fn finish_writes(&self) {
        self.writer.finish();
        crate::crash::finish_reports(Duration::from_secs(1));
    }

    /// The file of each asset on disk, without holding the session's lock meanwhile.
    pub fn asset_files(&self) -> Vec<(Uuid, PathBuf)> {
        #[cfg(test)]
        self.looked_up.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (project, dir) = {
            let c = self.lock();
            (c.project().clone(), c.project_dir())
        };
        bubble_control::asset_files_of(&project, dir.as_deref())
    }

    /// The autosaves of the session in the controller. Not one from before a crash that is
    /// still to be restored: only its own go with a save or "Don't save".
    fn autosave_files(&self, c: &Controller) -> Vec<PathBuf> {
        let mut files = self.earlier_autosaves(c);
        files.extend(crate::autosave::place(c, self.session_id));
        files
    }

    /// Those from before it had the file it has now.
    fn earlier_autosaves(&self, c: &Controller) -> Vec<PathBuf> {
        let own = crate::autosave::untitled(self.session_id);
        own.into_iter()
            .chain(c.kept_at().map(Path::to_path_buf))
            .chain(c.autosaved_at().map(|(_, a)| a.to_path_buf()))
            .collect()
    }

    /// The session, locked (timed: see [`Held`]).
    #[track_caller]
    pub fn lock(&self) -> Held<'_> {
        Held::new(self.ctrl.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// "Output A", "Output A - PA", or with `detail` the device and channels.
    /// Labels for every output a cart can pick (plus `extra`'s, if not set up here).
    pub fn output_labels(&self, extra: &str) -> Vec<String> {
        let n = self
            .prefs
            .effective_outputs()
            .len()
            .max(bubble_project::output_index(extra).map_or(0, |i| i + 1));
        (0..n).map(|i| self.output_label(i, false)).collect()
    }

    pub fn output_label(&self, index: usize, detail: bool) -> String {
        let outs = self.prefs.effective_outputs();
        let letter = bubble_project::output_letter(index);
        let Some(o) = outs.get(index).filter(|o| index == 0 || !o.is_not_set_up()) else {
            return if cfg!(target_os = "macos") {
                format!("Output {letter} (Not Set Up Here)")
            } else {
                format!("Output {letter} (not set up here)")
            };
        };
        let device = if o.device.is_empty() {
            if cfg!(target_os = "macos") { "System Default" } else { "System default" }
        } else if o.is_test_device() {
            crate::prefs::OutputPref::test_device_name()
        } else {
            &o.device
        };
        match (o.alias.trim().is_empty(), detail) {
            (false, false) => format!("Output {letter} - {}", o.alias.trim()),
            (false, true) => format!(
                "Output {letter} - {} ({device} {})",
                o.alias.trim(),
                o.channel_text()
            ),
            (true, _) => format!("Output {letter} - {device} {}", o.channel_text()),
        }
    }

    /// The peaks seen since the last call (linear, per playing cart), for a meter.
    pub fn take_peaks(&self) -> HashMap<Uuid, bubble_engine::VoicePeaks> {
        let fresh = self.lock().take_cart_peaks();
        let mut acc = self.peaks.lock().unwrap_or_else(|e| e.into_inner());
        merge_peaks(&mut acc, fresh);
        std::mem::take(&mut *acc)
    }

    pub fn snapshot(&self) -> Snapshot {
        // The hot-key thread takes the same lock to play a cart, so only quick work is
        // done while it is held: the project is shared (not copied), and each asset's
        // facts are gathered here but formatted after the lock is released.
        enum Info {
            Ready(PathBuf, u32, u16, f64, bool),
            Loading(PathBuf),
            Missing(Vec<PathBuf>),
            Error(PathBuf, String),
            Unknown,
        }
        let (mut snap, facts) = {
            let mut c = self.lock();
            merge_peaks(
                &mut self.peaks.lock().unwrap_or_else(|e| e.into_inner()),
                c.take_cart_peaks(),
            );
            c.tick();
            let project = c.project_shared();
            let facts: Vec<(Uuid, Info)> = project
                .assets
                .iter()
                .map(|a| {
                    let info = match c.asset_state(a.id) {
                        Some(AssetState::Ready {
                            path,
                            audio,
                            source,
                            changed,
                            ..
                        }) => Info::Ready(
                            path.clone(),
                            source.sample_rate,
                            source.channels,
                            audio.duration_secs(),
                            *changed,
                        ),
                        Some(AssetState::Loading { path }) => Info::Loading(path.clone()),
                        Some(AssetState::Missing { tried }) => Info::Missing(tried.clone()),
                        Some(AssetState::Error { path, message }) => {
                            Info::Error(path.clone(), message.clone())
                        }
                        None => Info::Unknown,
                    };
                    (a.id, info)
                })
                .collect();
            let snap = Snapshot {
                can_undo: c.can_undo(),
                can_redo: c.can_redo(),
                runtime: c.runtime(),
                page: c.current_page(),
                dirty: c.is_dirty(),
                path: c.path().map(|p| p.to_path_buf()),
                learning: c.learning(),
                step_mark: c.step_mark(),
                pending: c.assets_pending(),
                missing: c.missing_assets(),
                asset_info: HashMap::new(),
                project,
            };
            (snap, facts)
        };
        let paths: HashMap<Uuid, &str> =
            snap.project.assets.iter().map(|a| (a.id, a.path.as_str())).collect();
        for (id, info) in facts {
            let s = match info {
                Info::Ready(path, rate, channels, secs, changed) => format!(
                    "{}\n{} Hz, {} ch, {:.2} s{}",
                    path.display(),
                    rate,
                    channels,
                    secs,
                    if changed {
                        "\nFile changed since it was assigned"
                    } else {
                        ""
                    }
                ),
                Info::Loading(path) => format!("{}\nloading…", path.display()),
                Info::Missing(tried) => format!(
                    "MISSING: {}\ntried:\n{}",
                    paths.get(&id).copied().unwrap_or_default(),
                    tried
                        .iter()
                        .map(|p| format!("  {}", p.display()))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                Info::Error(path, message) => format!("{}\nERROR: {message}", path.display()),
                Info::Unknown => paths.get(&id).copied().unwrap_or_default().to_string(),
            };
            snap.asset_info.insert(id, s);
        }
        snap
    }

    /// Looks at the disk for an intent before the lock is taken: fingerprints, whether
    /// files exist, a walk of the session folder for a missing one. A hot key or MIDI
    /// trigger goes through that same lock, and must never wait for the disk. This runs
    /// on a helper thread (see [`Core::apply`]): a slow or network folder must not
    /// freeze the interface either. It takes the lock only for a quick in-memory look.
    /// Nothing if a session other than number `session` was open at one of those looks:
    /// what it found is not about the session the intent was made for.
    fn prepare(ctrl: &Mutex<Controller>, session: u64, intent: &Intent) -> Option<Prepared> {
        let other = std::cell::Cell::new(false);
        let lock = || {
            let c = timed(ctrl);
            if c.session_no() != session {
                other.set(true);
            }
            c
        };
        // Only the quick facts are taken under the lock.
        let snapshot = || {
            let c = lock();
            (c.project_shared(), c.project_dir())
        };
        let kept = || {
            let c = lock();
            (c.project_dir(), c.projects_kept())
        };
        let prepared = match intent {
            Intent::AssignFiles(_, _, _, files) => {
                let dir = lock().project_dir();
                Prepared::Files(
                    files
                        .iter()
                        .map(|f| Controller::prepare_file(dir.as_deref(), f))
                        .collect(),
                )
            }
            Intent::Relink(a, file) => {
                let (project, dir) = snapshot();
                Prepared::Relink(Controller::prepare_relink(&project, dir.as_deref(), *a, file))
            }
            Intent::Retarget(moves, of) => {
                let (dir, kept) = kept();
                let moves = Controller::prepare_moves(dir.as_deref(), moves);
                Prepared::Moves(moves.made_of(of.clone()).collecting().put_in(kept, &[]))
            }
            Intent::Converted(done, of) => {
                let (dir, kept) = kept();
                let moves = Controller::prepare_conversions(dir.as_deref(), done);
                Prepared::Moves(moves.made_of(of.clone()).put_in(kept, done))
            }
            Intent::Arrived(files) => {
                let (dir, kept) = kept();
                Prepared::Arrived(files.clone().put_in(dir.as_deref(), &kept))
            }
            Intent::SaveAsWith(path, moves, of) => {
                // The plan holds its own snapshot: the lock is let go before the files
                // are checked and the session encoded.
                let plan = lock().save_as_plan(path);
                Prepared::SaveAs(Box::new(plan.and_then(|plan| plan.made_of(of.clone()).encode(moves))))
            }
            Intent::CreateSession(parent, name, wav, then) => {
                Prepared::NewSession(Core::make_new_session(parent, name, *wav, then))
            }
            Intent::RestoreBackup(file) => {
                let dir = lock().project_dir();
                // Read, decoded and its files looked up with the lock let go.
                Prepared::Restore(
                    bubble_project::io::load_kept(file.file())
                        .map_err(|e| match e {
                            bubble_project::io::LoadError::Io { source, .. }
                                if source.kind() == std::io::ErrorKind::NotFound =>
                            {
                                BACKUP_GONE.into()
                            }
                            e => e.to_string(),
                        })
                        .map(|project| {
                            let found =
                                bubble_control::assets::resolve_all(&project, dir.as_deref());
                            (Box::new(project), found)
                        }),
                )
            }
            _ => Prepared::Nothing,
        };
        (!other.get()).then_some(prepared)
    }

    /// Makes a new session's folder with its `Audio` folder, and for a session that is
    /// opened at once, writes its empty file. Touches the disk and takes no lock: it runs
    /// on the helper thread. `Err` is why the folder could not be made.
    fn make_new_session(
        parent: &Path,
        name: &str,
        wav: bool,
        then: &AfterCreate,
    ) -> Result<NewSessionDone, String> {
        let file = bubble_project::session::create_session_folder(parent, name)
            .map_err(|e| e.to_string())?;
        if !matches!(then, AfterCreate::Empty | AfterCreate::Assign(..)) {
            // An import or a Save As writes the file itself, into the empty folder.
            return Ok(NewSessionDone {
                file,
                project: None,
                write_error: None,
            });
        }
        let mut project = Controller::new_project(&bubble_project::session::clean_name(name));
        if wav {
            project.settings.convert_to_wav = true;
        }
        if let Some(stem) = file.file_stem() {
            project.name = stem.to_string_lossy().into_owned();
        }
        let write_error = bubble_project::io::save(&mut project, &file)
            .err()
            .map(|e| e.to_string());
        Ok(NewSessionDone {
            file,
            project: Some(Box::new(project)),
            write_error,
        })
    }

    /// Which session is open (see [`Controller::session_no`]) and its file. A result
    /// prepared for one session is not applied to another.
    fn session_key(&self) -> (u64, Option<PathBuf>) {
        let c = self.lock();
        (c.session_no(), c.path().map(Path::to_path_buf))
    }

    /// Starts looking at the disk for an intent on a helper thread; `poll_prepared`
    /// applies it when that is done.
    fn start_prepare(&mut self, intent: Intent) {
        let key = self.session_key();
        let (label, action, folder) = match &intent {
            Intent::AssignFiles(_, _, _, files) => (
                "Checking files…",
                "adding the files",
                files.first().and_then(|f| f.parent()).map(Path::to_path_buf),
            ),
            Intent::Relink(_, f) => (
                "Checking files…",
                "relinking the file",
                f.parent().map(Path::to_path_buf),
            ),
            Intent::SaveAsWith(p, ..) => (
                "Preparing to save…",
                "Save As",
                p.parent().map(Path::to_path_buf),
            ),
            Intent::CreateSession(parent, ..) => (
                "Creating the session…",
                "creating the session",
                Some(parent.clone()),
            ),
            Intent::RestoreBackup(f) => (
                "Restoring the backup…",
                "restoring the backup",
                f.file().parent().map(Path::to_path_buf),
            ),
            _ => ("Checking files…", "updating the audio files", None),
        };
        let folder = folder
            .or_else(|| self.lock().project_dir())
            .map_or_else(|| "the session's folder".to_string(), |d| d.display().to_string());
        // A New Session that cannot be started goes back to its dialog.
        let new_session = match &intent {
            Intent::CreateSession(parent, name, wav, then) => Some(NewSession {
                name: name.clone(),
                location: parent.clone(),
                then: then.clone(),
                error: None,
                convert_to_wav: *wav,
                agreed: self.create_agreement(then),
            }),
            _ => None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (ctrl, repaint) = (self.ctrl.clone(), self.repaint.clone());
        let (delay, session) = (self.prepare_delay, key.0);
        let unasked = is_unasked(&intent);
        let changes = changes_session(&intent);
        let edits = self.lock().edit_count();
        #[cfg(test)]
        let gate = self.prepare_gate.take();
        let spawned = std::thread::Builder::new()
            .name("bubble-prepare".into())
            .spawn(move || {
                std::thread::sleep(delay);
                test_prepare_delay();
                #[cfg(test)]
                if let Some((go, _)) = &gate {
                    let _ = go.recv_timeout(Duration::from_secs(20));
                }
                let prepared = Core::prepare(&ctrl, session, &intent);
                // Nobody is listening if it was given up on: its answer is ignored.
                let _ = tx.send((intent, prepared));
                #[cfg(test)]
                if let Some((_, looked)) = &gate {
                    let _ = looked.send(());
                }
                repaint();
            });
        match spawned {
            Ok(_) => {
                self.preparing = Some(Preparing {
                    key,
                    edits,
                    jobs: self.jobs_asked,
                    since: Instant::now(),
                    label,
                    unasked,
                    changes,
                    action,
                    folder,
                    rx,
                });
            }
            Err(e) => {
                // Not applied: the disk is not looked at on this thread instead.
                crate::log::info(&format!("could not start a file check ({e}); dropped"));
                let why = format!("BubbleWorks could not start {action}.");
                self.dropped(session, unasked, why.clone());
                if let Some(ns) = new_session {
                    self.prompts.new_session = Some(NewSession {
                        error: Some(why),
                        ..ns
                    });
                }
            }
        }
    }

    /// An intent for session number `session` that will not be applied. A Save As that is dropped also drops what
    /// was to follow it (quit, open another session), so a later, unrelated save does
    /// not do it. `why` is shown to the user.
    fn dropped(&mut self, session: u64, unasked: bool, why: String) {
        self.nothing_follows(session);
        if self.lock().session_no() == session {
            // The error stays up for the user to read.
            self.prompts.error = Some(why);
        } else if unasked {
            self.look_over_again();
        } else {
            self.hold_dropped(why);
        }
    }

    /// Work Bubble does by itself was dropped with its session: nothing to say, but the
    /// session open now is looked over for the same.
    fn look_over_again(&mut self) {
        self.want_collect = true;
        self.want_wav_check(false);
    }

    /// As [`Core::dropped`], for work whose session has been replaced.
    pub(super) fn dropped_with_session(&mut self, session: u64, what: &str) {
        self.nothing_follows(session);
        self.hold_dropped(format!("The session changed; {what}."));
    }

    /// Says that work for a session no longer open was not done. Nobody is waiting for it
    /// any more and a tile may be playing by now, so it is in the alerts until a
    /// quiet moment. Said once, however many edits it was.
    pub(super) fn hold_dropped(&mut self, why: String) {
        let said = self.prompts.held.as_ref().is_some_and(|(_, full)| full.contains(&why));
        if !said {
            let short = why.lines().next().unwrap_or_default().trim_end_matches(['.', ':']);
            self.hold_error(short, why.clone());
        }
    }

    /// What the interface is waiting on the disk for, once it has taken long enough
    /// to be worth saying (a slow or network folder).
    pub fn preparing_label(&self) -> Option<&'static str> {
        self.preparing
            .as_ref()
            .filter(|p| p.since.elapsed() >= PREPARE_SHOWN_AFTER)
            .map(|p| p.label)
    }

    /// The clipboard's cart for a paste. A cut cart's triggers stay with it until a tile
    /// has them: a paste may have to wait for a session's folder, and come to nothing.
    pub fn paste_clip(&self) -> Option<CartClip> {
        self.clipboard.clone()
    }

    /// Whether Paste tile has something to paste here (see [`Controller::can_paste`]).
    pub fn can_paste_tile(&self) -> bool {
        self.clipboard.as_ref().is_some_and(|clip| self.lock().can_paste(clip))
    }

    /// Whether files are being looked at on the helper thread (or intents wait for it).
    pub fn is_preparing(&self) -> bool {
        self.preparing.is_some()
    }

    /// Applies the result of the disk check when it is back, then goes on with the
    /// intents that waited behind it. Call once per frame.
    pub fn poll_prepared(&mut self) {
        let Some(p) = &self.preparing else {
            // Intents held while unused files were moved to the Recycle Bin go on.
            if !self.waiting.is_empty() && !self.cleanup.moving() {
                self.drain_waiting();
            }
            return;
        };
        if self.can_come_back(p.key.0) {
            return;
        }
        let (intent, prepared) = match p.rx.try_recv() {
            Ok(done) => done,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if p.since.elapsed() < self.prepare_give_up {
                    return;
                }
                // Stuck on a folder that does not answer: given up on, so the line
                // moves. Its answer, if it ever comes, is ignored.
                let (session, unasked) = (p.key.0, p.unasked);
                let (action, folder) = (p.action, p.folder.clone());
                crate::log::info(&format!("gave up on {action} in {folder} (no answer)"));
                self.preparing = None;
                let why = format!("Couldn't reach {folder}; {action} was not done.");
                self.dropped(session, unasked, why);
                self.drain_waiting();
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let (session, unasked, action) = (p.key.0, p.unasked, p.action);
                crate::log::info("a file check ended without a result; dropped");
                self.preparing = None;
                self.dropped(session, unasked, format!("BubbleWorks could not finish {action}."));
                self.drain_waiting();
                return;
            }
        };
        let (key, action, edits, jobs) = (p.key.clone(), p.action, p.edits, p.jobs);
        self.preparing = None;
        // Files were edited while others were made ready for undo and redo: once more, off
        // the lock, which triggers need. Not for ever.
        let done: &[_] = if let Intent::Converted(done, _) = &intent { done } else { &[] };
        let prepared = match prepared {
            Some(Prepared::Moves(m))
                if self.prepared_again < PREPARE_AGAIN
                    && self.session_key() == key
                    && !self.lock().still_fits(&m, done) =>
            {
                m.free();
                self.prepared_again += 1;
                self.start_prepare(intent);
                return;
            }
            p => p,
        };
        self.prepared_again = 0;
        if self.session_key() == key
            && let Some(again) = prepared.as_ref().and_then(|p| takes_place(&intent, p))
        {
            // What was edited while the folder was looked at comes first, and was not
            // agreed to be lost: asked about again.
            self.drain_waiting();
            let edited = {
                let c = self.lock();
                c.is_dirty() && c.edit_count() != edits
            };
            // Files being copied in too, unless they were already when it was agreed.
            let dropped = self.jobs_asked != jobs && self.work_coming();
            if edited || dropped || self.has_unapplied_work() || self.setup_edited() {
                crate::log::info(&format!("edited meanwhile: {action} is asked about again"));
                self.ask_again = Some((key.0, AfterSave::Perform(again)));
                if let Intent::CreateSession(.., AfterCreate::Assign(.., what)) = &intent {
                    self.not_brought(what);
                }
                self.note_session();
                return;
            }
        }
        if self.session_key() == key {
            match prepared {
                Some(prepared) => {
                    self.edits_before = Some(edits);
                    self.apply_intents(vec![(intent, prepared)]);
                    self.edits_before = None;
                }
                // Looked while a session was loading that was then cancelled: again.
                None => self.start_prepare(intent),
            }
        } else {
            // Another session was opened or this one closed meanwhile: its answer is
            // for files of a session that is no longer there.
            crate::log::info("a file check finished after the session changed; dropped");
            if is_unasked(&intent) {
                self.look_over_again();
            } else {
                self.dropped_with_session(key.0, &format!("{action} was not done"));
            }
        }
        self.drain_waiting();
        self.note_session();
    }

    /// Applies the waiting intents in order, up to the next one that needs the disk
    /// (which goes to the helper thread, the rest staying behind it). Ones made for a
    /// session that has since gone are dropped, once it cannot come back.
    fn drain_waiting(&mut self) {
        while self.preparing.is_none() {
            let Some(first) = self.waiting.front() else {
                break;
            };
            // Files are not added while unused ones are being moved to the Recycle Bin (one
            // could be the file being added): it waits for the move.
            let session = first.session;
            if self.can_come_back(session)
                || self.session_key().0 == session
                    && needs_disk(&first.intent)
                    && self.cleanup.moving()
            {
                break;
            }
            let Some(Waiting { mut intent, pages, tile, .. }) = self.waiting.pop_front() else {
                break;
            };
            if self.session_key().0 != session {
                crate::log::info("an intent waited while the session changed; dropped");
                if is_unasked(&intent) {
                    self.look_over_again();
                } else {
                    self.dropped_with_session(session, "an edit was not done");
                }
                continue;
            }
            // A key that waited while learning applies only if learning still goes on.
            if matches!(intent, Intent::Input(_)) && self.lock().learning().is_none() {
                continue;
            }
            if let (Intent::AssignFiles(p, r, c, _), Some(tile)) = (&mut intent, &tile) {
                // As for files that were copied meanwhile.
                let Some(now) = self.place_of(tile, false) else { continue };
                (*p, *r, *c) = now;
            } else if !self.find_places(&mut intent, &pages, tile.and_then(|t| t.cart)) {
                crate::log::info("an edit waited while its page or tile went; dropped");
                continue;
            }
            if needs_disk(&intent) {
                self.start_prepare(intent);
            } else {
                self.apply_intents(vec![(intent, Prepared::Nothing)]);
            }
        }
    }

    /// Puts an edit at the end of the line.
    pub(super) fn wait_in_line(&mut self, mut intent: Intent) {
        let session = self.session_key().0;
        let pages = {
            let c = self.lock();
            let page = |p: &mut usize| c.project().pages.get(*p).map(|page| page.id);
            page_places(&mut intent).into_iter().map(page).collect()
        };
        let tile = tile_place(&mut intent).map(|(p, r, c)| (*p, *r, *c));
        let tile = tile.and_then(|(p, r, c)| self.tile_at(p, r, c));
        self.waiting.push_back(Waiting { session, intent, pages, tile });
    }

    /// Has an edit that waited go by where its `pages` and its tile are now. False if one has
    /// gone.
    fn find_places(&self, intent: &mut Intent, pages: &[Option<Uuid>], tile: Option<Uuid>) -> bool {
        let c = self.lock();
        // A tile may have gone to another page, so its own page does not matter.
        let from = usize::from(tile.is_some());
        let found = page_places(intent).into_iter().zip(pages).skip(from).all(|(place, page)| {
            page.is_none_or(|id| place_of_page(&c, id).map(|now| *place = now).is_some())
        });
        let (Some(id), Some((p, r, col))) = (tile, tile_place(intent)) else { return found };
        let Some(now) = c.project().cart_position(id) else { return false };
        (*p, *r, *col) = now;
        found
    }

    /// Whether edits are still on their way in (a disk check under way or intents
    /// waiting behind it): quitting now would lose them, so it is asked about.
    pub fn has_unapplied_work(&self) -> bool {
        self.preparing.is_some() || !self.waiting.is_empty()
    }

    /// Whether session number `session` was just replaced by one still loading, so that
    /// Cancel would bring it back. Work done for it is kept until that is settled.
    pub(super) fn can_come_back(&self, session: u64) -> bool {
        self.loading_since.is_some()
            && self
                .revert
                .as_ref()
                .is_some_and(|r| r.history.session_no() == session)
    }

    /// Whether the next work in line waits for a load to end or be cancelled.
    fn waits_for_load(&self) -> bool {
        match &self.preparing {
            Some(p) => self.can_come_back(p.key.0),
            None => self.waiting.front().is_some_and(|w| self.can_come_back(w.session)),
        }
    }

    /// Runs the waiting work to the end, for tests and for quitting. Real use polls.
    /// Work that waits for a load is left: nothing here ends the load.
    pub fn settle(&mut self, limit: Duration) {
        let t = Instant::now();
        while self.has_unapplied_work() && !self.waits_for_load() && t.elapsed() < limit {
            // Edits held for a move to the Recycle Bin go on once it is done.
            if self.cleanup.moving() {
                self.poll_unused(false);
            }
            self.poll_prepared();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Applies intents in the order made. Those that need the disk looked at first (a
    /// file's fingerprint, a folder walk) wait on a helper thread; the intents made
    /// after them wait in line, so the order holds. Playing, stopping and the live
    /// Cart Setup preview never wait in that line: a trigger must not wait for a disk,
    /// and none of them changes what the waiting edits act on.
    pub fn apply(&mut self, intents: Vec<Intent>) {
        let mut ready = Vec::new();
        for intent in intents {
            // A key pressed while learning is an edit (the trigger it learns), so it
            // takes its place in line; outside learning it triggers, and never waits.
            let learned_key = matches!(intent, Intent::Input(_))
                && (self.preparing.is_some() || !self.waiting.is_empty())
                && {
                self.apply_intents(std::mem::take(&mut ready));
                self.lock().learning().is_some()
            };
            if learned_key {
                self.wait_in_line(intent);
            } else if is_live(&intent)
                || (self.preparing.is_none() && self.waiting.is_empty() && !needs_disk(&intent))
            {
                // Learning ended or moved to another cart: a key that waited for the
                // old learning must not turn into a trigger later.
                if matches!(
                    intent,
                    Intent::CancelLearn | Intent::LearnDefault(..) | Intent::LearnOutro(..)
                ) {
                    self.waiting.retain(|w| !matches!(w.intent, Intent::Input(_)));
                }
                ready.push((intent, Prepared::Nothing));
            } else if self.preparing.is_none() && self.waiting.is_empty() && !self.cleanup.moving() {
                // What came before it goes first.
                self.apply_intents(std::mem::take(&mut ready));
                self.start_prepare(intent);
            } else {
                self.apply_intents(std::mem::take(&mut ready));
                self.wait_in_line(intent);
            }
        }
        self.apply_intents(ready);
        // A session opened, created, closed or saved under a new name: a relaunch right
        // now must open that one.
        self.note_session();
    }

    /// Records which saved file is open (see [`open_session_file`]).
    pub fn note_session(&self) {
        let path = self.lock().path().map(|p| p.to_path_buf());
        note_open_session(path);
    }

    fn apply_intents(&mut self, intents: Vec<(Intent, Prepared)>) {
        let mut reopen_prefs = false;
        let ctrl = self.ctrl.clone();
        for (intent, prepared) in intents {
            // What it is for, in case the hold turns out long (at most 60 characters;
            // named before the lock is taken, so it does not add to the hold).
            let what = debug_start(&intent);
            let mut c = Held::new(ctrl.lock().unwrap_or_else(|p| p.into_inner()));
            c.what = Some(what);
            let result: Result<(), String> = match intent {
                Intent::PointerDown(id, b) => {
                    c.pointer_down(id, b);
                    Ok(())
                }
                Intent::EditPress(id) => {
                    c.pointer_down_editing(id);
                    Ok(())
                }
                Intent::PointerUp(id) => {
                    c.pointer_up(id);
                    Ok(())
                }
                Intent::StopAll(fade) => {
                    c.stop_all(fade);
                    Ok(())
                }
                Intent::StopPage(p) => {
                    c.stop_page(p);
                    Ok(())
                }
                Intent::SetPage(p) => {
                    c.set_current_page(p);
                    Ok(())
                }
                Intent::AssignFiles(p, r, col, _) => {
                    let prepared = match prepared {
                        Prepared::Files(f) => f,
                        _ => Vec::new(),
                    };
                    let there = c.project().pages.get(p).and_then(|g| g.cell(r, col));
                    let keeps = self.keeps_label.take();
                    let typed = there.filter(|t| keeps == Some(t.cart.id) && !t.cart.label.is_empty());
                    let typed = typed.map(|t| (t.cart.id, t.cart.label.clone()));
                    let files = prepared.len();
                    let results = c.assign_files_prepared(p, r, col, prepared);
                    if results.is_empty() && files > 0 {
                        crate::log::info("files for a page or tile that is not there");
                        self.not_brought_in(false);
                    }
                    if let Some((id, label)) = typed {
                        c.keep_label(id, label);
                    }
                    let errors: Vec<String> = results
                        .into_iter()
                        .filter_map(|r| r.err())
                        .collect();
                    if let Some(first) = c
                        .project()
                        .pages
                        .get(p)
                        .and_then(|pg| pg.cell(r, col))
                        .map(|x| x.cart.id)
                    {
                        self.select = Some(Some(first));
                    }
                    if errors.is_empty() {
                        Ok(())
                    } else {
                        Err(errors.join("\n"))
                    }
                }
                Intent::ClearCell(p, r, col) => {
                    c.clear_cell(p, r, col);
                    Ok(())
                }
                Intent::MoveCell(a, b) => {
                    c.move_cell(a, b);
                    Ok(())
                }
                Intent::ReplaceCart(was, now) => {
                    if now.label != was.label {
                        self.labels_typed.insert(now.id, self.files_asked);
                    }
                    c.replace_cart(&was, *now);
                    Ok(())
                }
                Intent::ReplaceCartOf(was, now, file) => {
                    if now.label != was.label {
                        self.labels_typed.insert(now.id, self.files_asked);
                    }
                    c.replace_cart_of(*was, *now, file.as_deref());
                    Ok(())
                }
                Intent::SetSpeed(id, field) => {
                    c.edit_cart(id, |x| match field {
                        SpeedField::Preset(v) => x.speed = v,
                        SpeedField::SlowDown(ms) => x.slowdown_ms = ms,
                        SpeedField::SpeedUp(ms) => x.speedup_ms = ms,
                    });
                    Ok(())
                }
                Intent::RenameGroup(id, name) => {
                    let mut groups = c.project().groups.clone();
                    if let Some(g) = groups.iter_mut().find(|g| g.id == id) {
                        g.name = name;
                    }
                    c.set_groups(groups);
                    Ok(())
                }
                Intent::RemoveGroup(id) => {
                    let mut groups = c.project().groups.clone();
                    groups.retain(|g| g.id != id);
                    c.set_groups(groups);
                    Ok(())
                }
                Intent::AddGroup => {
                    c.add_group();
                    Ok(())
                }
                Intent::SetBindingAction(b, a) => {
                    c.set_binding_action(b, a);
                    Ok(())
                }
                Intent::LiveSpeed(id, v) => {
                    c.set_live_speed(id, v, 40);
                    Ok(())
                }
                Intent::SpeedNormal(id) => {
                    c.speed_to_normal(id);
                    Ok(())
                }
                Intent::SlowToStop(id) => {
                    c.slow_to_stop(id);
                    Ok(())
                }
                Intent::ReleaseHolds => {
                    c.release_holds();
                    Ok(())
                }
                Intent::LearnDefault(id) => {
                    let a = c.default_trigger_action();
                    c.start_learn(id, a);
                    Ok(())
                }
                Intent::LearnOutro(id) => {
                    c.start_learn(id, bubble_project::Action::Outro);
                    Ok(())
                }
                Intent::ClearOutroTrigger(id) => {
                    c.clear_bindings(id, None, true);
                    Ok(())
                }
                Intent::Setting(edit) => {
                    let was = &c.project().settings;
                    let mut s = was.clone();
                    edit.apply(&mut s);
                    let wav_on = s.convert_to_wav && !was.convert_to_wav;
                    // Set to what it is: nothing to undo.
                    if s != *was {
                        c.edit_settings(|x| *x = s);
                    }
                    if wav_on {
                        self.want_wav_check(true);
                    }
                    Ok(())
                }
                Intent::AddPage => {
                    let n = c.project().pages.len() + 1;
                    let (r, col) = c
                        .project()
                        .pages
                        .last()
                        .map_or((4, 6), |p| (p.rows, p.cols));
                    match c.add_page(&format!("Page {n}"), r, col) {
                        Some(p) => {
                            c.set_current_page(p);
                            Ok(())
                        }
                        None => Err(format!(
                            "A session has at most {} pages",
                            bubble_project::validate::MAX_PAGES
                        )),
                    }
                }
                Intent::RemovePage(p) => c.remove_page(p).map_err(|e| e.to_string()),
                Intent::CreateControl(p, r, col, kind, group) => {
                    if let Some(id) = c.create_control(p, r, col, kind, group) {
                        self.select = Some(Some(id));
                    }
                    Ok(())
                }
                Intent::ReassignOutputs(from, to, scope) => {
                    let n = c.reassign_outputs(from.as_deref(), &to, &scope);
                    if n == 0 {
                        Err("No tiles matched.".to_string())
                    } else {
                        Ok(())
                    }
                }
                Intent::MoveGroup(from, to) => {
                    if c.move_group(from, to) == 0 {
                        Err("No tiles matched.".to_string())
                    } else {
                        Ok(())
                    }
                }
                Intent::Append(p) => c.append_project(p).map(|first| c.set_current_page(first)),
                Intent::MovePage(a, b) => {
                    // (Fewer pages than when it was asked for: to the end.)
                    let last = c.project().pages.len().saturating_sub(1);
                    c.move_page(a, b.min(last));
                    Ok(())
                }
                Intent::ClearPage(p) => {
                    c.clear_page(p);
                    Ok(())
                }
                Intent::PastePage(p, clip) => {
                    if c.paste_needs_folder(clip.carts.iter().map(|(.., cart)| cart)) {
                        drop(c);
                        self.bring_in(p, 0, 0, Incoming::Page(Box::new(clip)));
                        continue;
                    }
                    let was = c.project_shared();
                    c.paste_page(p, &clip);
                    self.check_what_came_back(&was, c.project());
                    let files = c.take_pasted();
                    drop(c);
                    self.copy_pasted(files);
                    continue;
                }
                Intent::Arrived(_) => {
                    if let Prepared::Arrived(files) = prepared {
                        c.arrive(files);
                    }
                    Ok(())
                }
                // Nothing is done, or said, once the page has gone.
                Intent::RenamePage(id, n) => {
                    if let Some(p) = place_of_page(&c, id) {
                        c.rename_page(p, &n);
                    }
                    Ok(())
                }
                Intent::ResizePage(id, r, col) => place_of_page(&c, id)
                    .map_or(Ok(()), |p| {
                        let was = &c.project().pages[p];
                        let (r, col) = (r.unwrap_or(was.rows), col.unwrap_or(was.cols));
                        c.resize_page(p, r, col)
                    })
                    .map_err(|e| e.to_string()),
                Intent::CancelLearn => {
                    c.cancel_learn();
                    c.learn_step(None);
                    Ok(())
                }
                Intent::LearnStep(which) => {
                    c.learn_step(which);
                    Ok(())
                }
                Intent::ClearStep(which, key) => {
                    c.clear_step_trigger(which, key);
                    Ok(())
                }
                Intent::ClearBindings(id, k) => {
                    c.clear_bindings(id, k, false);
                    Ok(())
                }
                Intent::TakeBackFile(s) => {
                    let was = c.project_shared();
                    s.take_back_file(&mut c);
                    self.check_what_came_back(&was, c.project());
                    Ok(())
                }
                Intent::RestoreBindings(id, saved) => {
                    c.restore_bindings(id, &saved);
                    Ok(())
                }
                Intent::Relink(..) => {
                    let r = match prepared {
                        Prepared::Relink(Ok(x)) => c.relink_prepared(x).map(|_| ()),
                        Prepared::Relink(Err(e)) => Err(e),
                        _ => Err(ControlError::Invalid("not prepared".into())),
                    }
                    .map_err(|e| e.to_string());
                    self.want_collect = true;
                    self.want_wav_check(false);
                    r
                }
                Intent::Retarget(..) => {
                    let by_hand = c.changed_by_hand();
                    if let Prepared::Moves(m) = prepared {
                        c.collected(m);
                    }
                    c.changed_by_itself(by_hand);
                    Ok(())
                }
                Intent::Converted(done, _) => {
                    let by_hand = c.changed_by_hand();
                    if let Prepared::Moves(m) = prepared {
                        c.apply_conversions_prepared(&done, m);
                    }
                    c.changed_by_itself(by_hand);
                    Ok(())
                }
                Intent::CreateSession(parent, typed, wav, then) => {
                    drop(c);
                    match prepared {
                        Prepared::NewSession(Ok(done)) => {
                            let NewSessionDone {
                                file,
                                project,
                                write_error,
                            } = done;
                            if let Some(project) = project {
                                // Opened with the lock held only for this swap; the
                                // file was already written on the helper thread.
                                let saved = write_error.is_none();
                                self.tile_setup = None;
                                self.lock()
                                    .replace_project(*project, saved.then(|| file.clone()));
                                self.select = Some(None);
                                match write_error {
                                    None => {
                                        self.saved_at = Some(std::time::SystemTime::now());
                                        self.prefs.add_recent(file.clone());
                                        reopen_prefs = true;
                                    }
                                    Some(e) => self.prompts.error = Some(e),
                                }
                            }
                            let name = bubble_project::session::clean_name(&typed);
                            self.start_after_create(then, file, name, wav);
                        }
                        Prepared::NewSession(Err(why)) => {
                            // Its panel comes back: edits made from here on are new ones.
                            let agreed = self.create_agreement(&then);
                            // Its panel comes back: files to add still can be, but
                            // nothing leaves the session after a failure.
                            if matches!(then, AfterCreate::SaveAs) && !self.assign_follows() {
                                self.save_as_failed();
                            }
                            // Back to the New Session dialog, name and location kept,
                            // with the reason said as before.
                            self.prompts.error = Some(format!(
                                "BubbleWorks couldn\u{2019}t create the session \u{201c}{typed}\u{201d}.\n{why}"
                            ));
                            self.prompts.new_session = Some(NewSession {
                                name: typed,
                                location: parent,
                                then,
                                error: Some(why),
                                convert_to_wav: wav,
                                agreed,
                            });
                        }
                        _ => self.prompts.error = Some("Could not create the session.".into()),
                    }
                    continue;
                }
                Intent::SaveAsWith(p, ..) => match match prepared {
                    Prepared::SaveAs(r) => match *r {
                        Ok(done) => Ok(c.finish_save_as_encoded(done)),
                        Err(e) => Err(e),
                    },
                    _ => Err(ControlError::Invalid("not prepared".into())),
                } {
                    Ok(bytes) => {
                        let then_remove = self.earlier_autosaves(&c);
                        let session = c.session_no();
                        drop(c);
                        self.save_sent(session, &p);
                        self.writer.submit(WriteJob::Session {
                            path: p.clone(),
                            bytes,
                            then_remove,
                        });
                        self.prefs.add_recent(p);
                        reopen_prefs = true;
                        continue;
                    }
                    Err(e) => {
                        let session = c.session_no();
                        self.nothing_follows(session);
                        Err(e.to_string())
                    }
                },
                Intent::RestoreBackup(file) => {
                    drop(c);
                    match prepared {
                        Prepared::Restore(Ok((project, found))) => {
                            self.leave_tile_setup();
                            self.remember_for_revert();
                            self.loading_since = Some(Instant::now());
                            let mut c = self.lock();
                            let path = c.path().map(Path::to_path_buf);
                            // Its files were looked up on the helper thread.
                            c.use_resolved(found);
                            let old = c.replace_project(*project, path);
                            c.set_dirty();
                            drop(c);
                            self.remember_history(old);
                            // As when a session opens: it may be from before audio from
                            // elsewhere was copied in.
                            self.want_collect = true;
                            self.select = Some(None);
                            crate::log::info(&format!("restored {}", file.file().display()));
                        }
                        Prepared::Restore(Err(e)) => {
                            self.prompts.error =
                                Some(file.not_restored(jiff::Zoned::now().date(), &e));
                        }
                        _ => {
                            self.prompts.error =
                                Some(file.not_restored(jiff::Zoned::now().date(), "not prepared"));
                        }
                    }
                    continue;
                }
                Intent::Refresh => {
                    c.refresh_assets();
                    Ok(())
                }
                Intent::Input(ev) => {
                    c.handle_input(&ev);
                    Ok(())
                }
                Intent::Open(p) => {
                    drop(c);
                    self.start_open(p, false);
                    continue;
                }
                Intent::LiveGain(id, db, muted) => {
                    c.set_live_gain(id, db, muted);
                    Ok(())
                }
                Intent::LivePan(id, pan) => {
                    c.set_live_pan(id, pan);
                    Ok(())
                }
                Intent::LiveSpeedRamp(id, v, ms) => {
                    c.set_live_speed(id, v, ms);
                    Ok(())
                }
                Intent::LiveLoop(id, looping) => {
                    c.set_live_loop(id, looping);
                    Ok(())
                }
                Intent::LiveFades(id, fade_in, fade_out) => {
                    c.set_live_fades(id, fade_in, fade_out);
                    Ok(())
                }
                Intent::LiveTrim(id, a, b) => {
                    c.set_live_trim(id, a, b);
                    Ok(())
                }
                Intent::Seek(id, s) => {
                    c.seek(id, s);
                    Ok(())
                }
                Intent::PreviewAt(cart, s) => {
                    c.preview_at(&cart, s);
                    Ok(())
                }
                Intent::KillCart(id) => {
                    c.stop_cart(id, false);
                    Ok(())
                }
                Intent::Preview(cart) => {
                    c.preview(&cart);
                    Ok(())
                }
                Intent::Trigger(id) => {
                    c.trigger(id, TriggerSource::Ui, None);
                    Ok(())
                }
                Intent::Undo => {
                    let was = c.project_shared();
                    c.undo();
                    self.check_what_came_back(&was, c.project());
                    Ok(())
                }
                Intent::CloseSession => {
                    // Changes were saved or given up: their autosaves go too.
                    let files = self.autosave_files(&c);
                    self.writer.submit(WriteJob::Remove(files));
                    c.replace_project(Controller::new_project("Untitled"), None);
                    self.tile_setup = None;
                    self.select = Some(None);
                    self.saved_at = None;
                    self.prefs.last_project = None;
                    reopen_prefs = true;
                    crate::log::info("session closed");
                    Ok(())
                }
                Intent::Redo => {
                    let was = c.project_shared();
                    c.redo();
                    self.check_what_came_back(&was, c.project());
                    Ok(())
                }
                Intent::Paste(p, r, col, clip) => {
                    if c.paste_needs_folder([&clip]) {
                        drop(c);
                        self.bring_in(p, r, col, Incoming::Tile(Box::new(clip)));
                        continue;
                    }
                    let was = c.project_shared();
                    if let Some(id) = c.paste_cart(p, r, col, &clip) {
                        self.select = Some(Some(id));
                    }
                    self.check_what_came_back(&was, c.project());
                    let files = c.take_pasted();
                    drop(c);
                    self.copy_pasted(files);
                    continue;
                }
                Intent::PasteAttrs(from, targets, what) => {
                    c.paste_attributes(&from, &targets, what);
                    Ok(())
                }
                Intent::Save => match c.begin_save_shared() {
                    Ok((path, project)) => {
                        let then_remove = self.autosave_files(&c);
                        let backups = crate::backups::folder(project.id);
                        let session = c.session_no();
                        // Turned into text with the lock let go (as autosave is): a
                        // large session takes a while, and a trigger must not wait.
                        drop(c);
                        let bytes = match Controller::encode_snapshot(&project) {
                            Ok(b) => b,
                            Err(e) => {
                                // Not saved after all: the session is unsaved again.
                                self.lock().save_finished(&path, false);
                                self.nothing_follows(session);
                                self.prompts.error = Some(e.to_string());
                                continue;
                            }
                        };
                        if let Some(dir) = backups {
                            self.writer.submit(WriteJob::Backup {
                                dir,
                                bytes: bytes.clone(),
                            });
                        }
                        self.backup_at = Instant::now();
                        self.save_sent(session, &path);
                        self.writer.submit(WriteJob::Session {
                            path,
                            bytes,
                            then_remove,
                        });
                        continue;
                    }
                    Err(e) => {
                        let session = c.session_no();
                        self.nothing_follows(session);
                        Err(e.to_string())
                    }
                },
            };
            drop(c);
            if let Err(e) = result {
                self.prompts.error = Some(e);
            }
        }
        self.note_tile_setup();
        if reopen_prefs {
            self.save_prefs();
        }
    }

    /// Keeps the session's current state as a version for Restore from Backup.
    pub fn keep_backup(&mut self) {
        self.backup_at = Instant::now();
        // Written out after the lock is let go: a large session takes a while to turn
        // into text, and a hot key or MIDI trigger must not wait for it.
        let project = self.lock().project_shared();
        let (id, bytes) = (
            project.id,
            bubble_project::io::to_json_string(&project).into_bytes(),
        );
        if let Some(dir) = crate::backups::folder(id) {
            self.writer.submit(WriteJob::Backup { dir, bytes });
        }
    }

    /// Keeps the session as it is, for Cancel to go back to.
    fn remember_for_revert(&mut self) {
        let (project, path, dirty) = {
            let c = self.lock();
            (
                c.project_shared(),
                c.path().map(Path::to_path_buf),
                c.is_dirty(),
            )
        };
        self.revert = Some(Revert {
            project,
            history: Default::default(),
            path,
            dirty,
            saved_at: self.saved_at,
            last_project: self.prefs.last_project.clone(),
        });
    }

    /// Keeps the undo and redo of the session just replaced with it, for Cancel.
    fn remember_history(&mut self, old: bubble_control::History) {
        if let Some(r) = &mut self.revert {
            r.history = old;
        }
    }

    /// The states of a session Cancel would bring back, its undo and redo included: their
    /// files are still in use.
    pub(crate) fn revert_projects(&self) -> impl Iterator<Item = &Arc<Project>> {
        self.revert
            .iter()
            .flat_map(|r| std::iter::once(&r.project).chain(r.history.projects()))
    }

    /// The recovery question answered with Restore: the autosave comes in, unsaved, as the
    /// session it belongs to (none: untitled).
    /// The file stays until this is saved, or given up: it is all there is of the work.
    pub fn recover(&mut self, autosave: &Path, session: Option<PathBuf>) {
        let untitled = session.is_none();
        match bubble_project::io::load_kept(autosave) {
            Ok(p) => {
                let mut c = self.lock();
                c.replace_project(p, session.clone());
                c.set_dirty();
                if let Some(session) = session {
                    c.set_autosaved_at(Some((session, autosave.to_path_buf())));
                } else {
                    c.set_kept_at(autosave.to_path_buf());
                }
                drop(c);
                // As when a session opens: what Bubble did to the one before is done again.
                self.want_collect = true;
                self.want_wav_check(true);
                if untitled {
                    self.recovered.push(autosave.to_path_buf());
                }
                self.tile_setup = None;
                self.select = Some(None);
                self.note_session();
            }
            Err(e) => self.prompts.error = Some(format!("Could not restore: {e}")),
        }
    }

    /// Whether a session is on its way in: the loading dialog is up, and input waits.
    pub fn session_loading(&self) -> bool {
        self.opening.is_some()
            || self.loading_since.is_some()
            || self.reverting
            || self.job.as_ref().is_some_and(|j| j.control.in_bytes)
    }

    /// Cancel in the loading dialog: back to how things were before it began.
    pub fn cancel_load(&mut self) {
        if self.reverting {
            return;
        }
        // An import kept for the session before is not what is loading.
        if self
            .job
            .as_ref()
            .is_some_and(|j| j.control.in_bytes && !self.can_come_back(j.session))
        {
            self.cancel_job();
        } else if self.opening.take().is_some() {
            crate::log::info("cancelled opening a session");
        } else if let Some(r) = self.revert.take() {
            crate::log::info("cancelled loading a session; going back");
            self.loading_since = Some(Instant::now());
            self.reverting = true;
            let mut c = self.lock();
            c.put_back(r.project, r.path, r.history);
            if r.dirty {
                c.set_dirty();
            }
            let offered = c.autosaved_at().is_some();
            drop(c);
            if offered {
                self.find_recoverable();
            }
            self.note_session();
            self.saved_at = r.saved_at;
            self.select = Some(None);
            self.prefs.last_project = r.last_project;
            self.save_prefs();
        }
    }

    /// Reads a project on a helper thread; `poll_open` applies it.
    pub fn start_open(&mut self, path: PathBuf, startup: bool) {
        crate::log::info(&format!("opening {}", path.display()));
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = self.repaint.clone();
        let p = path.clone();
        // Kept here: if the thread can't start, its failure goes the usual way.
        let failed = tx.clone();
        let started = std::thread::Builder::new()
            .name("bubble-open".into())
            .spawn(move || {
                // Test aid: a slow disk, to see the wall while a session opens.
                if let Some(ms) = std::env::var("BUBBLE_TEST_SLOW_OPEN_MS").ok().and_then(|v| v.parse().ok()) {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
                let r = bubble_project::io::load(&p).map_err(|e| e.to_string());
                // Its files are looked up here, off the session's lock.
                let r = r.map(|project| {
                    let found = bubble_control::assets::resolve_all(&project, p.parent());
                    (project, found)
                });
                let _ = tx.send(r);
                repaint();
            });
        if let Err(e) = started {
            crate::log::info(&format!("could not start opening the session: {e}"));
            let _ = failed.send(Err(format!("The session could not be opened now ({e}). Try again.")));
        }
        self.opening = Some((path, startup, rx));
        self.kept_while_opening = false;
    }

    pub fn poll_open(&mut self) {
        let Some((path, startup, rx)) = &self.opening else {
            return;
        };
        let Ok(result) = rx.try_recv() else { return };
        let (path, startup) = (path.clone(), *startup);
        self.opening = None;
        // Edited in Tile setup while it was read: not agreed to be lost.
        if result.is_ok() && (self.kept_while_opening || self.setup_edited()) {
            crate::log::info("edited meanwhile: opening the session is asked about again");
            let session = self.lock().session_no();
            self.ask_again = Some((session, AfterSave::Perform(PendingAction::Open(path))));
            return;
        }
        match result {
            Ok((project, found)) => {
                crate::log::info(&format!(
                    "opened: {} page(s), {} audio file(s)",
                    project.pages.len(),
                    project.assets.len()
                ));
                if self.prefs.adopt_from_session(&project.settings) {
                    crate::log::info("output level, limiter or mouse mode taken from the session");
                    self.apply_machine();
                }
                self.loading_since = Some(Instant::now());
                self.cloud_checked = None;
                self.cloud_alerted = false;
                self.leave_tile_setup();
                self.remember_for_revert();
                let old = {
                    let mut c = self.lock();
                    c.use_resolved(found);
                    let old = c.replace_project(project, Some(path.clone()));
                    c.set_autosaved_at(None);
                    old
                };
                self.remember_history(old);
                self.note_session();
                self.select = Some(None);
                self.saved_at = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                self.want_collect = true;
                self.want_wav_check(true);
                self.prefs.add_recent(path);
                self.save_prefs();
                self.find_recoverable();
            }
            // A last project that no longer exists is not worth an error at start-up.
            Err(_) if startup && !path.exists() => {}
            Err(e) => {
                crate::log::info(&format!("could not open {}: {e}", path.display()));
                self.prompts.error = Some(format!("Could not open {}:\n{e}", path.display()));
            }
        }
    }

    pub fn autosave(&mut self) {
        self.poll_writes();
        // A write that hangs (network or cloud folder, a lock) is said so in the page
        // bar's alerts, without an alert box in the middle of a show. Saves and autosaves share a
        // writer, so this covers either.
        if let Some((file, newly)) = self.writer.slow(crate::autosave::SLOW_AFTER) {
            if newly {
                let msg = format!("Saving is taking a long time: {file}");
                crate::log::info(&msg);
                self.autosave_slow = Some(msg);
            }
        } else if self.autosave_slow.take().is_some() {
            crate::log::info("the slow write has finished");
        }
        let (edits, dirty, id, path) = {
            let c = self.lock();
            (
                c.edit_count(),
                c.is_dirty(),
                c.project().id,
                c.path().map(|p| p.to_path_buf()),
            )
        };
        note_open_session(path);
        // The list in the menu: its own folder, on this computer, when it changes.
        if self.backups_of != Some(id) {
            self.backups_of = Some(id);
            self.backup_versions = crate::backups::folder(id)
                .map(|d| crate::backups::versions(&d))
                .unwrap_or_default();
        }
        // A version for Restore from Backup, every so often while there are new edits.
        if edits != self.backup_edits && self.backup_at.elapsed() >= BACKUP_EVERY {
            self.backup_edits = edits;
            self.keep_backup();
        }
        if edits != self.autosave.seen {
            self.autosave.seen = edits;
            self.autosave.changed = Instant::now();
            self.autosave.waiting.get_or_insert_with(Instant::now);
            // A new edit tries at the usual pace, not the slowed-down one.
            self.autosave.failures = 0;
        }
        if !dirty {
            self.autosave.waiting = None;
        }
        let Some(waiting) = self.autosave.waiting else {
            return;
        };
        // Soon after an edit settles; in a long run of edits, still every so often. After
        // a failed autosave both waits are at least the retry delay.
        let quiet = self.autosave.quiet();
        if !self.autosave_flight.is_writing()
            && (self.autosave.changed.elapsed() >= quiet
                || waiting.elapsed() >= AUTOSAVE_EVERY.max(quiet))
        {
            self.autosave.waiting = None;
            self.write_autosave();
        }
    }

    /// Writes unsaved changes next to the project (`<file>.autosave`) or, for an
    /// untitled project, into the recovery folder. Never overwrites the project file.
    pub fn write_autosave(&mut self) {
        let c = self.lock();
        if !c.is_dirty() {
            return;
        }
        let project = c.project_shared();
        let target = crate::autosave::target(&c, self.session_id);
        drop(c);
        if let Some(path) = target {
            self.autosave_flight.start();
            // The session is turned into text on the writer's thread.
            self.writer.submit(WriteJob::AutosaveOf { path, project });
        }
    }

    pub fn remove_autosave(&self) {
        let files = self.autosave_files(&self.lock());
        self.writer.submit(WriteJob::Remove(files));
    }

    /// "Restore unsaved changes?" answered for `prompts.recover[row]`. Restoring takes the
    /// open session's place, so unsaved work in that is asked about, as for any change.
    pub fn answer_recover(&mut self, row: usize, restore: bool, snap: &Snapshot) {
        if row >= self.prompts.recover.len() {
            return;
        }
        let (file, session) = self.prompts.recover.remove(row);
        if !restore {
            crate::log::info(&format!("recovery file discarded: {}", file.display()));
            self.recovered.push(file.clone());
            self.writer.submit(WriteJob::Remove(vec![file]));
        } else if self.setup_edited() {
            self.setup_first(PendingAction::Recover(file, session));
        } else if self.unsaved(snap) && !(self.is_open(&session) && self.only_own_changes()) {
            self.ask_to_save(PendingAction::Recover(file, session));
        } else {
            self.recover(&file, session);
        }
    }

    fn is_open(&self, session: &Option<PathBuf>) -> bool {
        session.is_some() && self.lock().path() == session.as_deref()
    }

    /// Every unsaved change of the open session, those on their way in included, is one
    /// Bubble made by itself as it opened.
    fn only_own_changes(&self) -> bool {
        let (by_hand, session) = {
            let c = self.lock();
            (c.changed_by_hand(), c.session_no())
        };
        !by_hand
            && self.preparing.as_ref().is_none_or(|p| p.unasked)
            && self.waiting.iter().all(|w| is_unasked(&w.intent))
            && self.job.as_ref().is_none_or(|j| j.unasked || j.session != session)
            && !self.queued_for(session)
    }

    /// Looks for unsaved work left by a previous session. From here on the open session is
    /// not autosaved over what is found beside it.
    pub fn find_recoverable(&mut self) {
        let mut found = Vec::new();
        // The lock is let go before the disk is asked anything.
        let (session, own) = {
            let c = self.lock();
            let own = c.autosaved_at().map(|(_, a)| a.to_path_buf());
            (c.path().map(|p| p.to_path_buf()), own)
        };
        if let Some(p) = session {
            // Any autosave still there is offered, whether or not it is newer than the
            // session file. A Save removes the autosaves it replaced (and only those:
            // see `WriteJob::RemoveOlder`), so one that is left holds edits the saved
            // file does not, such as those made while a slow Save was under way, which
            // land in a file older than the session file. (The one risk is a leftover
            // of a Save that was cut short before it could remove it: the choice then
            // is Restore or Discard, and nothing is lost either way.)
            let crate::autosave::LeftBehind { files, place } = crate::autosave::left_behind(&p);
            if let Some(place) = place.filter(|_| own.is_none()) {
                self.lock().set_autosaved_at(Some((p.clone(), place)));
            }
            let theirs = files.into_iter().filter(|f| Some(f) != own.as_ref());
            found.extend(theirs.map(|f| (f, Some(p.clone()))));
        }
        if let Some(d) = recovery_dir()
            && let Ok(rd) = std::fs::read_dir(d)
        {
            {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.extension()
                        .is_some_and(|x| x == bubble_project::io::EXTENSION)
                    {
                        found.push((p, None));
                    }
                }
            }
        }
        // Nor what was just given up, which is about to go.
        let going = self.given_up.as_ref().map(|(_, files)| files);
        found.retain(|(p, _)| {
            !self.recovered.contains(p) && !going.is_some_and(|files| files.contains(p))
        });
        self.look_at_times(found.iter().map(|(p, _)| p.clone()).collect());
        self.prompts.recover = found;
    }

    /// Reads when `files` were written, for the question about them. Elsewhere: the
    /// interface never waits for a disk for it.
    fn look_at_times(&mut self, files: Vec<PathBuf>) {
        self.prompts.looking_at_times = None;
        self.prompts.recover_times.clear();
        if files.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = self.repaint.clone();
        let look = move || {
            let time = |f: PathBuf| crate::backups::written(&f).map(|t| (f, t));
            let _ = tx.send(files.into_iter().filter_map(time).collect());
            wake();
        };
        if std::thread::Builder::new().name("unsaved-times".into()).spawn(look).is_ok() {
            self.prompts.looking_at_times = Some((Instant::now(), rx));
        }
    }

    /// Every frame: takes the times once they are there.
    pub fn poll_recover_times(&mut self) {
        let Some((_, rx)) = &self.prompts.looking_at_times else { return };
        match rx.try_recv() {
            Ok(times) => self.prompts.recover_times = times.into_iter().collect(),
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => {}
        }
        self.prompts.looking_at_times = None;
    }

    /// Whether the question about unsaved work can be asked: it says when that was written,
    /// but does not wait long for a slow disk to tell.
    pub fn recover_ready(&self) -> bool {
        const LONGEST: Duration = Duration::from_secs(1);
        let looking = self.prompts.looking_at_times.as_ref();
        looking.is_none_or(|(since, _)| since.elapsed() >= LONGEST)
    }

    /// When the unsaved work first asked about was written, if that is known.
    pub fn recover_time(&self) -> Option<jiff::civil::DateTime> {
        let (file, _) = self.prompts.recover.first()?;
        self.prompts.recover_times.get(file).copied()
    }

    pub fn save_or_save_as(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if snap.path.is_some() {
            intents.push(Intent::Save);
        } else {
            self.begin_new_session(String::new(), AfterCreate::SaveAs);
        }
    }

    /// The page at this place, to be found again later.
    pub fn page_at(&self, page: usize) -> Option<PageAt> {
        let c = self.lock();
        let id = c.project().pages.get(page)?.id;
        Some(PageAt { session: c.session_no(), id })
    }

    /// Where that page is now, if it is still there.
    pub fn page_now(&self, at: PageAt) -> Option<usize> {
        let c = self.lock();
        if c.session_no() == at.session { place_of_page(&c, at.id) } else { None }
    }

    /// Where a tile of that session is now, if it is still there.
    fn tile_now(&self, session: u64, id: Uuid) -> Option<(usize, u16, u16)> {
        let c = self.lock();
        if c.session_no() == session { c.project().cart_position(id) } else { None }
    }

    /// Asks for audio files, or one, for a tile of the page at this place.
    pub fn ask_for_files(&mut self, page: usize, row: u16, col: u16, many: bool) {
        let tile = {
            let c = self.lock();
            c.project().pages.get(page).and_then(|p| p.cell(row, col)).map(|t| t.cart.id)
        };
        if let Some(page) = self.page_at(page) {
            self.files.request(Purpose::Assign { page, row, col, tile, many });
        }
    }

    /// Turns finished file dialogs into intents.
    pub fn file_results(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        for (purpose, paths) in self.files.poll() {
            if paths.is_empty() {
                continue;
            }
            match purpose {
                Purpose::Assign { page, row, col, tile, .. } => {
                    let place = match (tile, self.page_now(page)) {
                        (Some(id), _) => self.tile_now(page.session, id).map(Some),
                        // Another tile may be there by now: it keeps its file.
                        (None, Some(p)) => {
                            Some(session::free_place(self.lock().project(), p, row, col))
                        }
                        (None, None) => None,
                    };
                    match place {
                        Some(Some((p, r, c))) => self.assign_into_session(p, r, c, paths),
                        Some(None) => self.page_is_full(),
                        None => {
                            crate::log::info("files chosen for a page or tile that has gone");
                            self.not_brought_in(false);
                        }
                    }
                }
                Purpose::Relink(a) => intents.push(Intent::Relink(a, paths[0].clone())),
                Purpose::Open(agreed) => {
                    self.open_chosen(paths[0].clone(), agreed, snap, intents)
                }
                Purpose::ChooseFolder => self.set_session_location(paths[0].clone()),
            }
        }
    }

    /// Leaving the open session (close, new, open, import as a new session, restore a
    /// backup) is always asked about first: the save question when there are changes,
    /// otherwise "Close …?". Nothing open, or a change already agreed (a file chosen in
    /// the Open panel that followed the question), goes ahead.
    ///
    /// A question owns its action until it is answered: another request never takes its
    /// place, or the button would do something the question did not say. A named file to
    /// open waits its turn, wherever it was chosen (Explorer, the Finder, a drop, Open
    /// Recent); the other choices are refused, being easy to make again.
    pub fn request(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.request_agreed(a, None, snap, intents);
    }

    /// As [`request`](Self::request), for a change that may have been agreed already.
    pub(super) fn request_agreed(
        &mut self,
        a: PendingAction,
        agreed: Option<Agreement>,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) {
        if self.change_coming()
            || (snap.dirty || session_open(snap)) && self.change_under_way()
        {
            match a {
                PendingAction::Open(p) | PendingAction::Import(p) => self.open_later(p),
                a => {
                    if self.after_save.is_some() {
                        self.refused_saving = Some(Instant::now());
                    }
                    crate::log::info(&format!(
                        "{} not done: another change of session is being asked about or made",
                        a.name()
                    ));
                }
            }
            return;
        }
        self.newer_choice();
        if matches!(
            a,
            PendingAction::New | PendingAction::Open(_) | PendingAction::Import(_)
        ) {
            self.forget_later();
        }
        let Some(a) = self.setup_first(a) else { return };
        if self.still_agreed(agreed) {
            self.perform(a, intents);
        } else {
            self.ask_to_leave(a, snap, intents);
        }
    }

    /// What Tile setup's question came before goes on. A file opened meanwhile still waits
    /// its turn.
    pub fn after_setup(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.ask_to_leave(a, snap, intents);
    }

    fn ask_to_leave(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if self.unsaved(snap) {
            self.ask_to_save(a);
        } else if session_open(snap) {
            self.prompts.confirm_change = Some(a);
        } else {
            self.perform(a, intents);
        }
    }

    /// The agreement to leave the session as it is now.
    fn agreement(&self) -> Agreement {
        // One look at the session at a time: each takes its lock.
        let coming = self.work_coming();
        let session = self.session_key();
        let edits = self.lock().edit_count();
        Agreement {
            session,
            edits,
            coming,
        }
    }

    /// The agreement of a new session's panel that comes back after a failure.
    fn create_agreement(&self, then: &AfterCreate) -> Option<Agreement> {
        (!matches!(then, AfterCreate::SaveAs)).then(|| self.agreement())
    }

    /// Whether leaving the open session now would lose an edit.
    pub(super) fn edits_to_lose(&self) -> bool {
        let dirty = self.lock().is_dirty();
        dirty || self.work_coming()
    }

    fn still_agreed(&self, agreed: Option<Agreement>) -> bool {
        agreed.is_some_and(|a| {
            let now = self.agreement();
            a.session == now.session && a.edits == now.edits && (a.coming || !now.coming)
        })
    }

    /// Another session is on its way in already, its folder or file being looked at, or
    /// an import that opens one when it is done.
    fn change_coming(&self) -> bool {
        self.preparing.as_ref().is_some_and(|p| p.changes)
            || self.waiting.iter().any(|w| changes_session(&w.intent))
            || self.job.as_ref().is_some_and(|j| j.opens)
            || self.queued_opens()
    }

    /// Edits are on their way into the open session: files being checked, or copied by a
    /// job. Leaving it now would lose them, so they count as unsaved. A job told to stop
    /// brings none, and may never end (a share that is gone).
    pub(super) fn work_coming(&self) -> bool {
        let session = self.lock().session_no();
        self.has_unapplied_work()
            || self
                .job
                .as_ref()
                .is_some_and(|j| !j.opens && !j.control.cancelled() && j.session == session)
            || self.queued_for(session)
    }

    fn unsaved(&self, snap: &Snapshot) -> bool {
        snap.dirty || self.work_coming()
    }

    /// Leaving the session is being asked about, or was agreed and is being done: its file
    /// is being chosen or named, its save is still being written, or the next session is
    /// coming in.
    pub fn change_under_way(&self) -> bool {
        self.leaving() || self.session_loading()
    }

    /// As [`Core::change_under_way`], but for a session whose audio is still being loaded.
    pub(super) fn leaving(&self) -> bool {
        self.prompts.confirm_discard.is_some()
            || self.prompts.confirm_change.is_some()
            || self.prompts.confirm_setup.is_some()
            || self.prompts.import_choice.is_some()
            || self.prompts.new_session.is_some()
            || self.files.choosing_session()
            || self.after_save.is_some()
            || self.change_coming()
    }

    /// A file that only waited for the tiles to stop is not asked about again once it, or
    /// another session, was chosen by hand.
    pub(super) fn forget_later(&mut self) {
        if let Some(old) = self.later.take() {
            crate::log::info(&format!("{} no longer waits: a later choice", old.display()));
        }
    }

    /// Keeps a file to open until the change under way is dealt with: the last one, if
    /// there are several.
    pub(super) fn open_later(&mut self, path: PathBuf) {
        let p = &self.prompts;
        let after_setup = match &p.confirm_setup {
            Some(AfterSave::Perform(a)) => Some(a),
            _ => None,
        };
        let asked = [p.confirm_discard.as_ref(), p.confirm_change.as_ref(), after_setup]
            .into_iter()
            .flatten()
            .find_map(|a| match a {
                PendingAction::Open(p) | PendingAction::Import(p) => Some(p),
                _ => None,
            })
            .or(p.import_choice.as_ref().map(|c| &c.file));
        if asked.is_some_and(|p| same_file(p, &path)) {
            // Opened twice: the question on screen is about it already.
            return;
        }
        // Or it is the session coming in.
        let coming = match &self.opening {
            Some((p, ..)) => Some(p.clone()),
            None if self.session_loading() => self.lock().path().map(Path::to_path_buf),
            None => None,
        };
        if coming.is_some_and(|p| same_file(&p, &path)) {
            return;
        }
        crate::log::info(&format!(
            "{} waits: another change of session is being asked about or made",
            path.display()
        ));
        if let Some(old) = self.later.replace(path)
            && !self.later.as_ref().is_some_and(|p| same_file(p, &old))
        {
            crate::log::info(&format!("{} is not opened: a later file was", old.display()));
        }
    }

    /// A file that was not answered about is asked about in its turn, unless a later one is.
    pub fn offer_again(&mut self, then: AfterSave) {
        if let AfterSave::Perform(PendingAction::Open(p) | PendingAction::Import(p)) = then {
            let later = self.later.take();
            self.open_later(p);
            if let Some(later) = later {
                self.open_later(later);
            }
        }
    }

    /// Said for a while after a choice was refused for a save, until that save is done;
    /// and when it was refused.
    pub(crate) fn saving_note(&self) -> Option<(&'static str, Instant)> {
        self.refused_saving
            .filter(|at| self.after_save.is_some() && at.elapsed() < audio_out::PROBLEM_SHOWN)
            .map(|at| ("Still saving: choose again when it is done", at))
    }

    /// What the alerts say of a file that waits only for the tiles to stop. Said once, it
    /// is said until the file is opened, dropped or asked about: it still waits in the
    /// short gap between two tiles, and the button must not come and go with each.
    pub(crate) fn later_note(&self, snap: &Snapshot) -> Option<String> {
        use bubble_control::CartState as S;
        let playing = snap
            .runtime
            .values()
            .any(|r| matches!(r.state, S::Playing | S::Stopping));
        if !(playing || self.alerts.waits_to_open()) || self.change_under_way() {
            return None;
        }
        if self.ask_again.is_some() {
            return Some(ASKS_AGAIN.into());
        }
        let path = self.later.as_ref()?;
        Some(format!(
            "\u{201c}{}\u{201d} waits to open until nothing is playing",
            session::file_name(path)
        ))
    }

    /// Opens the file that waited, asking as always, once nothing is left of the change it
    /// waited for and the interface says it is a quiet moment: its question would lock the
    /// tiles in the middle of a show. The alerts say it waits. Every frame, with a
    /// snapshot taken after the last intents were applied.
    pub fn raise_later(&mut self, quiet: bool, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if !quiet || self.change_under_way() || self.files.in_progress() {
            return;
        }
        if self.ask_again.is_some() {
            self.raise_again(snap, intents);
            return;
        }
        if self.later.is_none() || self.has_jobs() || self.has_unapplied_work() {
            return;
        }
        if let Some(path) = self.later.take() {
            if snap.path.as_deref().is_some_and(|p| same_file(p, &path)) {
                crate::log::info(&format!("{} is open already", path.display()));
            } else {
                self.open_any(path, snap, intents);
            }
        }
    }

    /// File ▸ Restore from Backup ▸ a version: asks about it, or says so if it has gone
    /// since the menu was made. Never another version. From here on its file is kept.
    pub fn request_restore(&mut self, file: PathBuf, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some(chosen) = crate::backups::Chosen::new(file) else {
            return;
        };
        // One look in Bubble's own folder on this computer, as when the menu's list is made.
        let why = if !chosen.is_there() {
            BACKUP_GONE
        } else if chosen.file().parent() != crate::backups::folder(snap.project.id).as_deref() {
            "It belongs to a session that is no longer open."
        } else {
            self.request(PendingAction::Restore(chosen), snap, intents);
            return;
        };
        crate::log::info(&format!("not restored: {}: {why}", chosen.file().display()));
        self.prompts.error = Some(chosen.not_restored(jiff::Zoned::now().date(), why));
    }

    /// The import question answered with a new session: only unsaved changes are asked
    /// about, unless that was done before the file was chosen.
    pub fn import_as_new(
        &mut self,
        choice: ImportChoice,
        snap: &Snapshot,
        intents: &mut Vec<Intent>,
    ) {
        let Some(a) = self.setup_first(PendingAction::Import(choice.file)) else { return };
        if self.unsaved(snap) && !self.still_agreed(choice.agreed) {
            self.ask_to_save(a);
        } else {
            self.perform(a, intents);
        }
    }

    /// "Close …?" was agreed. An edit that came in while it was on screen was not.
    pub fn close_agreed(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some(a) = self.setup_first(a) else { return };
        if self.unsaved(snap) {
            self.ask_to_save(a);
        } else {
            self.perform(a, intents);
        }
    }

    pub fn perform(&mut self, a: PendingAction, intents: &mut Vec<Intent>) {
        match a {
            PendingAction::New => {
                let agreed = self.agreement();
                self.begin_new_session(String::new(), AfterCreate::Empty);
                if let Some(ns) = &mut self.prompts.new_session {
                    ns.agreed = Some(agreed);
                }
            }
            PendingAction::Create(ns) => intents.push(ns.intent()),
            PendingAction::Recover(file, session) => self.recover(&file, session),
            PendingAction::Open(p) => intents.push(Intent::Open(p)),
            PendingAction::Import(p) => {
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().trim_start_matches('~').to_string())
                    .unwrap_or_default();
                let agreed = self.agreement();
                self.begin_new_session(stem, AfterCreate::Import(p));
                if let Some(ns) = &mut self.prompts.new_session {
                    ns.agreed = Some(agreed);
                }
            }
            PendingAction::Close => intents.push(Intent::CloseSession),
            PendingAction::Restore(p) => intents.push(Intent::RestoreBackup(p)),
            PendingAction::Browse => {
                let agreed = self.agreement();
                self.files.request(Purpose::Open(Some(agreed)));
            }
        }
    }

}

/// A session is open, or carts are on the wall (an untitled session).
fn session_open(snap: &Snapshot) -> bool {
    snap.path.is_some() || snap.project.carts().next().is_some()
}

/// Whether two paths name one file, without asking the disk. Windows does not tell
/// capitals apart, and Explorer may give them otherwise than the session was opened with.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || cfg!(windows)
            && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Keeps the larger peak of each channel per cart.
fn merge_peaks(
    acc: &mut HashMap<Uuid, bubble_engine::VoicePeaks>,
    fresh: HashMap<Uuid, bubble_engine::VoicePeaks>,
) {
    for (id, peaks) in fresh {
        let e = acc.entry(id).or_default();
        for (a, b) in e.iter_mut().zip(peaks) {
            *a = a.max(b);
        }
    }
}

#[cfg(test)]
mod tests {
    mod alerts;
    mod clean_up;
    mod collecting;
    mod converting;
    mod leaving;
    mod pasting;
    mod settings;
    mod setup;

    use super::*;
    use crate::autosave::autosave_path;
    use super::session::JobResult;
    use crate::backups::Chosen;

    /// Keeps a helper thread waiting while it is held, as a disk that does not answer (but
    /// never for longer than a test may take). Then it goes on, or panics.
    #[derive(Clone, Default)]
    pub(super) struct Hold(Arc<std::sync::atomic::AtomicU8>);

    const HELD: u8 = 1;
    const BREAKS: u8 = 2;

    impl Hold {
        pub(super) fn held() -> Self {
            Hold(Arc::new(HELD.into()))
        }

        pub(super) fn let_go(&self) {
            self.0.store(0, std::sync::atomic::Ordering::Relaxed);
        }

        pub(super) fn break_it(&self) {
            self.0.store(BREAKS, std::sync::atomic::Ordering::Relaxed);
        }

        pub(super) fn wait(&self) {
            let t = Instant::now();
            while self.0.load(std::sync::atomic::Ordering::Relaxed) == HELD
                && t.elapsed() < Duration::from_secs(60)
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            let end = self.0.load(std::sync::atomic::Ordering::Relaxed);
            assert!(end != BREAKS, "as the test asked");
        }
    }

    static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Keeps what is logged from here on, for [`logged`]: by other tests too.
    pub(super) fn keep_log() {
        crate::log::set_tap(|line| LOGGED.lock().unwrap().push(line.into()));
    }

    /// How many lines with `what` were logged.
    pub(super) fn logged(what: &str) -> usize {
        LOGGED.lock().unwrap().iter().filter(|l| l.contains(what)).count()
    }

    /// A core that keeps its preferences and logs in a throwaway folder, with no audio.
    pub(super) fn core() -> (Core, tempfile::TempDir) {
        static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let home = HOME.get_or_init(|| {
            let d = tempfile::tempdir().unwrap();
            // SAFETY: set once, before any test of this module reads it. The silent
            // test device (8 channels) lets outputs be opened without hardware.
            unsafe {
                std::env::set_var("BUBBLE_HOME", d.path());
                std::env::set_var("BUBBLE_TEST_DEVICE", "8");
            }
            d
        });
        let _ = home;
        let mut core = Core::new(Arc::new(|| {}));
        // The folder is shared: not what another test switched and saved there (B-134).
        core.prefs = Prefs::default();
        (core, tempfile::tempdir().unwrap())
    }

    /// Outputs on the silent test device, opened.
    fn core_with_outputs(places: &[(u16, u16)]) -> (Core, tempfile::TempDir) {
        let (mut core, dir) = core();
        let device = bubble_engine::device::test_device().unwrap().0;
        core.prefs.outputs = places
            .iter()
            .map(|&(first, ch)| crate::prefs::OutputPref {
                device: device.clone(),
                first_channel: first,
                channels: ch,
                alias: String::new(),
            })
            .collect();
        core.open_audio();
        let until = Instant::now() + Duration::from_secs(10);
        while core.lock().routes().len() != places.len() || core.audio_opening() {
            assert!(Instant::now() < until, "the test device did not open");
            core.watch_audio();
            std::thread::sleep(Duration::from_millis(5));
        }
        (core, dir)
    }

    #[test]
    fn a_cart_fired_while_outputs_change_plays_where_its_letter_now_is() {
        // A, B, C on Ch 1-2, 3-4, 5-6; B is removed, so C becomes B, and a new output
        // on a device still being opened is added as C.
        let (mut core, _dir) = core_with_outputs(&[(0, 2), (2, 2), (4, 2)]);
        let mut list = core.prefs.outputs.clone();
        list.remove(1);
        list.push(crate::prefs::OutputPref {
            device: "A device being opened".into(),
            first_channel: 0,
            channels: 2,
            alias: String::new(),
        });
        core.set_outputs(list, &[Some(0), Some(2), None], false, false);
        // Before the new device is open (watch_audio has not run): the new B plays on
        // old C's channels, never old B's; the new C plays nowhere yet.
        let routes = core.lock().routes().to_vec();
        assert_eq!((routes[0].offset, routes[1].offset), (0, 4));
        assert_eq!(routes[2], bubble_control::Route::SILENT);
    }

    /// Calls `watch_audio` until `done`, or fails after ten seconds.
    fn watch_until(core: &mut Core, what: &str, done: impl Fn(&Core) -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done(core) {
            assert!(Instant::now() < until, "{what}");
            core.watch_audio();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn voices_on(core: &Core, engine: usize) -> usize {
        let mut n = 0;
        if let Some(e) = core.lock().engines().get(engine) {
            e.status().for_each_voice(|_| n += 1);
        }
        n
    }

    #[test]
    fn a_stream_moving_to_a_new_default_keeps_a_cart_fired_meanwhile() {
        let (mut core, dir) = core_with_outputs(&[(0, 2)]);
        let wav = dir.path().join("t.wav");
        std::fs::write(&wav, crate::testutil::wav_bytes(480_000, 48_000)).unwrap();
        let cart = core.lock().assign_file(0, 0, 0, &wav).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while core.lock().assets_pending() > 0 {
            core.lock().tick();
            assert!(Instant::now() < until, "the audio never loaded");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The stream starts moving (as to a new Windows default), then a cart is fired
        // on it before the new one is open.
        core.rebuild_moving(&[], &[0], true);
        assert!(core.lock().trigger(cart, bubble_control::TriggerSource::Key, None));
        // The audio thread takes the cart up (without the move being looked at).
        let until = Instant::now() + Duration::from_secs(10);
        while voices_on(&core, 0) != 1 {
            assert!(Instant::now() < until, "the cart never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        watch_until(&mut core, "the move never finished", |c| !c.audio_opening());
        // The new stream takes the output; the old one plays the cart to its end.
        assert_eq!(core.lock().engines().len(), 2);
        assert_eq!(core.lock().routes()[0].engine, 0);
        assert_eq!((voices_on(&core, 0), voices_on(&core, 1)), (0, 1), "the cart was cut");
        // Once it has finished, the old stream closes.
        core.lock().stop_all(false);
        watch_until(&mut core, "the old stream never closed", |c| {
            !c.audio_opening() && c.lock().engines().len() == 1
        });
    }

    #[test]
    fn apply_stops_a_missing_outputs_carts_when_the_stand_in_is_taken() {
        // A on the test device, B on a device that is not there: B plays on the system
        // default as its stand-in.
        let (mut core, _dir) = core();
        let device = bubble_engine::device::test_device().unwrap().0;
        let out = |device: &str| crate::prefs::OutputPref {
            device: device.into(),
            first_channel: 0,
            channels: 2,
            alias: String::new(),
        };
        core.prefs.outputs = vec![out(&device), out("A device that is not there")];
        core.open_audio();
        watch_until(&mut core, "the outputs never opened", |c| {
            !c.audio_opening() && c.lock().routes().len() == 2
        });
        if core.watch.fallback.is_none() {
            // No system default to stand in (a machine with no sound device): nothing
            // plays on one, so there is nothing to stop.
            return;
        }
        assert_eq!(core.watch.rerouted, vec![1]);
        // Moving A to the system default's Ch 1-2 takes the stand-in's channels: B's
        // carts stop rather than play on over A.
        let list = vec![out(""), out("A device that is not there")];
        let effect = core.apply_effect(&list, &[Some(0), Some(1)], core.prefs.rate(), core.prefs.buffer_frames);
        assert_eq!(effect, crate::outputs::ApplyEffect::Stops(vec![0, 1]));
        // On its Ch 3-4 instead, B carries on.
        let mut list = list;
        list[0].first_channel = 2;
        let effect = core.apply_effect(&list, &[Some(0), Some(1)], core.prefs.rate(), core.prefs.buffer_frames);
        assert_eq!(effect, crate::outputs::ApplyEffect::Stops(vec![0]));
    }

    #[test]
    fn outputs_on_the_test_device_play_where_output_a_plays() {
        // B-085: A on a real device, B and C on the test device (no device opened for
        // them): their tiles play on A's stream and channels, nothing is missing or on
        // a stand-in, and only A's device is opened.
        let (mut core, _dir) = core();
        let device = bubble_engine::device::test_device().unwrap().0;
        let out = |device: &str, first: u16| crate::prefs::OutputPref {
            device: device.into(),
            first_channel: first,
            channels: 2,
            alias: String::new(),
        };
        let test = crate::prefs::OutputPref::TEST_DEVICE;
        core.prefs.outputs = vec![out(&device, 2), out(test, 2), out(test, 4)];
        core.open_audio();
        watch_until(&mut core, "the outputs never opened", |c| {
            !c.audio_opening() && c.lock().routes().len() == 3
        });
        assert_eq!(core.audio_keys, vec![device.clone()], "only A's device opens");
        let routes = core.lock().routes().to_vec();
        assert_eq!((routes[0].engine, routes[0].offset, routes[0].channels), (0, 2, 2));
        assert_eq!(routes[1], routes[0]);
        assert_eq!(routes[2], routes[0]);
        assert!(core.watch.rerouted.is_empty() && core.watch.missing.is_empty());
        assert!(core.output_errors.is_empty(), "{:?}", core.output_errors);
        assert_eq!(core.audio_notice(), None);
        // Amber badges on B and C, not on A.
        assert!(!core.is_rerouted("A") && core.is_rerouted("B") && core.is_rerouted("C"));
        let origins = [Some(0), Some(1), Some(2)];
        let (rate, buffer) = (core.prefs.rate(), core.prefs.buffer_frames);
        // B on another of the test device's pairs: nothing heard changes.
        let mut list = core.prefs.outputs.clone();
        list[1].first_channel = 8;
        assert_eq!(
            core.apply_effect(&list, &origins, rate, buffer),
            crate::outputs::ApplyEffect::StopsNothing
        );
        // B onto the real device: only B stops, and it keeps its letter.
        let mut list = core.prefs.outputs.clone();
        list[1].device = device.clone();
        list[1].first_channel = 4;
        assert_eq!(
            core.apply_effect(&list, &origins, rate, buffer),
            crate::outputs::ApplyEffect::Stops(vec![1])
        );
        assert!(crate::outputs::letter_changes(3, &origins).is_empty());
        // A moving takes B and C with it.
        let mut list = core.prefs.outputs.clone();
        list[0].first_channel = 0;
        assert_eq!(
            core.apply_effect(&list, &origins, rate, buffer),
            crate::outputs::ApplyEffect::Stops(vec![0, 1, 2])
        );
    }

    #[test]
    fn a_device_short_of_channels_opens_with_all_it_has() {
        // A on Ch 1-2 and B on Ch 9-10 of an 8-channel device: it opens with its 8
        // channels, A plays, and only B is unavailable.
        let (mut core, _dir) = core();
        let device = bubble_engine::device::test_device().unwrap().0;
        let out = |first: u16| crate::prefs::OutputPref {
            device: device.clone(),
            first_channel: first,
            channels: 2,
            alias: String::new(),
        };
        core.prefs.outputs = vec![out(0), out(8)];
        core.open_audio();
        watch_until(&mut core, "the outputs never opened", |c| {
            !c.audio_opening() && c.lock().routes().len() == 2
        });
        assert_eq!(core.audio[0].channels, 8);
        let routes = core.lock().routes().to_vec();
        assert_eq!((routes[0].engine, routes[0].offset), (0, 0));
        assert!(core.watch.rerouted == vec![1], "{:?}", core.watch.rerouted);
    }

    fn cell_made(core: &Core) -> bool {
        core.lock().project().pages[0].cell(0, 0).is_some()
    }

    #[test]
    fn intents_apply_in_the_order_made_through_the_disk_check() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"not really audio").unwrap();
        // The assign needs the disk, so the clear waits behind it: assign, then clear.
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::ClearCell(0, 0, 0),
        ]);
        assert!(core.is_preparing());
        assert_eq!(core.waiting.len(), 1);
        core.settle(Duration::from_secs(5));
        assert!(!core.is_preparing() && core.waiting.is_empty());
        assert!(!cell_made(&core), "the clear ran before the assign");
    }

    #[test]
    fn files_added_while_unused_files_are_recycled_wait_for_the_move() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"not really audio").unwrap();
        let done = core.cleanup.pretend_moving();
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::ClearCell(0, 0, 0),
        ]);
        // Neither the assign nor the edit after it has gone ahead.
        assert!(!core.is_preparing());
        assert_eq!(core.waiting.len(), 2);
        core.poll_prepared();
        assert_eq!(core.waiting.len(), 2);
        done.send(Ok("moved".into())).unwrap();
        core.poll_unused(false);
        assert!(!core.cleanup.moving());
        core.poll_prepared();
        core.settle(Duration::from_secs(5));
        assert!(!core.is_preparing() && core.waiting.is_empty());
        assert!(!cell_made(&core), "the clear ran before the assign");
    }

    #[test]
    fn a_job_started_while_unused_files_are_recycled_waits_for_the_move() {
        let (mut core, _dir) = core();
        core.cleanup.gate.store(true, std::sync::atomic::Ordering::Release);
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = ran.clone();
        core.start_job("Copying…".into(), move |_| {
            r.store(true, std::sync::atomic::Ordering::Release);
            session::JobResult::Failed("done".into())
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!ran.load(std::sync::atomic::Ordering::Acquire), "the job ran during the move");
        core.cleanup.gate.store(false, std::sync::atomic::Ordering::Release);
        let t = Instant::now();
        while !ran.load(std::sync::atomic::Ordering::Acquire) {
            assert!(t.elapsed() < Duration::from_secs(10), "the job never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn files_are_assigned_once_the_check_is_back() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"not really audio").unwrap();
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
        core.settle(Duration::from_secs(5));
        assert!(cell_made(&core));
    }

    #[test]
    fn playing_intents_never_wait_behind_a_disk_check() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::Trigger(Uuid::new_v4()),
            Intent::StopAll(false),
            Intent::PointerDown(Uuid::new_v4(), MouseButton::Primary),
            Intent::ClearCell(0, 0, 0),
        ]);
        // Only the edit waits.
        assert_eq!(core.waiting.len(), 1);
        core.settle(Duration::from_secs(5));
    }

    #[test]
    fn a_dropped_save_does_not_leave_a_quit_waiting_for_the_next_one() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.follow_save(AfterSave::Quit);
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file]), Intent::Save]);
        assert_eq!(core.waiting.len(), 1);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "a later save would quit");
        assert!(core.prompts.held.is_some(), "the user was not told");
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn work_dropped_from_one_session_leaves_what_follows_a_save_of_the_next() {
        for way in ["edit", "job", "silent folder"] {
            let (mut core, dir) = core();
            let file = dir.path().join("a.wav");
            std::fs::write(&file, b"x").unwrap();
            if way == "silent folder" {
                core.prepare_give_up = Duration::from_millis(20);
                core.prepare_delay = Duration::from_millis(300);
            }
            if way == "job" {
                core.start_job("Working…".into(), |_| {
                    JobResult::Merged(Box::new(Controller::new_project("Added")))
                });
            } else {
                core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
            }
            core.lock()
                .replace_project(Controller::new_project("Other"), None);
            // The close that follows a save of the session open now.
            core.follow_save(AfterSave::Quit);
            finish_opening(&mut core);
            assert!(!core.has_unapplied_work());
            assert!(core.after_save.is_some(), "{way}: Bubble would not close");
        }
    }

    #[test]
    fn a_failure_for_a_session_no_longer_open_waits_for_a_quiet_moment() {
        for way in ["silent folder", "check died", "job"] {
            let (mut core, dir) = core();
            let file = dir.path().join("a.wav");
            std::fs::write(&file, b"x").unwrap();
            if way == "job" {
                core.start_job("Working…".into(), |_| {
                    JobResult::Failed("Could not do it:\nno room".into())
                });
            } else {
                core.prepare_give_up = Duration::from_millis(20);
                core.prepare_delay = Duration::from_millis(300);
                core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
            }
            if way == "check died" {
                core.preparing.as_mut().unwrap().rx = std::sync::mpsc::channel().1;
            }
            core.lock()
                .replace_project(Controller::new_project("Other"), None);
            finish_opening(&mut core);
            assert!(core.prompts.error.is_none(), "{way}: an alert over the tiles");
            let (short, full) = core.prompts.held.clone().expect("said");
            let (s, f) = match way {
                "silent folder" => ("Couldn't reach ", "adding the files was not done."),
                "check died" => ("BubbleWorks could not finish adding the files", "files."),
                _ => ("Could not do it", "Could not do it:\nno room"),
            };
            assert!(short.starts_with(s) && !short.contains('\n'), "{way}: {short}");
            assert!(full.ends_with(f), "{way}: {full}");
        }
    }

    #[test]
    fn nothing_is_said_of_dropped_work_nobody_asked_for() {
        // Being checked, waiting in line, and given up on.
        for way in ["checked", "waiting", "silent folder"] {
            for converted in [false, true] {
                let (mut core, dir) = core();
                let file = dir.path().join("a.wav");
                std::fs::write(&file, b"x").unwrap();
                let work = if converted {
                    Intent::Converted(Vec::new(), now(&core))
                } else {
                    Intent::Retarget(vec![(Uuid::new_v4(), file.clone())], now(&core))
                };
                core.prepare_delay = Duration::from_millis(100);
                if way == "silent folder" {
                    core.prepare_give_up = Duration::from_millis(10);
                }
                let mut intents = vec![work];
                if way == "waiting" {
                    intents.insert(0, Intent::Retarget(Vec::new(), now(&core)));
                }
                core.apply(intents);
                core.lock()
                    .replace_project(Controller::new_project("Other"), None);
                core.settle(Duration::from_secs(5));
                assert!(!core.has_unapplied_work());
                assert!(core.prompts.error.is_none(), "{way}: {:?}", core.prompts.error);
                assert!(core.prompts.held.is_none(), "{way}: {:?}", core.prompts.held);
                assert!(core.want_collect && core.wav_check == Some(false), "{way}");
            }
        }
    }

    #[test]
    fn a_disk_check_that_never_answers_is_given_up_on_and_said() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        let pages = core.lock().project().pages.len();
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::AddPage,
        ]);
        assert!(core.has_unapplied_work());
        core.settle(Duration::from_secs(5));
        // The line moved on: the edit behind it was applied, the user was told.
        assert!(!core.has_unapplied_work());
        assert_eq!(core.lock().project().pages.len(), pages + 1);
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("Couldn't reach"), "said: {said}");
        // The late answer is ignored.
        std::thread::sleep(Duration::from_millis(700));
        core.poll_prepared();
        assert!(!cell_made(&core));
    }

    #[test]
    fn learning_starts_at_once_and_a_key_waits_in_line_only_while_learning() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::LearnDefault(Uuid::new_v4()),
            Intent::CancelLearn,
        ]);
        // Neither waits behind the disk check: a key pressed next is learned, not played.
        assert!(core.waiting.is_empty());
        core.settle(Duration::from_secs(5));
    }

    #[test]
    fn a_key_queued_while_learning_never_triggers_after_learning_is_cancelled() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.prepare_delay = Duration::from_millis(300);
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::LearnDefault(Uuid::new_v4()),
        ]);
        let key = || {
            Intent::Input(bubble_control::InputEvent::Key {
                code: "KeyA".into(),
                modifiers: vec![],
                pressed: true,
                repeat: false,
            })
        };
        core.apply(vec![key()]);
        // Waiting in line behind the disk check, as learning is on.
        assert_eq!(core.waiting.len(), 1);
        core.apply(vec![Intent::CancelLearn]);
        assert!(core.waiting.is_empty(), "the key would trigger later");
        // And one that outlived learning in another way is dropped when its turn comes.
        core.apply(vec![Intent::LearnDefault(Uuid::new_v4()), key()]);
        assert_eq!(core.waiting.len(), 1);
        core.apply(vec![Intent::CancelLearn]);
        core.settle(Duration::from_secs(5));
        assert!(core.lock().runtime().values().all(|r| !matches!(
            r.state,
            bubble_control::CartState::Playing | bubble_control::CartState::Stopping
        )));
    }

    #[test]
    fn save_and_quit_does_not_go_on_when_an_earlier_edit_was_dropped() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        core.follow_save(AfterSave::Quit);
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "the app would quit without the edit");
        assert!(
            core.prompts
                .error
                .as_deref()
                .is_some_and(|e| e.contains("not done"))
        );
        // The same when an edit waiting in line is dropped by a session change.
        let (mut core, dir) = self::core();
        let file = dir.path().join("b.wav");
        std::fs::write(&file, b"x").unwrap();
        core.follow_save(AfterSave::Quit);
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::AddPage,
        ]);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none());
        assert!(core.prompts.held.is_some());
    }

    #[test]
    fn intents_without_disk_work_apply_at_once() {
        let (mut core, _dir) = core();
        let pages = core.lock().project().pages.len();
        core.apply(vec![Intent::AddPage]);
        assert!(!core.is_preparing());
        assert_eq!(core.lock().project().pages.len(), pages + 1);
    }

    #[test]
    fn a_result_for_a_session_that_has_gone_is_dropped() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::AddPage,
        ]);
        assert!(core.is_preparing());
        // Another session takes its place before the check is back.
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        let pages = core.lock().project().pages.len();
        core.settle(Duration::from_secs(5));
        assert!(!core.is_preparing() && core.waiting.is_empty());
        assert!(!cell_made(&core), "files were put into the other session");
        assert_eq!(
            core.lock().project().pages.len(),
            pages,
            "a waiting edit was applied to the other session"
        );
    }

    // ---- a trigger storm while a save and a disk check are in flight ----

    use crate::testutil::{wav_bytes, with_watchdog};
    use bubble_control::{CartState, LogKind};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::channel;
    use std::sync::{Barrier, Mutex as StdMutex};

    fn lock_ctrl(ctrl: &StdMutex<Controller>) -> MutexGuard<'_, Controller> {
        ctrl.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Runs the offline engine for `frames` and lets the controller see what happened.
    fn run_audio(core: &Core, mixer: &mut bubble_engine::Mixer, frames: usize) {
        let mut out = vec![0.0f32; frames * 2];
        mixer.process(&mut out);
        core.lock().tick();
    }

    fn state_of(core: &Core, cart: Uuid) -> CartState {
        core.lock().runtime()[&cart].state
    }

    /// Hot-key threads (three of them) and the interface thread trigger carts all at
    /// once, round after round, while a save and an autosave are stuck on their writer
    /// threads and a disk check (with edits waiting behind it) is in flight. A trigger
    /// must not wait for any of that, none may be lost, and each thread's triggers must
    /// reach the engine in the order they were made.
    #[test]
    fn a_trigger_storm_never_waits_behind_a_save_or_a_disk_check() {
        with_watchdog("trigger storm", Duration::from_secs(60), trigger_storm);
    }

    fn trigger_storm() {
        const HOT: usize = 3;
        let (mut core, dir) = core();
        let wav = dir.path().join("t.wav");
        std::fs::write(&wav, wav_bytes(48_000, 48_000)).unwrap();
        let (handle, mut mixer) =
            bubble_engine::Engine::new(bubble_engine::EngineConfig::new(48_000, 2));
        core.lock().attach_engine(handle);
        core.lock().save_as(&dir.path().join("show.bubble")).unwrap();
        // Eight carts on the first page (4 rows of 6): two for each hot-key thread and two
        // for the interface thread.
        let carts: Vec<Uuid> = (0..8u16)
            .map(|i| core.lock().assign_file(0, i / 6, i % 6, &wav).unwrap())
            .collect();
        let waited = Instant::now();
        while core.lock().assets_pending() > 0 {
            core.lock().tick();
            assert!(waited.elapsed() < Duration::from_secs(20), "the audio never loaded");
            std::thread::sleep(Duration::from_millis(5));
        }
        run_audio(&core, &mut mixer, 64);

        // A save and an autosave in flight, both stuck on their writer threads.
        let (release_save, stall_save) = channel();
        let (release_autosave, stall_autosave) = channel();
        core.writer.submit(WriteJob::StallSaves(stall_save));
        core.writer.submit(WriteJob::Stall(stall_autosave));
        core.apply(vec![Intent::Save]);
        core.lock().set_dirty();
        core.write_autosave();
        // Both stuck jobs are really being held by their threads before any trigger is
        // made (a lane takes its job up a moment after it is submitted). They stay held
        // until released after the trigger rounds, far longer than the rounds last.
        let began_wait = Instant::now();
        while core.writer.slow(Duration::ZERO).is_none() {
            assert!(
                began_wait.elapsed() < Duration::from_secs(10),
                "the writer never took up the stuck jobs"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // A disk check in flight (it answers after five seconds), with edits queued
        // behind it, in an order that shows if they are shuffled.
        core.prepare_delay = Duration::from_millis(5000);
        let pages = core.lock().project().pages.len();
        // Each by the place of a page that is not there before the one ahead of it is done.
        use bubble_project::Control;
        core.apply(vec![
            Intent::AssignFiles(0, 3, 5, vec![wav.clone()]),
            Intent::AddPage,
            Intent::CreateControl(pages, 0, 0, Control::StopPage, None),
            Intent::AddPage,
            Intent::CreateControl(pages + 1, 0, 0, Control::StopAll, None),
        ]);
        assert!(core.is_preparing());
        assert_eq!(core.waiting.len(), 4);

        let ctrl = core.ctrl.clone();
        let barrier = Arc::new(Barrier::new(HOT + 1));
        let quit = Arc::new(AtomicBool::new(false));
        let worst_hot = Arc::new(AtomicU64::new(0));
        let refused = Arc::new(AtomicU64::new(0));
        let hot: Vec<_> = (0..HOT)
            .map(|h| {
                let (ctrl, barrier, quit) = (ctrl.clone(), barrier.clone(), quit.clone());
                let (worst, refused) = (worst_hot.clone(), refused.clone());
                let mine = [carts[2 * h], carts[2 * h + 1]];
                std::thread::spawn(move || {
                    loop {
                        barrier.wait();
                        if quit.load(Ordering::SeqCst) {
                            break;
                        }
                        for id in mine {
                            let t0 = Instant::now();
                            let ok = lock_ctrl(&ctrl).trigger(id, TriggerSource::Key, None);
                            worst.fetch_max(t0.elapsed().as_micros() as u64, Ordering::SeqCst);
                            if !ok {
                                refused.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        barrier.wait();
                    }
                })
            })
            .collect();

        let (mut rounds, mut worst_ui) = (0, Duration::ZERO);
        let began = Instant::now();
        // Only while the disk check is still out (it answers at five seconds, so even a
        // slow machine has seconds to spare after the rounds).
        while began.elapsed() < Duration::from_millis(1200) && rounds < 150 {
            // Everything stopped and quiet before each round.
            core.lock().stop_all(false);
            let mut quiet = false;
            for _ in 0..300 {
                run_audio(&core, &mut mixer, 480);
                if carts.iter().all(|c| state_of(&core, *c) == CartState::Ready) {
                    quiet = true;
                    break;
                }
            }
            assert!(quiet, "the carts never went quiet");
            core.lock().clear_log();

            barrier.wait();
            // The interface thread's own triggers, as intents, while the hot keys fire.
            let t0 = Instant::now();
            core.apply(vec![Intent::Trigger(carts[6]), Intent::Trigger(carts[7])]);
            core.poll_writes();
            worst_ui = worst_ui.max(t0.elapsed());
            barrier.wait();

            // All eight reached the engine, once each, from the right source.
            run_audio(&core, &mut mixer, 480);
            let started: Vec<(Uuid, bool)> = core
                .lock()
                .log()
                .iter()
                .filter_map(|e| match e.kind {
                    LogKind::Started(src) => Some((e.cart?, src == TriggerSource::Key)),
                    _ => None,
                })
                .collect();
            let at = |id: Uuid| started.iter().position(|(c, _)| *c == id);
            assert_eq!(started.len(), 8, "round {rounds}: a trigger was lost or doubled");
            for (i, id) in carts.iter().enumerate() {
                assert!(at(*id).is_some(), "round {rounds}: cart {i} never started");
                assert_eq!(state_of(&core, *id), CartState::Playing, "round {rounds}: cart {i}");
                assert_eq!(
                    started[at(*id).unwrap()].1,
                    i < 6,
                    "round {rounds}: cart {i} started from the wrong source"
                );
            }
            // Each thread's triggers arrived in the order it made them.
            for pair in [(0, 1), (2, 3), (4, 5), (6, 7)] {
                assert!(
                    at(carts[pair.0]) < at(carts[pair.1]),
                    "round {rounds}: triggers out of order {pair:?}"
                );
            }
            rounds += 1;
        }
        quit.store(true, Ordering::SeqCst);
        barrier.wait();
        for t in hot {
            t.join().unwrap();
        }
        assert!(rounds >= 3, "only {rounds} rounds fitted in the disk check's wait");
        assert_eq!(refused.load(Ordering::SeqCst), 0, "a hot-key trigger was refused");
        let worst_hot = Duration::from_micros(worst_hot.load(Ordering::SeqCst));
        // Waiting for the stuck save or the disk check would take seconds (or never end).
        assert!(worst_hot < Duration::from_millis(1500), "a hot-key trigger took {worst_hot:?}");
        assert!(worst_ui < Duration::from_millis(1500), "the interface's triggers took {worst_ui:?}");
        // The disk check is still out, the edits behind it have not run yet, and the
        // writers are still stuck: all of it held for the whole of the rounds.
        assert!(core.is_preparing() && core.waiting.len() == 4);
        assert!(core.writer.slow(Duration::ZERO).is_some(), "the stuck writes had ended");
        assert!(began.elapsed() < Duration::from_millis(4000), "the rounds ran into the disk check's wait");

        // Free the writers; the line moves on in the order made; the save lands.
        drop(release_save);
        drop(release_autosave);
        core.settle(Duration::from_secs(20));
        assert!(!core.has_unapplied_work());
        {
            let c = core.lock();
            let p = c.project();
            assert_eq!(p.pages.len(), pages + 2);
            let made = [pages, pages + 1].map(|n| p.pages[n].cell(0, 0).and_then(|t| t.cart.control));
            assert_eq!(made, [Some(Control::StopPage), Some(Control::StopAll)]);
            assert!(p.pages[0].cell(3, 5).is_some(), "the files were never assigned");
        }
        core.finish_writes();
        core.poll_writes();
        assert!(dir.path().join("show.bubble").exists());
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
    }

    // ---- Save As, end to end ----

    /// A session saved at `root/Old/Show.bubble` with two audio files in `Old/Audio`.
    /// Returns the file and the ids of the two assets.
    fn old_session(core: &Core, root: &Path) -> (PathBuf, [Uuid; 2]) {
        let audio = root.join("Old").join("Audio");
        std::fs::create_dir_all(&audio).unwrap();
        for name in ["a.wav", "b.wav"] {
            std::fs::write(audio.join(name), wav_bytes(4_800, 48_000)).unwrap();
        }
        let old = root.join("Old").join("Show.bubble");
        let mut c = core.lock();
        c.save_as(&old).unwrap();
        c.assign_file(0, 0, 0, &audio.join("a.wav")).unwrap();
        c.assign_file(0, 0, 1, &audio.join("b.wav")).unwrap();
        c.save().unwrap();
        let ids = [c.project().assets[0].id, c.project().assets[1].id];
        (old, ids)
    }

    fn asset_path(p: &Project, id: Uuid) -> String {
        p.asset(id).unwrap().path.clone()
    }

    /// The session as it is, for work on its files that begins now.
    pub(super) fn now(core: &Core) -> Arc<Project> {
        core.lock().project_shared()
    }

    /// Runs a Save As through the real intent path (disk check on a helper thread, then
    /// the write on the writer's thread) and takes the result.
    fn save_as_through_core(core: &mut Core, file: &Path, moves: Vec<(Uuid, PathBuf)>) {
        let of = now(core);
        core.apply(vec![Intent::SaveAsWith(file.to_path_buf(), moves, of)]);
        core.settle(Duration::from_secs(20));
        assert!(!core.has_unapplied_work());
        core.finish_writes();
        core.poll_writes();
    }

    #[test]
    fn save_as_writes_the_new_file_with_paths_for_its_folder_and_leaves_the_old_one_alone() {
        with_watchdog("save as", Duration::from_secs(60), || {
            let (mut core, dir) = core();
            let (old, [a, b]) = old_session(&core, dir.path());
            let old_bytes = std::fs::read(&old).unwrap();
            // The new session's folder holds a copy of the first file (as the Save As
            // panel's copy job leaves it); the second stays where it was.
            let new_dir = dir.path().join("New");
            std::fs::create_dir_all(new_dir.join("Audio")).unwrap();
            let moved = new_dir.join("Audio").join("a.wav");
            std::fs::copy(dir.path().join("Old/Audio/a.wav"), &moved).unwrap();
            let new = new_dir.join("Show2.bubble");
            core.follow_save(AfterSave::Quit);

            save_as_through_core(&mut core, &new, vec![(a, moved.clone())]);

            // The new file is there, named after itself, and holds paths that work from
            // its own folder: the moved file beside it, the other one by a path back.
            let saved = bubble_project::io::load(&new).unwrap();
            assert_eq!(saved.name, "Show2");
            assert_eq!(asset_path(&saved, a), "Audio/a.wav");
            assert_eq!(asset_path(&saved, b), "../Old/Audio/b.wav");
            for id in [a, b] {
                assert!(new_dir.join(asset_path(&saved, id)).is_file(), "does not resolve");
            }
            assert_eq!(saved.pages[0].cells.len(), 2);
            // The old file is byte for byte what it was.
            assert_eq!(std::fs::read(&old).unwrap(), old_bytes);
            // The session itself moved over, and counts as saved; what followed the save
            // (quit) went ahead.
            let c = core.lock();
            assert_eq!(c.path(), Some(new.as_path()));
            assert_eq!(c.project().name, "Show2");
            assert!(!c.is_dirty());
            drop(c);
            assert!(core.quit_after_save);
            assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        });
    }

    #[test]
    fn a_save_as_that_cannot_be_written_leaves_the_old_file_and_an_unsaved_session() {
        with_watchdog("save as, write fails", Duration::from_secs(60), || {
            let (mut core, dir) = core();
            let (old, _) = old_session(&core, dir.path());
            let old_bytes = std::fs::read(&old).unwrap();
            // A file where the new session's folder would have to be.
            let blocker = dir.path().join("not-a-folder");
            std::fs::write(&blocker, "").unwrap();
            core.follow_save(AfterSave::Quit);

            save_as_through_core(&mut core, &blocker.join("Show3.bubble"), vec![]);

            // The user is told, nothing goes on to quit, the session is unsaved (the
            // work is not thrown away), and the old file is untouched.
            assert!(core.prompts.error.is_some(), "the failure was not reported");
            assert!(core.after_save.is_none() && !core.quit_after_save);
            assert!(core.lock().is_dirty(), "a session that was not written counts as saved");
            assert_eq!(std::fs::read(&old).unwrap(), old_bytes);
            assert!(!blocker.join("Show3.bubble").exists());
        });
    }

    #[test]
    fn a_save_as_whose_moved_file_is_missing_changes_nothing() {
        with_watchdog("save as, file missing", Duration::from_secs(60), || {
            let (mut core, dir) = core();
            let (old, [a, _]) = old_session(&core, dir.path());
            let old_bytes = std::fs::read(&old).unwrap();
            let new = dir.path().join("New").join("Show4.bubble");
            core.follow_save(AfterSave::Quit);

            // The copy the plan counts on was never made.
            let missing = dir.path().join("New/Audio/gone.wav");
            save_as_through_core(&mut core, &new, vec![(a, missing)]);

            assert!(core.prompts.error.is_some(), "the failure was not reported");
            assert!(core.after_save.is_none() && !core.quit_after_save);
            let c = core.lock();
            assert_eq!(c.path(), Some(old.as_path()), "the session moved to a file never written");
            assert!(!c.is_dirty());
            drop(c);
            assert!(!new.exists());
            assert_eq!(std::fs::read(&old).unwrap(), old_bytes);
        });
    }

    #[test]
    fn an_edit_made_while_save_as_prepares_stays_unsaved_in_the_new_session() {
        // The window between planning the copy and taking it over is small but real (a
        // MIDI learn, say): the file then lacks that edit, and the session must say so.
        let (core, dir) = core();
        let (_, _) = old_session(&core, dir.path());
        let new = dir.path().join("New").join("Show5.bubble");
        let mut c = core.lock();
        let cart = c.project().pages[0].cell(0, 0).unwrap().cart.id;
        let done = c.save_as_plan(&new).unwrap().encode(&[]).unwrap();
        c.edit_cart(cart, |x| x.gain_db = -3.0);
        let bytes = c.finish_save_as_encoded(done);

        assert_eq!(c.path(), Some(new.as_path()));
        assert!(c.is_dirty(), "an edit the file does not hold counts as saved");
        assert_eq!(c.project().cart(cart).unwrap().gain_db, -3.0);
        let written = bubble_project::io::from_json_str(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_ne!(written.cart(cart).unwrap().gain_db, -3.0, "the file holds the late edit");
        // And its paths are those of the new folder.
        assert_eq!(written.assets[0].path, "../Old/Audio/a.wav");
        assert_eq!(c.project().assets[0].path, "../Old/Audio/a.wav");
    }

    // ---- autosave and recovery (T-008) ----

    /// Polls the writer's results until `done` holds, at most ten seconds.
    fn poll_until(core: &mut Core, what: &str, mut done: impl FnMut(&mut Core) -> bool) {
        let t = Instant::now();
        loop {
            core.poll_writes();
            if done(core) {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "never happened: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Everything handed to the writer so far is on the disk, and its results are taken.
    fn write_out(core: &mut Core) {
        core.finish_writes();
        core.poll_writes();
    }

    /// Runs the autosave timer as if the edits had been quiet for `AUTOSAVE_QUIET`.
    fn autosave_once_quiet(core: &mut Core) {
        core.autosave();
        core.autosave.changed = Instant::now()
            .checked_sub(AUTOSAVE_QUIET + Duration::from_secs(1))
            .expect("the clock has run for less than a few seconds");
        core.autosave();
    }

    /// A titled session saved at `<dir>/show.bubble`, then edited (unsaved changes).
    fn edited_session(core: &Core, dir: &Path) -> PathBuf {
        let file = dir.join("show.bubble");
        core.lock().save_as(&file).unwrap();
        core.lock().set_dirty();
        file
    }

    /// Gives the core a session number of its own, so no other test's core can share
    /// its untitled file whatever the real numbering does.
    fn own_session_id(core: &mut Core) {
        core.session_id = Uuid::new_v4().as_u128() as u64;
    }

    fn untitled_file(core: &Core) -> PathBuf {
        recovery_dir()
            .unwrap()
            .join(format!("Untitled-{}.bubble", core.session_id))
    }

    /// Removes a file when dropped, so a failing test leaves nothing in the shared
    /// recovery folder for the others to find.
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn set_age(file: &Path, when: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[test]
    fn an_edit_is_autosaved_beside_the_session_once_it_has_settled() {
        with_watchdog("autosave timer", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = edited_session(&core, dir.path());
            let saved_bytes = std::fs::read(&file).unwrap();
            let auto = autosave_path(&file);

            // Just edited: it is waited on, not written yet.
            core.autosave();
            write_out(&mut core);
            assert!(!auto.exists(), "autosaved before the edit had settled");

            // Settled: written next to the session, and the session itself is untouched.
            core.autosave.changed = Instant::now()
                .checked_sub(AUTOSAVE_QUIET + Duration::from_secs(1))
                .unwrap();
            core.autosave();
            write_out(&mut core);
            assert!(auto.is_file(), "the settled edit was not autosaved");
            assert!(bubble_project::io::load(&auto).is_ok(), "the autosave does not load");
            assert_eq!(std::fs::read(&file).unwrap(), saved_bytes);
            assert!(core.autosave_problem.is_none());
            assert!(!core.autosave_flight.is_writing());
            assert!(core.lock().is_dirty(), "an autosave is not a save");

            // Nothing new since: not written again.
            std::fs::remove_file(&auto).unwrap();
            core.autosave.changed = Instant::now()
                .checked_sub(AUTOSAVE_QUIET + Duration::from_secs(1))
                .unwrap();
            core.autosave();
            write_out(&mut core);
            assert!(!auto.exists(), "the same edits were autosaved twice");
        });
    }

    #[test]
    fn a_long_run_of_edits_is_still_autosaved_every_so_often() {
        with_watchdog("autosave in a long run", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = edited_session(&core, dir.path());
            core.autosave();
            // Edits keep coming (never quiet), but the first of them is old now.
            core.autosave.waiting = Some(
                Instant::now()
                    .checked_sub(AUTOSAVE_EVERY + Duration::from_secs(1))
                    .unwrap(),
            );
            core.autosave.changed = Instant::now();
            core.autosave();
            write_out(&mut core);
            assert!(autosave_path(&file).is_file());
        });
    }

    #[test]
    fn nothing_is_autosaved_when_there_is_nothing_unsaved() {
        with_watchdog("autosave of a clean session", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = dir.path().join("show.bubble");
            core.lock().save_as(&file).unwrap();
            assert!(!core.lock().is_dirty());
            core.write_autosave();
            autosave_once_quiet(&mut core);
            write_out(&mut core);
            assert!(!autosave_path(&file).exists());
            assert!(core.autosave_problem.is_none());
        });
    }

    #[test]
    fn a_failed_autosave_is_reported_and_the_session_stays_unsaved_until_the_next_edit_retries() {
        with_watchdog("failed autosave", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let sub = dir.path().join("sub");
            let file = sub.join("show.bubble");
            core.lock().save_as(&file).unwrap();
            core.lock().set_dirty();
            // The folder is gone and a file stands where it was: nothing can be written.
            std::fs::remove_dir_all(&sub).unwrap();
            std::fs::write(&sub, b"in the way").unwrap();

            autosave_once_quiet(&mut core);
            poll_until(&mut core, "the failure to be reported", |c| {
                c.autosave_problem.is_some()
            });
            let problem = core.autosave_problem.clone().unwrap();
            assert!(problem.starts_with("Autosave failed"), "{problem}");
            assert!(
                !core.autosave_flight.is_writing(),
                "a failed autosave is still counted as being written (none would follow)"
            );
            assert!(core.lock().is_dirty(), "the unsaved edits count as saved");

            // The disk is fine again; the next edit tries again, and success clears it.
            std::fs::remove_file(&sub).unwrap();
            std::fs::create_dir_all(&sub).unwrap();
            core.lock().set_dirty();
            autosave_once_quiet(&mut core);
            poll_until(&mut core, "the retry to succeed", |c| {
                c.autosave_problem.is_none() && !c.autosave_flight.is_writing()
            });
            assert!(autosave_path(&file).is_file());
        });
    }

    #[test]
    fn a_failed_autosave_is_tried_again_without_waiting_for_another_edit() {
        // Scenario: the disk is full or a cloud folder is offline when the autosave of
        // the last edit is made; the disk then recovers and the user makes no more
        // edits. The timer must ask again on its own, after a wait (a failure re-arms
        // it), so the work is protected as soon as the disk is back.
        with_watchdog("failed autosave retry", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let sub = dir.path().join("sub");
            let file = sub.join("show.bubble");
            core.lock().save_as(&file).unwrap();
            core.lock().set_dirty();
            std::fs::remove_dir_all(&sub).unwrap();
            std::fs::write(&sub, b"in the way").unwrap();
            autosave_once_quiet(&mut core);
            poll_until(&mut core, "the failure", |c| c.autosave_problem.is_some());

            std::fs::remove_file(&sub).unwrap();
            std::fs::create_dir_all(&sub).unwrap();
            // No new edit. Time passes (the timer is run well past its intervals).
            core.autosave.changed = Instant::now()
                .checked_sub(AUTOSAVE_EVERY * 2)
                .unwrap();
            core.autosave();
            write_out(&mut core);
            assert!(
                autosave_path(&file).is_file(),
                "the failed autosave was never retried"
            );
        });
    }

    #[test]
    fn a_start_up_offers_any_autosave_that_is_left_behind() {
        with_watchdog("recovery of a titled session", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = dir.path().join("show.bubble");
            core.lock().save_as(&file).unwrap();
            let auto = autosave_path(&file);
            let own = |core: &Core| -> Vec<(PathBuf, Option<PathBuf>)> {
                core.prompts
                    .recover
                    .iter()
                    .filter(|(_, session)| session.is_some())
                    .cloned()
                    .collect()
            };
            let now = std::time::SystemTime::now();
            let hour = Duration::from_secs(3600);

            // Nothing left behind: nothing offered.
            core.find_recoverable();
            assert!(own(&core).is_empty());

            // One older than the session file is offered too: a Save removes the
            // autosaves it replaces, so one left over holds edits the file lacks (those
            // made while a slow Save was under way; see the test of that name).
            std::fs::copy(&file, &auto).unwrap();
            set_age(&auto, now - hour);
            set_age(&file, now);
            core.find_recoverable();
            assert_eq!(own(&core), vec![(auto.clone(), Some(file.clone()))]);

            // One newer than the session is the work lost to a crash.
            set_age(&auto, now + hour);
            core.find_recoverable();
            assert_eq!(own(&core), vec![(auto.clone(), Some(file.clone()))]);

            // And when the session file itself is gone, the autosave is all there is.
            std::fs::remove_file(&file).unwrap();
            set_age(&auto, now);
            core.find_recoverable();
            assert_eq!(own(&core), vec![(auto.clone(), Some(file.clone()))]);
        });
    }

    #[test]
    fn an_untitled_session_is_autosaved_to_the_recovered_folder_and_offered_at_the_next_start() {
        with_watchdog("untitled autosave", Duration::from_secs(30), || {
            let (mut crashed, dir) = core();
            own_session_id(&mut crashed);
            let kept = untitled_file(&crashed);
            let _clean = Cleanup(kept.clone());
            assert!(crashed.lock().path().is_none());
            crashed.lock().set_dirty();
            autosave_once_quiet(&mut crashed);
            write_out(&mut crashed);
            assert!(kept.is_file(), "no autosave in the recovered folder");
            assert!(kept.starts_with(recovery_dir().unwrap()));
            assert!(bubble_project::io::load(&kept).is_ok());
            assert!(crashed.autosave_problem.is_none());

            // Bubble starts again (a new core, as after a crash): the file is offered,
            // with no session it belongs to.
            let (mut next, _dir) = core();
            own_session_id(&mut next);
            next.find_recoverable();
            assert!(
                next.prompts.recover.contains(&(kept.clone(), None)),
                "{:?}",
                next.prompts.recover
            );

            // Saving the session for the first time is what makes the leftover go.
            let saved = dir.path().join("Named").join("Show.bubble");
            save_as_through_core(&mut crashed, &saved, vec![]);
            write_out(&mut crashed);
            assert!(saved.is_file(), "{:?}", crashed.prompts.error);
            assert!(!kept.exists(), "the untitled autosave outlived the first save");
        });
    }

    #[test]
    fn a_save_removes_the_autosave_it_replaces() {
        with_watchdog("save removes autosave", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = edited_session(&core, dir.path());
            let auto = autosave_path(&file);
            autosave_once_quiet(&mut core);
            write_out(&mut core);
            assert!(auto.is_file());

            core.apply(vec![Intent::Save]);
            poll_until(&mut core, "the save", |c| c.saved_at.is_some());
            write_out(&mut core);
            assert!(!auto.exists(), "the autosave outlived the save that replaced it");
            assert!(!core.lock().is_dirty());
            assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
            // Nothing is offered at the next start.
            core.find_recoverable();
            assert!(core.prompts.recover.iter().all(|(_, s)| s.is_none()));
        });
    }

    #[test]
    fn an_autosave_that_lands_after_a_later_save_does_not_outlive_it() {
        with_watchdog("late autosave", Duration::from_secs(30), || {
            let (mut core, dir) = core();
            let file = edited_session(&core, dir.path());
            let auto = autosave_path(&file);
            // The autosave is asked for first but is held up on a slow disk; the save
            // is asked for after it and finishes first.
            let (release, stall) = channel();
            core.writer.submit(WriteJob::Stall(stall));
            core.write_autosave();
            core.apply(vec![Intent::Save]);
            poll_until(&mut core, "the save", |c| c.saved_at.is_some());
            assert!(!auto.exists(), "the held-up autosave was written early");

            release.send(()).unwrap();
            write_out(&mut core);
            assert!(
                !auto.exists(),
                "an autosave written after the save, of older edits, was left newer than it"
            );
            core.find_recoverable();
            assert!(core.prompts.recover.iter().all(|(_, s)| s.is_none()));
        });
    }

    /// A save is slow; edits are made and autosaved while it is under way, and only
    /// then does it finish. Returns the core, the session file and its autosave.
    fn save_finishing_after_a_later_autosave() -> (Core, tempfile::TempDir, PathBuf, PathBuf) {
        let (mut core, dir) = core();
        let file = edited_session(&core, dir.path());
        let auto = autosave_path(&file);
        let (release, stall) = channel();
        core.writer.submit(WriteJob::StallSaves(stall));
        core.apply(vec![Intent::Save]);
        // An edit made once the save began, and its autosave.
        core.lock().set_dirty();
        core.write_autosave();
        poll_until(&mut core, "the autosave", |_| auto.is_file());
        // The clock of the file system must have moved on before the save lands, or
        // "newer" cannot be told.
        let written = std::fs::metadata(&auto).unwrap().modified().unwrap();
        poll_until(&mut core, "the clock to move on", |_| {
            std::time::SystemTime::now() > written + Duration::from_millis(50)
        });
        release.send(()).unwrap();
        poll_until(&mut core, "the save", |c| c.saved_at.is_some());
        write_out(&mut core);
        (core, dir, file, auto)
    }

    #[test]
    fn an_autosave_of_edits_made_during_a_save_is_kept() {
        with_watchdog("autosave during save", Duration::from_secs(30), || {
            let (core, _dir, file, auto) = save_finishing_after_a_later_autosave();
            assert!(file.is_file());
            assert!(auto.is_file(), "the save removed an autosave of edits it does not hold");
            assert!(core.lock().is_dirty(), "the late edit counts as saved");
        });
    }

    #[test]
    fn an_autosave_of_edits_made_during_a_save_is_offered_after_a_crash() {
        // Scenario: Save starts on a slow disk; the user keeps editing and the autosave
        // of those edits is written; the save then finishes (so the session file is
        // newer than the autosave) and the autosave is rightly kept. Bubble then
        // crashes. `find_recoverable` offers an autosave only when it is newer than the
        // session file, so those edits are not offered and are lost.
        with_watchdog("recovery after save", Duration::from_secs(30), || {
            let (mut core, _dir, file, auto) = save_finishing_after_a_later_autosave();
            assert!(auto.is_file());
            core.find_recoverable();
            assert!(
                core.prompts.recover.contains(&(auto.clone(), Some(file.clone()))),
                "{:?}",
                core.prompts.recover
            );
        });
    }

    // ----- New Session and Restore from Backup go through the disk-check line -----

    /// How long a call may take and still count as not waiting for the (slow) disk.
    const AT_ONCE: Duration = Duration::from_millis(200);

    fn page_count(core: &Core) -> usize {
        core.lock().project().pages.len()
    }

    #[test]
    fn a_new_session_is_made_on_the_helper_thread_and_triggers_do_not_wait() {
        let (mut core, dir) = core();
        core.prepare_delay = Duration::from_millis(2000);
        let before = core.lock().project().id;
        let t = Instant::now();
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Show 1".into(),
            false,
            AfterCreate::Empty,
        )]);
        assert!(t.elapsed() < AT_ONCE, "starting it waited for the disk");
        assert!(core.is_preparing());
        // The old session is still the open one.
        assert_eq!(core.lock().project().id, before);
        // Playing and stopping go ahead at once while it is busy.
        let t = Instant::now();
        core.apply(vec![Intent::Trigger(Uuid::new_v4()), Intent::StopAll(false)]);
        assert!(t.elapsed() < AT_ONCE, "a trigger waited for the new session");
        assert!(core.waiting.is_empty());
        // The busy line shows once it has taken long enough.
        std::thread::sleep(PREPARE_SHOWN_AFTER + Duration::from_millis(50));
        assert_eq!(core.preparing_label(), Some("Creating the session…"));
        core.settle(Duration::from_secs(5));
        assert!(!core.has_unapplied_work());
        let file = dir.path().join("Show 1").join("Show 1.bubble");
        assert!(file.is_file(), "the session file was not written");
        assert!(dir.path().join("Show 1").join("Audio").is_dir());
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        let c = core.lock();
        assert_eq!(c.path(), Some(file.as_path()));
        assert_eq!(c.project().name, "Show 1");
        assert!(!c.is_dirty());
        assert_ne!(c.project().id, before);
    }

    #[test]
    fn a_new_session_can_be_set_to_convert_audio_to_wav() {
        let (mut core, dir) = core();
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Wav Show".into(),
            true,
            AfterCreate::Empty,
        )]);
        core.settle(Duration::from_secs(5));
        assert!(core.lock().project().settings.convert_to_wav);
        let saved =
            bubble_project::io::load(&dir.path().join("Wav Show").join("Wav Show.bubble")).unwrap();
        assert!(saved.settings.convert_to_wav, "the file does not hold the choice");
    }

    #[test]
    fn a_new_session_that_cannot_be_made_says_why_and_leaves_the_open_one() {
        let (mut core, dir) = core();
        // A folder that is not empty is refused.
        std::fs::create_dir_all(dir.path().join("Taken")).unwrap();
        std::fs::write(dir.path().join("Taken").join("x.txt"), b"x").unwrap();
        let before = core.lock().project().id;
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Taken".into(),
            false,
            AfterCreate::Empty,
        )]);
        core.settle(Duration::from_secs(5));
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("create the session") && said.contains("Taken"), "said: {said}");
        assert_eq!(core.lock().project().id, before);
        // The New Session dialog is back, name and location kept, with the reason.
        let ns = core.prompts.new_session.as_ref().expect("the dialog was not put back");
        assert_eq!(ns.name, "Taken");
        assert_eq!(ns.location, dir.path());
        assert!(ns.error.as_deref().is_some_and(|e| e.contains("already exists")));
    }

    #[test]
    fn a_file_bubble_cannot_play_is_not_copied_into_the_session_and_says_why() {
        let (mut core, dir) = core();
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Show".into(),
            false,
            AfterCreate::Empty,
        )]);
        core.settle(Duration::from_secs(5));
        let src = tempfile::tempdir().unwrap();
        let good = src.path().join("Stereo.wav");
        let bad = src.path().join("Eight.wav");
        std::fs::write(&good, crate::testutil::wav_bytes_channels(4800, 48_000, 2)).unwrap();
        std::fs::write(&bad, crate::testutil::wav_bytes_channels(4800, 48_000, 8)).unwrap();
        core.assign_into_session(0, 0, 0, vec![bad, good]);
        let until = Instant::now() + Duration::from_secs(10);
        while core.job.is_some() {
            assert!(Instant::now() < until, "the copy never finished");
            let mut intents = Vec::new();
            core.poll_job(&mut intents);
            core.apply(intents);
            std::thread::sleep(Duration::from_millis(5));
        }
        core.settle(Duration::from_secs(5));
        let audio = dir.path().join("Show").join(bubble_project::session::AUDIO_DIR);
        let names: Vec<String> = std::fs::read_dir(&audio)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["Stereo.wav".to_string()], "only the stereo file is copied");
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("not added") && said.contains("Eight.wav"), "said: {said}");
    }

    #[test]
    fn an_edit_made_before_a_new_session_opens_is_kept_and_asked_about() {
        let (mut core, dir) = core();
        core.prepare_delay = Duration::from_millis(200);
        let fresh = Controller::new_project("x").pages.len();
        core.apply(vec![
            Intent::CreateSession(
                dir.path().to_path_buf(),
                "Ordered".into(),
                false,
                AfterCreate::Empty,
            ),
            Intent::AddPage,
        ]);
        // The edit waits behind it, made for the session that is being left.
        assert_eq!(core.waiting.len(), 1);
        core.settle(Duration::from_secs(5));
        assert_eq!(core.lock().project().name, "Untitled");
        assert_eq!(page_count(&core), fresh + 1, "the edit was lost");
        assert!(core.prompts.error.is_none() && core.prompts.held.is_none());
        assert!(core.ask_again.is_some(), "nothing would be asked");
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn a_new_session_made_after_the_session_changed_is_not_opened() {
        let (mut core, dir) = core();
        core.prepare_delay = Duration::from_millis(200);
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Late".into(),
            false,
            AfterCreate::Empty,
        )]);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert_eq!(core.lock().project().name, "Other", "the stale result was applied");
        assert!(core.lock().path().is_none());
        assert!(
            core.prompts
                .held
                .as_ref()
                .is_some_and(|(_, e)| e.contains("session changed"))
        );
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn save_and_quit_does_not_go_on_when_a_new_session_was_given_up_on() {
        let (mut core, dir) = core();
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        core.follow_save(AfterSave::Quit);
        core.apply(vec![Intent::CreateSession(
            dir.path().to_path_buf(),
            "Stuck".into(),
            false,
            AfterCreate::Empty,
        )]);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "the app would quit");
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("Couldn't reach"), "said: {said}");
        assert!(!core.has_unapplied_work());
    }

    /// As `session_with_a_backup`, with a full list of real backups in the session's own
    /// folder, oldest first: 30, all of today, each with a different session name.
    fn session_with_backups(core: &mut Core, dir: &Path) -> Vec<PathBuf> {
        let mut project = Controller::new_project("Show");
        let folder = crate::backups::folder(project.id).unwrap();
        let mut files = Vec::new();
        for i in 0..30 {
            files.push(add_backup(&folder, &project, i));
        }
        let at = dir.join("show.bubble");
        bubble_project::io::save(&mut project, &at).unwrap();
        core.lock().replace_project(project, Some(at));
        core.backup_versions = crate::backups::versions(&folder);
        assert_eq!(core.backup_versions.len(), 30);
        files
    }

    /// A backup made `minute` minutes into today, named "Version <minute>".
    fn add_backup(folder: &Path, project: &Project, minute: i8) -> PathBuf {
        let mut p = project.clone();
        p.name = format!("Version {minute}");
        let bytes = bubble_project::io::to_json_string(&p).into_bytes();
        let time = jiff::Zoned::now().date().at(0, minute, 0, 0);
        crate::backups::keep(folder, &bytes, time).unwrap();
        folder.join(format!("{}.bubble", time.strftime("%Y-%m-%d %H-%M-%S")))
    }

    /// The file behind the backup item with this label in the menus as they are now.
    fn backup_item(core: &Core, label: &str) -> PathBuf {
        use crate::menu::{Cmd, Item, MenuState, build};
        let st = MenuState {
            edit_mode: true,
            selected: None,
            paste_target: None,
        };
        let menu = build(core, &core.snapshot(), &st);
        menu.tops[0]
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Sub { items, .. } => Some(items),
                _ => None,
            })
            .flatten()
            .find_map(|i| match i {
                Item::Action {
                    label: l,
                    cmd: Cmd::RestoreBackup(f),
                    ..
                } if l == label => Some(f.clone()),
                _ => None,
            })
            .expect("the backup's item")
    }

    #[test]
    fn an_open_recent_item_opens_the_session_it_names() {
        use crate::menu::{Cmd, Item, MenuState, build, t};
        let (mut core, _dir) = core();
        let files = ["/s/a.bubble", "/s/b.bubble"].map(PathBuf::from);
        core.prefs.recent_projects = files.to_vec();
        let st = MenuState {
            edit_mode: false,
            selected: None,
            paste_target: None,
        };
        let menu = build(&core, &core.snapshot(), &st);
        let recent = menu.tops[0].items.iter().find_map(|i| match i {
            Item::Sub { label, items } if *label == t("Open Recent") => Some(items),
            _ => None,
        });
        let recent = recent.expect("Open Recent");
        assert_eq!(recent.len(), 2);
        for (item, file) in recent.iter().zip(&files) {
            let Item::Action { label, cmd, .. } = item else {
                panic!("not an item");
            };
            assert_eq!(*label, file.display().to_string());
            assert_eq!(*cmd, Cmd::OpenRecent(file.clone()));
        }
    }

    #[test]
    fn a_backup_added_and_the_oldest_removed_since_the_menu_was_made_change_nothing() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        let clicked = backup_item(&core, "00:20 today");
        assert_eq!(clicked, files[20]);
        // Before the click: a new version, the oldest gone, and the list read again.
        let folder = files[0].parent().unwrap().to_path_buf();
        let project = core.lock().project_shared();
        add_backup(&folder, &project, 30);
        core.backup_versions = crate::backups::versions(&folder);
        assert!(!files[0].exists());
        assert_ne!(core.backup_versions[9].0, clicked, "the rows did not move");

        let mut intents = Vec::new();
        let snap = core.snapshot();
        core.request_restore(clicked, &snap, &mut intents);
        assert!(intents.is_empty(), "restored without asking");
        let Some(PendingAction::Restore(chosen)) = core.prompts.confirm_change.take() else {
            panic!("no question");
        };
        let today = jiff::Zoned::now().date();
        assert_eq!(
            chosen.question("Show", today),
            "Replace \u{201c}Show\u{201d} with the backup from 00:20 today?"
        );
        core.perform(PendingAction::Restore(chosen), &mut intents);
        core.apply(intents);
        core.settle(Duration::from_secs(5));
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        assert_eq!(core.lock().project().name, "Version 20");
    }

    #[test]
    fn a_backup_gone_at_the_click_is_said_and_no_other_is_offered() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        let clicked = backup_item(&core, "00:00 today");
        let project = core.lock().project_shared();
        add_backup(files[0].parent().unwrap(), &project, 30);
        assert!(!clicked.exists());
        let mut intents = Vec::new();
        let snap = core.snapshot();
        core.request_restore(clicked, &snap, &mut intents);
        assert!(intents.is_empty());
        assert!(core.prompts.confirm_change.is_none() && core.prompts.confirm_discard.is_none());
        assert_eq!(
            core.prompts.error.as_deref(),
            Some(
                "Could not restore the backup from 00:00 today:\nIt is no longer there.\n\n\
                 Your session was not changed."
            )
        );
        assert_eq!(core.lock().project().name, "Show");
    }

    #[test]
    fn a_backup_gone_at_the_answer_is_said_and_changes_nothing() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        let mut intents = Vec::new();
        let snap = core.snapshot();
        core.request_restore(files[5].clone(), &snap, &mut intents);
        let action = core.prompts.confirm_change.take().expect("the question");
        // By hand: Bubble itself keeps it while the question is up.
        std::fs::remove_file(&files[5]).unwrap();
        core.perform(action, &mut intents);
        core.apply(intents);
        core.settle(Duration::from_secs(5));
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("from 00:05 today:\nIt is no longer there."), "said: {said}");
        assert_eq!(core.lock().project().name, "Show");
        assert!(!core.lock().is_dirty());
    }

    #[test]
    fn the_oldest_backup_survives_the_save_made_before_restoring_it() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        core.apply(vec![Intent::AddPage]);
        let mut intents = Vec::new();
        let snap = core.snapshot();
        assert!(snap.dirty);
        core.request_restore(files[0].clone(), &snap, &mut intents);
        let action = core.prompts.confirm_discard.take().expect("the save question");
        // Answered with Save: the save keeps a version of its own, then the restore goes on.
        core.follow_save(AfterSave::Perform(action));
        core.apply(vec![Intent::Save]);
        let until = Instant::now() + Duration::from_secs(10);
        while core.lock().project().name != "Version 0" && Instant::now() < until {
            core.poll_writes();
            core.settle(Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        assert_eq!(core.lock().project().name, "Version 0");
        // The changes are in the saved file.
        let saved = bubble_project::io::load(&dir.path().join("show.bubble")).unwrap();
        assert_eq!(saved.pages.len(), snap.project.pages.len());
    }

    #[test]
    fn a_question_keeps_its_action_and_a_file_opened_meanwhile_is_asked_about_after() {
        for dirty in [false, true] {
            let (mut core, dir) = core();
            let files = session_with_backups(&mut core, dir.path());
            if dirty {
                core.apply(vec![Intent::AddPage]);
            }
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.request_restore(files[5].clone(), &snap, &mut intents);
            // Behind the question: two files from Explorer, and every menu choice.
            let (a, b) = (dir.path().join("a.bubble"), dir.path().join("b.bubble"));
            core.open_any(a, &snap, &mut intents);
            core.open_any(b.clone(), &snap, &mut intents);
            core.request(PendingAction::New, &snap, &mut intents);
            core.request(PendingAction::Close, &snap, &mut intents);
            core.request(PendingAction::Browse, &snap, &mut intents);
            core.request_restore(files[6].clone(), &snap, &mut intents);
            core.raise_later(true, &snap, &mut intents);
            assert!(intents.is_empty());
            let p = &mut core.prompts;
            assert_eq!(p.confirm_discard.is_some(), dirty);
            assert_eq!(p.confirm_change.is_some(), !dirty);
            let asked = p.confirm_discard.take().or(p.confirm_change.take());
            let Some(PendingAction::Restore(c)) = asked else {
                panic!("the question's action was replaced");
            };
            assert_eq!(c.file(), files[5]);
            // Cancelled: now the last file, with a question of its own.
            core.raise_later(true, &snap, &mut intents);
            assert!(intents.is_empty(), "opened without asking");
            let p = &mut core.prompts;
            let asked = p.confirm_discard.take().or(p.confirm_change.take());
            assert!(matches!(asked, Some(PendingAction::Open(f)) if f == b));
            // Once only.
            core.raise_later(true, &snap, &mut intents);
            assert!(core.prompts.confirm_discard.is_none() && core.prompts.confirm_change.is_none());
        }
    }

    #[test]
    fn a_file_opened_while_a_restore_is_agreed_waits_for_it_and_its_save() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        core.apply(vec![Intent::AddPage]);
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request_restore(files[5].clone(), &snap, &mut intents);
        let action = core.prompts.confirm_discard.take().expect("the save question");
        core.follow_save(AfterSave::Perform(action));
        core.apply(vec![Intent::Save]);
        // The save is not done yet: no question about the session that is being left. A
        // menu choice is refused, and the alerts say why.
        assert!(core.saving_note().is_none());
        let snap = core.snapshot();
        core.request(PendingAction::Close, &snap, &mut intents);
        let (note, _) = core.saving_note().expect("a note");
        assert!(core.problems(&snap).iter().any(|i| i.text == note));
        let other = dir.path().join("other.bubble");
        let snap = core.snapshot();
        core.open_any(other.clone(), &snap, &mut intents);
        let until = Instant::now() + Duration::from_secs(10);
        while core.prompts.confirm_discard.is_none() && Instant::now() < until {
            assert!(core.prompts.confirm_change.is_none());
            core.poll_writes();
            core.settle(Duration::from_secs(5));
            // What the interface does once the restored session's audio is in.
            if core.lock().project().name == "Version 5" {
                core.loading_since = None;
            }
            let snap = core.snapshot();
            core.raise_later(true, &snap, &mut intents);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(core.lock().project().name, "Version 5", "asked before the restore");
        assert!(core.saving_note().is_none());
        // The restored session is unsaved, so that is what is asked.
        assert!(matches!(
            core.prompts.confirm_discard,
            Some(PendingAction::Open(ref f)) if *f == other
        ));
        assert!(intents.is_empty());
    }

    /// File ▸ Open… with the session saved, agreed to, and `file` chosen in the panel.
    fn agree_and_choose(core: &mut Core, file: &Path) {
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(PendingAction::Browse, &snap, &mut intents);
        let action = core.prompts.confirm_change.take().expect("Close ...?");
        core.perform(action, &mut intents);
        core.files.answer(vec![file.to_path_buf()]);
        core.file_results(&snap, &mut intents);
        core.apply(intents);
    }

    #[test]
    fn an_agreement_ends_with_an_import_that_was_cancelled() {
        for edited_first in [false, true] {
            let (mut core, dir) = core();
            session_with_backups(&mut core, dir.path());
            agree_and_choose(&mut core, &dir.path().join("a.dta"));
            let choice = core.prompts.import_choice.take().expect("the import question");
            if edited_first {
                // An edit since the agreement: it was not agreed to lose that.
                core.apply(vec![Intent::AddPage]);
            }
            let snap = core.snapshot();
            let mut intents = Vec::new();
            core.import_as_new(choice, &snap, &mut intents);
            assert_eq!(core.prompts.confirm_discard.take().is_some(), edited_first);
            assert_eq!(core.prompts.new_session.is_some(), !edited_first);
            // Its Save panel cancelled, then an edit.
            core.prompts.new_session = None;
            core.apply(vec![Intent::AddPage]);
            let snap = core.snapshot();
            core.request(PendingAction::Close, &snap, &mut intents);
            assert!(intents.is_empty(), "closed without asking");
            assert!(matches!(core.prompts.confirm_discard, Some(PendingAction::Close)));
        }
    }

    #[test]
    fn an_agreement_opens_the_file_chosen_and_ends_with_a_cancelled_panel() {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        let snap = core.snapshot();
        let mut intents = Vec::new();
        for chosen in [None, Some(dir.path().join("b.bubble"))] {
            core.request(PendingAction::Browse, &snap, &mut intents);
            let action = core.prompts.confirm_change.take().expect("asked each time");
            core.perform(action, &mut intents);
            core.files.answer(chosen.clone().into_iter().collect());
            core.file_results(&snap, &mut intents);
            assert!(core.prompts.confirm_change.is_none());
            match &chosen {
                None => assert!(intents.is_empty()),
                Some(f) => assert!(matches!(&intents[..], [Intent::Open(p)] if p == f)),
            }
        }
    }

    #[test]
    fn another_request_does_not_use_the_open_panels_agreement() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(PendingAction::Browse, &snap, &mut intents);
        let action = core.prompts.confirm_change.take().unwrap();
        core.perform(action, &mut intents);
        // The panel is up: a restore is refused, a file from Explorer waits.
        core.request_restore(files[5].clone(), &snap, &mut intents);
        let other = dir.path().join("other.bubble");
        core.open_any(other.clone(), &snap, &mut intents);
        core.raise_later(true, &snap, &mut intents);
        assert!(intents.is_empty() && core.prompts.confirm_change.is_none());
        // The panel cancelled: the file has its own question.
        core.files.answer(Vec::new());
        core.file_results(&snap, &mut intents);
        core.raise_later(true, &snap, &mut intents);
        assert!(intents.is_empty(), "opened without asking");
        assert!(matches!(
            &core.prompts.confirm_change,
            Some(PendingAction::Open(f)) if *f == other
        ));
    }

    #[test]
    fn a_session_opened_during_the_import_question_waits() {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        let a = dir.path().join("a.dta");
        agree_and_choose(&mut core, &a);
        let snap = core.snapshot();
        let mut intents = Vec::new();
        core.open_any(dir.path().join("b.bubble"), &snap, &mut intents);
        assert!(intents.is_empty(), "opened behind the import question");
        assert!(core.prompts.confirm_change.is_none());
        assert_eq!(core.prompts.import_choice.map(|c| c.file), Some(a));
    }

    #[test]
    fn a_session_opened_again_while_it_loads_is_not_asked_about() {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        let x = dir.path().join("x.bubble");
        bubble_project::io::save(&mut Controller::new_project("X"), &x).unwrap();
        let mut intents = Vec::new();
        core.apply(vec![Intent::Open(x.clone())]);
        // Again while its file is read, and again while its audio comes in.
        let snap = core.snapshot();
        core.open_any(x.clone(), &snap, &mut intents);
        assert!(core.later.is_none());
        let until = Instant::now() + Duration::from_secs(10);
        while core.opening.is_some() && Instant::now() < until {
            core.poll_open();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(core.session_loading());
        let snap = core.snapshot();
        core.open_any(x.clone(), &snap, &mut intents);
        assert!(core.later.is_none());
        // One kept from before it was open goes too.
        core.later = Some(x);
        core.loading_since = None;
        core.raise_later(true, &snap, &mut intents);
        assert!(core.later.is_none() && intents.is_empty());
        assert!(core.prompts.confirm_change.is_none() && core.prompts.confirm_discard.is_none());
    }

    #[test]
    fn a_kept_file_waits_for_a_quiet_moment_and_the_status_line_says_so() {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        let mut snap = core.snapshot();
        let mut intents = Vec::new();
        core.request(PendingAction::Close, &snap, &mut intents);
        core.open_any(dir.path().join("b.bubble"), &snap, &mut intents);
        let playing = bubble_control::CartRuntime {
            state: bubble_control::CartState::Playing,
            ..Default::default()
        };
        snap.runtime.insert(Uuid::new_v4(), playing);
        assert_eq!(core.later_note(&snap), None, "a question is up");
        core.prompts.confirm_change = None;
        core.raise_later(false, &snap, &mut intents);
        assert!(core.prompts.confirm_change.is_none() && intents.is_empty());
        let note = "\u{201c}b.bubble\u{201d} waits to open until nothing is playing";
        assert!(core.problems(&snap).iter().any(|i| i.text == note));
        snap.runtime.clear();
        assert_eq!(core.later_note(&snap), None);
        core.raise_later(true, &snap, &mut intents);
        assert!(core.prompts.confirm_change.is_some());
    }

    #[test]
    fn an_import_question_keeps_its_file() {
        let (mut core, dir) = core();
        session_with_backups(&mut core, dir.path());
        let snap = core.snapshot();
        let mut intents = Vec::new();
        let (a, b) = (dir.path().join("a.dta"), dir.path().join("b.dta"));
        core.open_any(a.clone(), &snap, &mut intents);
        core.open_any(b.clone(), &snap, &mut intents);
        // The same file again is no news.
        core.open_any(a.clone(), &snap, &mut intents);
        assert_eq!(core.prompts.import_choice.take().map(|c| c.file), Some(a));
        core.raise_later(true, &snap, &mut intents);
        assert_eq!(core.prompts.import_choice.map(|c| c.file), Some(b));
    }

    #[test]
    fn a_backup_of_another_session_is_not_restored() {
        let (mut core, dir) = core();
        let files = session_with_backups(&mut core, dir.path());
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        let mut intents = Vec::new();
        let snap = core.snapshot();
        core.request_restore(files[5].clone(), &snap, &mut intents);
        assert!(intents.is_empty() && core.prompts.confirm_change.is_none());
        assert!(core.prompts.error.is_some());
    }

    /// Opens a session saved at `dir/a.bubble` that has been edited since a backup of it
    /// was kept (one page more). Returns the backup's file and its page count.
    fn session_with_a_backup(core: &mut Core, dir: &Path) -> (Chosen, usize) {
        core.apply(vec![Intent::AddPage]);
        let backup = dir.join("2026-04-12 11-27-00.bubble");
        let mut kept = Project::clone(&core.lock().project_shared());
        bubble_project::io::save(&mut kept, &backup).unwrap();
        let kept_pages = kept.pages.len();
        let at = dir.join("a.bubble");
        let mut live = kept.clone();
        bubble_project::io::save(&mut live, &at).unwrap();
        core.lock().replace_project(live, Some(at));
        core.apply(vec![Intent::AddPage]);
        assert_eq!(page_count(core), kept_pages + 1);
        (Chosen::new(backup).unwrap(), kept_pages)
    }

    /// A saved session "Show" with a step to undo (a page) and one to redo (a group).
    fn session_with_history(core: &mut Core, dir: &Path) -> PathBuf {
        let at = dir.join("Show.bubble");
        let mut p = Controller::new_project("Show");
        bubble_project::io::save(&mut p, &at).unwrap();
        core.lock().replace_project(p, Some(at.clone()));
        core.apply(vec![Intent::AddPage, Intent::AddGroup, Intent::Undo]);
        let c = core.lock();
        assert!(c.can_undo() && c.can_redo() && c.is_dirty());
        drop(c);
        at
    }

    /// Whether the menus offer Undo and Redo.
    fn undo_items(core: &Core) -> [bool; 2] {
        use crate::menu::{Cmd, Item, MenuState, build};
        let st = MenuState {
            edit_mode: true,
            selected: None,
            paste_target: None,
        };
        let menu = build(core, &core.snapshot(), &st);
        [Cmd::Undo, Cmd::Redo].map(|wanted| {
            menu.tops
                .iter()
                .flat_map(|t| &t.items)
                .find_map(|i| match i {
                    Item::Action { cmd, enabled, .. } if *cmd == wanted => Some(*enabled),
                    _ => None,
                })
                .expect("the item")
        })
    }

    /// Lets a session on its way in arrive.
    fn finish_opening(core: &mut Core) {
        let until = Instant::now() + Duration::from_secs(10);
        while (core.opening.is_some() || core.job.is_some()) && Instant::now() < until {
            let mut intents = Vec::new();
            core.poll_job(&mut intents);
            core.apply(intents);
            core.poll_open();
            std::thread::sleep(Duration::from_millis(2));
        }
        core.settle(Duration::from_secs(5));
        assert!(core.opening.is_none() && core.job.is_none());
    }

    /// The session on its way in has all its audio.
    fn loaded(core: &mut Core) {
        let snap = core.snapshot();
        core.note_loaded(&snap);
        assert!(core.loading_since.is_none() && core.revert.is_none());
    }

    /// Another session takes the open one's place and is still loading its audio.
    fn start_loading_another(core: &mut Core, dir: &Path) {
        let other = dir.join("Other.bubble");
        bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
        core.start_open(other, false);
        let until = Instant::now() + Duration::from_secs(10);
        while core.opening.is_some() && Instant::now() < until {
            core.poll_open();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(core.lock().project().name, "Other");
        assert!(core.session_loading());
    }

    /// Polls as the interface does, for long enough for any helper thread to answer.
    fn poll_a_while(core: &mut Core) {
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            core.poll_prepared();
            let mut intents = Vec::new();
            core.poll_job(&mut intents);
            core.apply(intents);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A session with a tile, Tile setup open on it, and its hot key cleared (and its file
    /// replaced) from there. Returns the tile, its file and its triggers from before.
    fn session_with_tile_setup(
        core: &mut Core,
        dir: &Path,
        replace: bool,
    ) -> (Uuid, Uuid, Vec<Uuid>) {
        session_with_history(core, dir);
        let files = [dir.join("a.wav"), dir.join("b.wav")];
        for (frames, f) in [4800, 9600].into_iter().zip(&files) {
            let sound = crate::testutil::wav_bytes_channels(frames, 48_000, 2);
            std::fs::write(f, sound).unwrap();
        }
        let [a, b] = files;
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![a])]);
        core.settle(Duration::from_secs(5));
        let (id, asset) = {
            let mut c = core.lock();
            let (id, asset) = {
                let k = &c.project().carts().next().expect("the tile").1.cart;
                (k.id, k.asset.expect("its file"))
            };
            let key = bubble_project::BindingSource::Key {
                key: "KeyQ".into(),
                modifiers: Default::default(),
            };
            c.set_binding(id, key, bubble_project::Action::Play);
            (id, asset)
        };
        let keys = triggers(core, id);
        assert_eq!(keys.len(), 1);
        core.tile_setup_opened(id);
        if replace {
            core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![b])]);
        }
        core.apply(vec![Intent::ClearBindings(id, Some(true))]);
        core.settle(Duration::from_secs(5));
        let now = core.lock().project().cart(id).unwrap().asset;
        assert_eq!(now != Some(asset), replace);
        assert_eq!(core.tile_setup.as_ref().unwrap().replaced(), replace);
        assert!(triggers(core, id).is_empty());
        (id, asset, keys)
    }

    fn triggers(core: &Core, cart: Uuid) -> Vec<Uuid> {
        core.lock().bindings_for(cart).iter().map(|b| b.id).collect()
    }

    #[test]
    fn a_restore_or_open_that_fails_leaves_tile_setup_alone() {
        for way in ["restore", "silent folder", "open"] {
            let (mut core, dir) = core();
            let (id, asset, _) = session_with_tile_setup(&mut core, dir.path(), true);
            let bad = dir.path().join("2026-04-12 11-28-00.bubble");
            std::fs::write(&bad, b"this is not a session").unwrap();
            if way == "silent folder" {
                core.prepare_give_up = Duration::from_millis(20);
                core.prepare_delay = Duration::from_millis(300);
            }
            core.apply(vec![match way {
                "open" => Intent::Open(bad),
                _ => Intent::RestoreBackup(Chosen::new(bad).unwrap()),
            }]);
            assert!(core.tile_setup.is_some(), "{way}: closed before it was read");
            finish_opening(&mut core);
            assert!(core.prompts.error.is_some(), "{way}");
            assert!(core.tile_setup.is_some(), "{way}: closed though nothing changed");
            assert_ne!(core.lock().project().cart(id).unwrap().asset, Some(asset), "{way}");
            assert!(triggers(&core, id).is_empty(), "{way}");
        }
    }

    #[test]
    fn a_session_coming_in_takes_back_what_tile_setup_changed() {
        // With only a trigger changed, no undo of the file brings it back as well.
        for (way, replace) in
            [("restore", true), ("open", true), ("restore", false), ("open", false)]
        {
            let (mut core, dir) = core();
            let (id, asset, keys) = session_with_tile_setup(&mut core, dir.path(), replace);
            let other = dir.path().join("2026-04-12 11-27-00.bubble");
            bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
            core.apply(vec![match way {
                "open" => Intent::Open(other),
                _ => Intent::RestoreBackup(Chosen::new(other).unwrap()),
            }]);
            finish_opening(&mut core);
            assert_eq!(core.lock().project().name, "Other", "{way}");
            assert!(core.tile_setup.is_none(), "{way}: the window would stay");
            core.cancel_load();
            core.settle(Duration::from_secs(5));
            assert_eq!(core.lock().project().cart(id).unwrap().asset, Some(asset), "{way}");
            assert_eq!(triggers(&core, id), keys, "{way}");
        }
    }

    #[test]
    fn typing_in_tile_setup_meanwhile_stops_a_change_that_was_agreed() {
        for way in ["restore", "save, then close", "save, then quit"] {
            let (mut core, dir) = core();
            session_with_tile_setup(&mut core, dir.path(), false);
            let other = dir.path().join("2026-04-12 11-27-00.bubble");
            bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
            let name = core.lock().project().name.clone();
            let snap = core.snapshot();
            let mut intents = Vec::new();
            match way {
                "restore" => intents.push(Intent::RestoreBackup(Chosen::new(other).unwrap())),
                "save, then close" => {
                    let then = AfterSave::Perform(PendingAction::Close);
                    core.save_first(then, &snap, &mut intents);
                }
                _ => core.save_first(AfterSave::Quit, &snap, &mut intents),
            }
            core.apply(intents);
            core.tile_setup_edited(true);
            let until = Instant::now() + Duration::from_secs(20);
            while core.ask_again.is_none() {
                assert!(Instant::now() < until, "{way}: not asked again");
                core.poll_writes();
                core.poll_prepared();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(core.tile_setup.is_some() && !core.quit_after_save, "{way}");
            assert_eq!(core.lock().project().name, name, "{way}");
            // Asked again, about what was typed first.
            let snap = core.snapshot();
            core.raise_later(true, &snap, &mut Vec::new());
            let quit = way == "save, then quit";
            assert_eq!(core.prompts.confirm_setup.is_some(), !quit, "{way}");
            assert_eq!(core.quit_again, quit, "{way}");
        }
    }

    #[test]
    fn a_trigger_whose_removal_still_waits_for_a_check_is_put_back_too() {
        let (mut core, dir) = core();
        let (id, _, _) = session_with_tile_setup(&mut core, dir.path(), false);
        core.apply(vec![Intent::Undo]);
        let keys = triggers(&core, id);
        assert_eq!(keys.len(), 1);
        core.tile_setup_opened(id);
        // Its removal waits in line behind files being checked.
        let (go, wait) = std::sync::mpsc::channel();
        core.prepare_gate = Some((wait, std::sync::mpsc::channel().0));
        core.apply(vec![
            Intent::AssignFiles(0, 0, 1, vec![dir.path().join("b.wav")]),
            Intent::ClearBindings(id, Some(true)),
        ]);
        assert_eq!(core.waiting.len(), 1);
        start_loading_another(&mut core, dir.path());
        core.cancel_load();
        go.send(()).unwrap();
        core.settle(Duration::from_secs(20));
        assert!(!core.has_unapplied_work());
        assert_eq!(core.lock().project().carts().count(), 2, "the check was not done");
        assert_eq!(triggers(&core, id), keys);
    }

    #[test]
    fn a_job_done_while_another_session_loads_waits_for_the_load() {
        for cancelled in [true, false] {
            for job in ["merge", "save as"] {
                let (mut core, dir) = core();
                let at = session_with_history(&mut core, dir.path());
                let pages = page_count(&core);
                let copy = dir.path().join("Copy.bubble");
                let result = match job {
                    "merge" => JobResult::Merged(Box::new(Controller::new_project("Added"))),
                    _ => JobResult::SavedAs(copy.clone(), Vec::new(), Vec::new()),
                };
                core.start_job("Working…".into(), move |_| result);
                start_loading_another(&mut core, dir.path());
                poll_a_while(&mut core);
                assert!(core.job.is_some(), "{job}: not kept");
                assert!(core.prompts.error.is_none() && !copy.exists(), "{job}");
                if cancelled {
                    core.cancel_load();
                } else {
                    loaded(&mut core);
                }
                finish_opening(&mut core);
                core.finish_writes();
                assert_eq!(copy.exists(), cancelled && job == "save as", "{job}");
                let c = core.lock();
                if !cancelled {
                    assert_eq!(c.project().name, "Other", "{job}");
                    assert!(!c.can_undo() && !c.is_dirty(), "{job}");
                } else if job == "merge" {
                    assert_eq!(c.path(), Some(at.as_path()));
                    assert_eq!(c.project().pages.len(), pages + 1);
                } else {
                    assert_eq!(c.path(), Some(copy.as_path()));
                    let saved = bubble_project::io::load(&copy).unwrap();
                    assert_eq!(saved.pages.len(), pages);
                }
                drop(c);
                assert!(core.prompts.error.is_none(), "{job}");
                assert_eq!(core.prompts.held.is_some(), !cancelled, "{job}");
            }
        }
    }

    #[test]
    fn audio_added_collected_or_converted_during_a_load_is_there_after_cancel() {
        for job in ["added", "collected", "converted"] {
            let (mut core, dir) = core();
            session_with_history(&mut core, dir.path());
            let (old, new) = (dir.path().join("old.wav"), dir.path().join("new.wav"));
            for f in [&old, &new] {
                std::fs::write(f, crate::testutil::wav_bytes_channels(4800, 48_000, 2)).unwrap();
            }
            core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![old])]);
            core.settle(Duration::from_secs(5));
            let asset = core.lock().project().assets[0].id;
            let result = match job {
                "added" => JobResult::Assign(0, 0, 1, vec![new], Vec::new()),
                "collected" => JobResult::Collected(vec![(asset, new)], Vec::new()),
                _ => JobResult::Converted(
                    vec![bubble_control::Conversion {
                        asset,
                        file: new,
                        from_rate: 48_000,
                        to_rate: 48_000,
                    }],
                    Vec::new(),
                ),
            };
            core.start_job("Working…".into(), move |_| result);
            start_loading_another(&mut core, dir.path());
            poll_a_while(&mut core);
            assert!(core.job.is_some(), "{job}: not kept");
            assert!(core.lock().project().assets.is_empty(), "{job}: in the wrong session");
            core.cancel_load();
            finish_opening(&mut core);
            let c = core.lock();
            let tiles = c.project().carts().count();
            assert_eq!(tiles, if job == "added" { 2 } else { 1 }, "{job}");
            let paths: Vec<_> = c.project().assets.iter().map(|a| a.path.clone()).collect();
            assert!(paths.iter().any(|p| p.ends_with("new.wav")), "{job}: {paths:?}");
        }
    }

    #[test]
    fn cancel_stops_the_load_and_not_an_import_kept_for_the_session_before() {
        let (mut core, dir) = core();
        session_with_history(&mut core, dir.path());
        let pages = page_count(&core);
        core.start_job("Importing…".into(), |_| {
            JobResult::Merged(Box::new(Controller::new_project("Added")))
        });
        core.job.as_mut().unwrap().control.in_bytes = true;
        start_loading_another(&mut core, dir.path());
        core.cancel_load();
        assert_eq!(core.lock().project().name, "Show", "the load went on");
        assert!(!core.job.as_ref().unwrap().control.cancelled(), "the import was stopped");
        finish_opening(&mut core);
        assert_eq!(page_count(&core), pages + 1);
    }

    #[test]
    fn several_dropped_edits_are_said_once() {
        let (mut core, dir) = core();
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"x").unwrap();
        let mut intents = vec![Intent::AssignFiles(0, 0, 0, vec![file])];
        intents.extend([Intent::AddPage, Intent::AddPage, Intent::AddPage]);
        core.apply(intents);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        let full = core.prompts.held.take().expect("said").1;
        assert_eq!(full.matches("an edit was not done").count(), 1, "{full}");
    }

    #[test]
    fn edits_and_a_save_as_on_their_way_wait_for_the_load() {
        for cancelled in [true, false] {
            let (mut core, dir) = core();
            session_with_history(&mut core, dir.path());
            let id = core.lock().project().id;
            let pages = page_count(&core);
            let copy = dir.path().join("Copy.bubble");
            // The helper looks once the other session is there, and not before.
            let (go, wait) = std::sync::mpsc::channel();
            let (tell, looked) = std::sync::mpsc::channel();
            core.prepare_gate = Some((wait, tell));
            let of = now(&core);
            core.apply(vec![
                Intent::SaveAsWith(copy.clone(), Vec::new(), of),
                Intent::AddPage,
            ]);
            start_loading_another(&mut core, dir.path());
            go.send(()).unwrap();
            looked.recv_timeout(Duration::from_secs(20)).expect("the helper never looked");
            poll_a_while(&mut core);
            assert!(core.has_unapplied_work(), "not kept");
            assert!(core.prompts.error.is_none());
            if cancelled {
                core.cancel_load();
            } else {
                loaded(&mut core);
            }
            core.settle(Duration::from_secs(5));
            core.finish_writes();
            assert!(!core.has_unapplied_work());
            assert_eq!(copy.exists(), cancelled);
            if cancelled {
                // The copy is of the session it was asked for, not of the one loading.
                let saved = bubble_project::io::load(&copy).unwrap();
                assert_eq!((saved.id, saved.pages.len()), (id, pages));
                assert_eq!(page_count(&core), pages + 1);
                assert!(core.prompts.error.is_none());
            } else {
                assert_eq!(core.lock().project().name, "Other");
                assert!(!core.lock().can_undo());
                assert!(core.prompts.error.is_none() && core.prompts.held.is_some());
            }
        }
    }

    #[test]
    fn undo_and_redo_start_empty_whichever_way_a_session_comes_in() {
        for way in ["open", "new", "import", "restore", "recover", "close"] {
            let (mut core, dir) = core();
            session_with_history(&mut core, dir.path());
            assert_eq!(undo_items(&core), [true, true], "{way}");
            let other = dir.path().join("2026-04-12 11-27-00.bubble");
            bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
            match way {
                "open" => core.apply(vec![Intent::Open(other)]),
                "new" => core.apply(vec![Intent::CreateSession(
                    dir.path().to_path_buf(),
                    "Other".into(),
                    false,
                    AfterCreate::Empty,
                )]),
                // As an import into a new session ends.
                "import" => {
                    core.start_job("Importing…".into(), |_| JobResult::Imported(other, None))
                }
                "restore" => core.apply(vec![Intent::RestoreBackup(Chosen::new(other).unwrap())]),
                "recover" => core.recover(&other, None),
                _ => core.apply(vec![Intent::CloseSession]),
            }
            finish_opening(&mut core);
            assert!(core.prompts.error.is_none(), "{way}: {:?}", core.prompts.error);
            let name = core.lock().project().name.clone();
            assert_eq!(name, if way == "close" { "Untitled" } else { "Other" }, "{way}");
            assert_eq!(undo_items(&core), [false, false], "{way}");
            // Asked for all the same (its shortcut): nothing of the old session comes.
            let dirty = core.lock().is_dirty();
            core.apply(vec![Intent::Undo, Intent::Redo]);
            assert_eq!(core.lock().project().name, name, "{way}");
            assert_eq!(core.lock().is_dirty(), dirty, "{way}");
        }
    }

    #[test]
    fn a_cancelled_or_failed_load_leaves_the_session_its_undo_and_redo() {
        for way in ["reading", "loading", "restoring", "failed"] {
            let (mut core, dir) = core();
            let at = session_with_history(&mut core, dir.path());
            let pages = page_count(&core);
            let other = dir.path().join("2026-04-12 11-27-00.bubble");
            bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
            match way {
                "restoring" => {
                    core.apply(vec![Intent::RestoreBackup(Chosen::new(other).unwrap())]);
                    core.settle(Duration::from_secs(5));
                }
                "failed" => {
                    std::fs::write(&other, b"not a session").unwrap();
                    core.apply(vec![Intent::Open(other)]);
                    finish_opening(&mut core);
                    assert!(core.prompts.error.is_some());
                }
                _ => core.apply(vec![Intent::Open(other)]),
            }
            if way == "loading" {
                finish_opening(&mut core);
            }
            if way == "loading" || way == "restoring" {
                assert_eq!(core.lock().project().name, "Other");
                assert_eq!(undo_items(&core), [false, false], "{way}");
                // Its files still count as used: Cancel can bring every state back.
                assert_eq!(core.revert_projects().count(), 3, "{way}");
            }
            if way != "failed" {
                assert!(core.session_loading(), "{way}");
                core.cancel_load();
            }
            assert_eq!(core.lock().path(), Some(at.as_path()), "{way}");
            assert_eq!(undo_items(&core), [true, true], "{way}");
            assert!(core.lock().is_dirty(), "{way}");
            core.apply(vec![Intent::Undo]);
            assert_eq!(page_count(&core), pages - 1, "{way}");
            assert_eq!(core.lock().project().name, "Show", "{way}");
            assert_eq!(core.revert_projects().count(), 0, "{way}: held for ever");
        }
    }

    #[test]
    fn a_loaded_session_lets_go_of_the_one_before() {
        let (mut core, dir) = core();
        session_with_history(&mut core, dir.path());
        let other = dir.path().join("Other.bubble");
        bubble_project::io::save(&mut Controller::new_project("Other"), &other).unwrap();
        core.apply(vec![Intent::Open(other)]);
        finish_opening(&mut core);
        assert_eq!(core.revert_projects().count(), 3);
        let snap = core.snapshot();
        core.note_loaded(&snap);
        assert!(!core.session_loading());
        assert_eq!(core.revert_projects().count(), 0);
        assert_eq!(core.lock().projects_kept().len(), 1);
    }

    #[test]
    fn adding_an_import_to_the_open_session_can_be_undone() {
        let (mut core, dir) = core();
        session_with_history(&mut core, dir.path());
        let (pages, steps) = (page_count(&core), core.lock().undo_len());
        core.start_job("Importing…".into(), |_| {
            JobResult::Merged(Box::new(Controller::new_project("Added")))
        });
        finish_opening(&mut core);
        assert_eq!(page_count(&core), pages + 1);
        assert_eq!(core.lock().undo_len(), steps + 1);
        core.apply(vec![Intent::Undo]);
        assert_eq!(page_count(&core), pages);
    }

    #[test]
    fn work_made_for_one_session_never_lands_in_the_next() {
        // Another session, and the same one restored from a backup: its id and file are
        // the same, so only its number tells.
        for restored in [false, true] {
            for job in ["assign", "merge", "save as", "collect", "convert"] {
                let (mut core, dir) = core();
                let at = session_with_history(&mut core, dir.path());
                let file = dir.path().join("a.wav");
                std::fs::write(&file, b"not really audio").unwrap();
                let copy = dir.path().join("Copy.bubble");
                let result = match job {
                    "assign" => JobResult::Assign(0, 0, 0, vec![file], Vec::new()),
                    "merge" => JobResult::Merged(Box::new(Controller::new_project("Added"))),
                    "save as" => JobResult::SavedAs(copy.clone(), Vec::new(), Vec::new()),
                    "convert" => JobResult::Converted(Vec::new(), vec!["a.mp3: no".into()]),
                    _ => JobResult::Collected(vec![(Uuid::new_v4(), file)], Vec::new()),
                };
                core.start_job("Working…".into(), move |_| result);
                let next = Project::clone(&core.lock().project_shared());
                if restored {
                    core.lock().replace_project(next, Some(at.clone()));
                } else {
                    core.lock()
                        .replace_project(Controller::new_project("Other"), None);
                }
                let pages = page_count(&core);
                finish_opening(&mut core);
                let c = core.lock();
                assert!(!c.is_dirty() && !c.can_undo(), "{job}");
                assert_eq!(c.path(), restored.then_some(at.as_path()), "{job}");
                assert_eq!(c.project().pages.len(), pages, "{job}");
                assert_eq!(c.project().carts().count(), 0, "{job}");
                drop(c);
                assert!(!copy.exists());
                let said = core.prompts.error.clone().unwrap_or_default();
                assert!(said.is_empty(), "an alert over the tiles: {said}");
                if job == "collect" || job == "convert" {
                    assert!(core.prompts.held.is_none(), "{job}");
                    // The session open now is looked over for the same, without asking.
                    assert_eq!(core.want_collect, job == "collect");
                    assert_eq!(core.wav_check, (job == "convert").then_some(false));
                } else {
                    let why = "The session changed; \u{201c}Working\u{201d} was not finished";
                    assert_eq!(core.prompts.held, Some((why.into(), format!("{why}."))));
                    core.release_held();
                    assert_eq!(core.prompts.error, Some(format!("{why}.")));
                }
            }
        }
    }

    #[test]
    fn files_being_checked_do_not_land_in_the_same_session_recovered() {
        let (mut core, dir) = core();
        let at = session_with_history(&mut core, dir.path());
        let file = dir.path().join("a.wav");
        std::fs::write(&file, b"not really audio").unwrap();
        core.prepare_delay = Duration::from_millis(200);
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::AddPage,
        ]);
        let pages = page_count(&core);
        let autosave = dir.path().join("Show.bubble.autosave");
        let mut p = Project::clone(&core.lock().project_shared());
        bubble_project::io::save(&mut p, &autosave).unwrap();
        core.recover(&autosave, Some(at));
        core.settle(Duration::from_secs(5));
        assert!(!cell_made(&core));
        assert_eq!(page_count(&core), pages);
        assert!(!core.lock().can_undo());
        assert!(core.prompts.error.is_none() && core.prompts.held.is_some());
    }

    #[test]
    fn a_backup_is_read_on_the_helper_thread_and_triggers_do_not_wait() {
        let (mut core, dir) = core();
        let (backup, kept_pages) = session_with_a_backup(&mut core, dir.path());
        core.prepare_delay = Duration::from_millis(2000);
        let t = Instant::now();
        core.apply(vec![Intent::RestoreBackup(backup)]);
        assert!(t.elapsed() < AT_ONCE, "starting it waited for the disk");
        assert!(core.is_preparing());
        // Still the edited session until the backup is read.
        assert_eq!(page_count(&core), kept_pages + 1);
        let t = Instant::now();
        core.apply(vec![Intent::Trigger(Uuid::new_v4()), Intent::StopAll(false)]);
        assert!(t.elapsed() < AT_ONCE, "a trigger waited for the backup");
        std::thread::sleep(PREPARE_SHOWN_AFTER + Duration::from_millis(50));
        assert_eq!(core.preparing_label(), Some("Restoring the backup…"));
        core.settle(Duration::from_secs(5));
        assert!(core.prompts.error.is_none(), "{:?}", core.prompts.error);
        assert_eq!(page_count(&core), kept_pages);
        // Restored over the open session: same file, and unsaved until saved.
        let c = core.lock();
        assert_eq!(
            c.path().and_then(|p| p.file_name()).map(|n| n.to_owned()),
            Some("a.bubble".into())
        );
        assert!(c.is_dirty());
    }

    #[test]
    fn a_backup_that_cannot_be_read_says_so_and_leaves_the_session() {
        let (mut core, dir) = core();
        let (_backup, kept_pages) = session_with_a_backup(&mut core, dir.path());
        let broken = dir.path().join("2026-04-12 11-28-00.bubble");
        std::fs::write(&broken, b"this is not a session").unwrap();
        core.apply(vec![Intent::RestoreBackup(Chosen::new(broken).unwrap())]);
        core.settle(Duration::from_secs(5));
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.starts_with("Could not restore the backup from 11:28 "), "said: {said}");
        assert_eq!(page_count(&core), kept_pages + 1);
    }

    #[test]
    fn a_backup_read_after_the_session_changed_is_dropped() {
        let (mut core, dir) = core();
        let (backup, _) = session_with_a_backup(&mut core, dir.path());
        core.prepare_delay = Duration::from_millis(200);
        core.apply(vec![Intent::RestoreBackup(backup)]);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert_eq!(core.lock().project().name, "Other", "the stale backup was applied");
        assert!(
            core.prompts
                .held
                .as_ref()
                .is_some_and(|(_, e)| e.contains("session changed"))
        );
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn a_restore_given_up_on_stops_a_quit() {
        let (mut core, dir) = core();
        let (backup, _) = session_with_a_backup(&mut core, dir.path());
        // Given up on: the quit that waited on it does not go ahead.
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        core.follow_save(AfterSave::Quit);
        core.apply(vec![Intent::RestoreBackup(backup)]);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "the app would quit");
        assert!(!core.has_unapplied_work());
    }
}
