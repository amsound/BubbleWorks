//! Bubble's application state and logic: the open session, audio outputs, MIDI,
//! file dialogs, background jobs, autosave and recovery, and the [`Intent`]s an
//! interface sends. An interface owns a [`Core`], draws from [`Core::snapshot`], and
//! answers the questions in [`Core::prompts`]; nothing here draws.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bubble_control::{
    AssetState, AttrSet, CartClip, CartRuntime, ControlError, Controller, InputEvent, MouseButton,
    PreparedFile, PreparedMoves, PreparedRelink, SaveAsDone, TriggerSource,
};
use bubble_engine::device::{AudioOutput, OutputDeviceInfo, list_output_devices};
use bubble_project::{Action, Cart, ExclusiveGroup, Project, ProjectSettings};
use uuid::Uuid;

use crate::autosave::{autosave_path, recovery_dir};
use crate::dialogs::{FileDialogs, Purpose};
use crate::midi::MidiInputs;
use crate::prefs::Prefs;
use crate::writer::{WriteDone, WriteJob, Writer};
use crate::{cloud, crash};

pub mod audio_out;
pub mod midi_link;
pub mod cleanup;
pub mod convert;
pub mod session;

pub use session::{AfterCreate, Job, JobControl, JobResult, NewSession, saved_text};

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
    key: (Uuid, Option<PathBuf>),
    since: Instant,
    label: &'static str,
    /// What was being done and where, for saying so if it is given up on.
    action: &'static str,
    folder: String,
    rx: std::sync::mpsc::Receiver<(Intent, Prepared)>,
}

/// A disk check that has not answered after this long is given up on (a network
/// folder that is gone): its late answer is ignored and the intents behind it go on.
const PREPARE_GIVE_UP: Duration = Duration::from_secs(15);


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
            | Intent::SaveAsWith(..)
            | Intent::CreateSession(..)
            | Intent::RestoreBackup(..)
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

/// Changes requested by the UI during a frame, applied after rendering.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // short-lived, a few per frame
pub enum Intent {
    RestoreBackup(PathBuf),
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
    ReplaceCart(Cart),
    SetGroups(Vec<ExclusiveGroup>),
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
    Settings(ProjectSettings),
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
    RemovePage(usize),
    /// Clears every cart on a page (one undo step).
    ClearPage(usize),
    RenamePage(usize, String),
    ResizePage(usize, u16, u16),
    CancelLearn,
    ClearBindings(Uuid, Option<bool>),
    /// A cart's bindings back as they were (Tile setup's Cancel, B-108).
    RestoreBindings(Uuid, Vec<bubble_project::Binding>),
    Relink(Uuid, PathBuf),
    Refresh,
    Input(InputEvent),
    Open(PathBuf),
    Save,
    /// Make a new session: its folder inside this one, its name as typed, whether audio
    /// added to it is converted to WAV, and what to do once it exists. The folder and
    /// file are made on a helper thread ([`Core::prepare`]).
    CreateSession(PathBuf, String, bool, AfterCreate),
    SaveAsWith(PathBuf, Vec<(Uuid, PathBuf)>),
    Retarget(Vec<(Uuid, PathBuf)>),
    /// Assets converted to WAV: repoint them and rescale their trims.
    Converted(Vec<bubble_control::Conversion>),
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
    Restore(PathBuf),
    /// File ▸ Open…: the Open panel, once leaving the session open is agreed. What is
    /// chosen then opens without asking again.
    Browse,
}

/// Questions and messages for the person using Bubble. The interface shows whichever
/// are set and answers through the [`Core`] methods named on each field.
#[derive(Default)]
pub struct Prompts {
    /// A problem to report (dismiss by setting it to `None`).
    pub error: Option<String>,
    /// Autosaves found at start-up: (autosave file, session it belongs to).
    pub recover: Vec<(PathBuf, Option<PathBuf>)>,
    /// A SpotOn file to import: add to the open session ([`Core::import_into_current`])
    /// or start a new one ([`Core::perform`] with [`PendingAction::Import`]).
    pub import_choice: Option<PathBuf>,
    /// Output devices whose system volume is below full or muted, when they opened:
    /// (device name, "-12 dB"). Answer with [`Core::set_full_volume`] or by clearing it.
    pub volume_low: Option<Vec<(String, String)>>,
    /// A problem nobody asked about (the cloud-folder warning, last time's crash
    /// report), held back as a modal until nothing is playing: (short text for the
    /// status line, full text for the alert). [`Core::release_held`] turns it into
    /// `error` when the interface says it is a quiet moment.
    pub held: Option<(String, String)>,
    /// Files to offer converting to WAV ([`Core::start_conversion`]).
    pub convert_offer: Option<Vec<(Uuid, PathBuf)>>,
    /// Unsaved changes would be lost: confirm with [`Core::perform`].
    pub confirm_discard: Option<PendingAction>,
    /// Leaving the open session, which has nothing to save: asked first, before any
    /// file panel, whether or not carts are playing (answer with [`Core::perform`]).
    pub confirm_change: Option<PendingAction>,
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
    project: Project,
    path: Option<PathBuf>,
    dirty: bool,
    saved_at: Option<std::time::SystemTime>,
    last_project: Option<PathBuf>,
}

/// What follows a save, once it has succeeded.
pub enum AfterSave {
    Perform(PendingAction),
    Quit,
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
    /// Intents made after it, in order, each with the session it was made for.
    waiting: std::collections::VecDeque<(Uuid, Intent)>,
    /// How long a disk check may take before it is given up on, and a pause added to
    /// it (a test aid for a disk that is slow or gone).
    prepare_give_up: Duration,
    prepare_delay: Duration,
    /// To go back to if the session being loaded is cancelled.
    pub(crate) revert: Option<Revert>,
    /// Cancelled: on the way back to the session before. The dialog stays until there.
    pub reverting: bool,
    /// The open session's versions for Restore from Backup, newest first.
    pub backup_versions: Vec<(PathBuf, jiff::civil::DateTime)>,
    backups_of: Option<Uuid>,
    /// Said on the page bar for a moment after an import.
    pub import_note: Option<(String, Instant)>,
    /// Closing waits for this job to finish (said on the status line).
    pub closing_after_job: Option<String>,
    /// When a version was last kept for Restore from Backup, and at which edit.
    backup_at: Instant,
    backup_edits: u64,
    /// Times audio was late or missing this run, and when it last happened.
    pub dropouts: u64,
    pub dropout_at: Option<Instant>,
    /// A long file that could not be read while playing, and when.
    pub read_failure: Option<(String, Instant)>,
    /// When outputs that stopped were last reopened by themselves, which (0 = A), and
    /// whether carts were playing when they stopped (only then is it shown).
    pub audio_recovered: Option<(Instant, Vec<usize>, bool)>,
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
    /// so unsaved work is not thrown away).
    pub after_save: Option<AfterSave>,
    /// The person has agreed to leave the open session (File ▸ Open…, before its
    /// panel): the file chosen next opens without asking again.
    change_agreed: bool,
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
            prepare_delay: Duration::ZERO,
            revert: None,
            reverting: false,
            backup_versions: Vec::new(),
            backups_of: None,
            import_note: None,
            closing_after_job: None,
            backup_at: Instant::now(),
            backup_edits: 0,
            dropouts: 0,
            dropout_at: None,
            read_failure: None,
            audio_recovered: None,
            volume_asked: Vec::new(),
            writer: Writer::new(repaint.clone()),
            session_end_asked: Arc::default(),
            autosave_flight: Default::default(),
            after_save: None,
            change_agreed: false,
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
            // Found by a background check: never over a show. The status line says so
            // meanwhile.
            self.hold_error(
                "Session audio is online-only in a cloud folder (details when nothing is playing)",
                alert,
            );
        }
    }

    /// Keeps an unrequested problem for a quiet moment (see [`Prompts::held`]); a second
    /// one waits behind the first, joined to it.
    pub fn hold_error(&mut self, short: &str, full: String) {
        match &mut self.prompts.held {
            Some((_, f)) => {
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

    /// Saves preferences; a failure is logged and shown in the status bar until a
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
                            match self.after_save.take() {
                                Some(AfterSave::Perform(action)) => {
                                    let mut intents = Vec::new();
                                    self.perform(action, &mut intents);
                                    self.apply(intents);
                                }
                                Some(AfterSave::Quit) => self.quit_after_save = true,
                                None => {}
                            }
                        }
                        Err(e) => {
                            crate::log::info(&format!("save failed: {e}"));
                            self.after_save = None;
                            self.prompts.error = Some(e);
                        }
                    }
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
    }

    /// The file of each asset on disk, without holding the session's lock meanwhile.
    pub fn asset_files(&self) -> Vec<(Uuid, PathBuf)> {
        let (project, dir) = {
            let c = self.lock();
            (c.project().clone(), c.project_dir())
        };
        bubble_control::asset_files_of(&project, dir.as_deref())
    }

    /// The autosaves of the session in the controller.
    fn autosave_files(&self, c: &Controller) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(p) = c.path() {
            files.push(autosave_path(p));
        }
        if let Some(d) = recovery_dir() {
            files.push(d.join(format!("Untitled-{}.bubble", self.session_id)));
        }
        files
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
    fn prepare(ctrl: &Mutex<Controller>, intent: &Intent) -> Prepared {
        let lock = || timed(ctrl);
        // Only the quick facts are taken under the lock.
        let snapshot = || {
            let c = lock();
            (c.project_shared(), c.project_dir())
        };
        match intent {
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
            Intent::Retarget(moves) => {
                let dir = lock().project_dir();
                Prepared::Moves(Controller::prepare_moves(dir.as_deref(), moves))
            }
            Intent::Converted(done) => {
                let dir = lock().project_dir();
                Prepared::Moves(Controller::prepare_conversions(dir.as_deref(), done))
            }
            Intent::SaveAsWith(path, moves) => {
                // The plan holds its own snapshot: the lock is let go before the files
                // are checked and the session encoded.
                let plan = lock().save_as_plan(path);
                Prepared::SaveAs(Box::new(plan.and_then(|plan| plan.encode(moves))))
            }
            Intent::CreateSession(parent, name, wav, then) => {
                Prepared::NewSession(Core::make_new_session(parent, name, *wav, then))
            }
            Intent::RestoreBackup(file) => {
                let dir = lock().project_dir();
                // Read, decoded and its files looked up with the lock let go.
                Prepared::Restore(
                    bubble_project::io::load(file)
                        .map_err(|e| e.to_string())
                        .map(|project| {
                            let found =
                                bubble_control::assets::resolve_all(&project, dir.as_deref());
                            (Box::new(project), found)
                        }),
                )
            }
            _ => Prepared::Nothing,
        }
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

    /// Which session is open: its id and file. A result prepared for one session is not
    /// applied to another.
    fn session_key(&self) -> (Uuid, Option<PathBuf>) {
        let c = self.lock();
        (c.project_shared().id, c.path().map(Path::to_path_buf))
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
            Intent::SaveAsWith(p, _) => (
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
                f.parent().map(Path::to_path_buf),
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
            }),
            _ => None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (ctrl, repaint) = (self.ctrl.clone(), self.repaint.clone());
        let delay = self.prepare_delay;
        let spawned = std::thread::Builder::new()
            .name("bubble-prepare".into())
            .spawn(move || {
                std::thread::sleep(delay);
                test_prepare_delay();
                let prepared = Core::prepare(&ctrl, &intent);
                // Nobody is listening if it was given up on: its answer is ignored.
                let _ = tx.send((intent, prepared));
                repaint();
            });
        match spawned {
            Ok(_) => {
                self.preparing = Some(Preparing {
                    key,
                    since: Instant::now(),
                    label,
                    action,
                    folder,
                    rx,
                });
            }
            Err(e) => {
                // Not applied: the disk is not looked at on this thread instead.
                crate::log::info(&format!("could not start a file check ({e}); dropped"));
                let why = format!("BubbleWorks could not start {action}.");
                self.dropped(why.clone());
                if let Some(ns) = new_session {
                    self.prompts.new_session = Some(NewSession {
                        error: Some(why),
                        ..ns
                    });
                }
            }
        }
    }

    /// An intent that will not be applied. A Save As that is dropped also drops what
    /// was to follow it (quit, open another session), so a later, unrelated save does
    /// not do it. `why` is shown to the user.
    fn dropped(&mut self, why: String) {
        // Nothing may follow a save that is missing an edit: not a quit, not opening
        // another session. The error stays up for the user to read.
        self.after_save = None;
        self.prompts.error = Some(why);
    }

    /// What the interface is waiting on the disk for, once it has taken long enough
    /// to be worth saying (a slow or network folder).
    pub fn preparing_label(&self) -> Option<&'static str> {
        self.preparing
            .as_ref()
            .filter(|p| p.since.elapsed() >= PREPARE_SHOWN_AFTER)
            .map(|p| p.label)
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
        let (intent, prepared) = match p.rx.try_recv() {
            Ok(done) => done,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if p.since.elapsed() < self.prepare_give_up {
                    return;
                }
                // Stuck on a folder that does not answer: given up on, so the line
                // moves. Its answer, if it ever comes, is ignored.
                let (action, folder) = (p.action, p.folder.clone());
                crate::log::info(&format!("gave up on {action} in {folder} (no answer)"));
                self.preparing = None;
                self.dropped(format!("Couldn't reach {folder}; {action} was not done."));
                self.drain_waiting();
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let action = p.action;
                crate::log::info("a file check ended without a result; dropped");
                self.preparing = None;
                self.dropped(format!("BubbleWorks could not finish {action}."));
                self.drain_waiting();
                return;
            }
        };
        let (key, action) = (p.key.clone(), p.action);
        self.preparing = None;
        if self.session_key() == key {
            // A backup replaces the session's contents but keeps its id and file, so
            // the session-changed rule cannot tell: what waited behind it was made for
            // the session as it was, and is marked as made for one that has gone.
            let restores = matches!(prepared, Prepared::Restore(Ok(_)));
            self.apply_intents(vec![(intent, prepared)]);
            if restores {
                for w in &mut self.waiting {
                    w.0 = Uuid::nil();
                }
            }
        } else {
            // Another session was opened or this one closed meanwhile: its answer is
            // for files of a session that is no longer there.
            crate::log::info("a file check finished after the session changed; dropped");
            self.dropped(format!("The session changed; {action} was not done."));
        }
        self.drain_waiting();
        self.note_session();
    }

    /// Applies the waiting intents in order, up to the next one that needs the disk
    /// (which goes to the helper thread, the rest staying behind it). Ones made for a
    /// session that has since gone are dropped.
    fn drain_waiting(&mut self) {
        while self.preparing.is_none() {
            let Some((session, intent)) = self.waiting.pop_front() else {
                break;
            };
            if self.session_key().0 != session {
                crate::log::info("an intent waited while the session changed; dropped");
                // A key that waited to be learned is not an edit; anything else is.
                if !matches!(intent, Intent::Input(_)) {
                    self.dropped("The session changed; an edit was not done.".into());
                }
                continue;
            }
            // A key that waited while learning applies only if learning still goes on.
            if matches!(intent, Intent::Input(_)) && self.lock().learning().is_none() {
                continue;
            }
            if needs_disk(&intent) {
                // Files are not added while unused ones are being moved to the Recycle
                // Bin (one could be the file being added): it waits for the move.
                if self.cleanup.moving() {
                    self.waiting.push_front((session, intent));
                    break;
                }
                self.start_prepare(intent);
            } else {
                self.apply_intents(vec![(intent, Prepared::Nothing)]);
            }
        }
    }

    /// Whether edits are still on their way in (a disk check under way or intents
    /// waiting behind it): quitting now would lose them, so it is asked about.
    pub fn has_unapplied_work(&self) -> bool {
        self.preparing.is_some() || !self.waiting.is_empty()
    }

    /// Runs the waiting work to the end, for tests and for quitting. Real use polls.
    pub fn settle(&mut self, limit: Duration) {
        let t = Instant::now();
        while (self.preparing.is_some() || !self.waiting.is_empty()) && t.elapsed() < limit {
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
                let session = self.session_key().0;
                self.waiting.push_back((session, intent));
            } else if is_live(&intent)
                || (self.preparing.is_none() && self.waiting.is_empty() && !needs_disk(&intent))
            {
                // Learning ended or moved to another cart: a key that waited for the
                // old learning must not turn into a trigger later.
                if matches!(
                    intent,
                    Intent::CancelLearn | Intent::LearnDefault(..) | Intent::LearnOutro(..)
                ) {
                    self.waiting.retain(|(_, i)| !matches!(i, Intent::Input(_)));
                }
                ready.push((intent, Prepared::Nothing));
            } else if self.preparing.is_none() && self.waiting.is_empty() && !self.cleanup.moving() {
                // What came before it goes first.
                self.apply_intents(std::mem::take(&mut ready));
                self.start_prepare(intent);
            } else {
                let session = self.session_key().0;
                self.waiting.push_back((session, intent));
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
                    let errors: Vec<String> = c
                        .assign_files_prepared(p, r, col, prepared)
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
                Intent::ReplaceCart(cart) => {
                    let id = cart.id;
                    c.edit_cart(id, |x| *x = cart);
                    Ok(())
                }
                Intent::SetGroups(g) => {
                    c.set_groups(g);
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
                Intent::Settings(s) => {
                    let wav_on = s.convert_to_wav && !c.project().settings.convert_to_wav;
                    c.edit_settings(|x| *x = s);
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
                    c.move_page(a, b);
                    Ok(())
                }
                Intent::ClearPage(p) => {
                    c.clear_page(p);
                    Ok(())
                }
                Intent::PastePage(p, clip) => {
                    c.paste_page(p, &clip);
                    Ok(())
                }
                Intent::RenamePage(p, n) => {
                    c.rename_page(p, &n);
                    Ok(())
                }
                Intent::ResizePage(p, r, col) => {
                    c.resize_page(p, r, col).map_err(|e| e.to_string())
                }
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
                Intent::Retarget(_) => {
                    if let Prepared::Moves(m) = prepared {
                        c.retarget_prepared(m);
                    }
                    Ok(())
                }
                Intent::Converted(done) => {
                    if let Prepared::Moves(m) = prepared {
                        c.apply_conversions_prepared(&done, m);
                    }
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
                            });
                        }
                        _ => self.prompts.error = Some("Could not create the session.".into()),
                    }
                    continue;
                }
                Intent::SaveAsWith(p, _) => match match prepared {
                    Prepared::SaveAs(r) => match *r {
                        Ok(done) => Ok(c.finish_save_as_encoded(done)),
                        Err(e) => Err(e),
                    },
                    _ => Err(ControlError::Invalid("not prepared".into())),
                } {
                    Ok(bytes) => {
                        let then_remove = recovery_dir()
                            .map(|d| d.join(format!("Untitled-{}.bubble", self.session_id)))
                            .into_iter()
                            .collect();
                        drop(c);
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
                        self.after_save = None;
                        Err(e.to_string())
                    }
                },
                Intent::RestoreBackup(file) => {
                    drop(c);
                    match prepared {
                        Prepared::Restore(Ok((project, found))) => {
                            self.remember_for_revert();
                            self.loading_since = Some(Instant::now());
                            let mut c = self.lock();
                            let path = c.path().map(Path::to_path_buf);
                            // Its files were looked up on the helper thread.
                            c.use_resolved(found);
                            c.replace_project(*project, path);
                            c.set_dirty();
                            drop(c);
                            self.select = Some(None);
                            crate::log::info(&format!("restored {}", file.display()));
                        }
                        Prepared::Restore(Err(e)) => {
                            self.prompts.error =
                                Some(format!("Could not restore that backup:\n{e}"));
                        }
                        _ => {
                            self.prompts.error =
                                Some("Could not restore that backup:\nnot prepared".into());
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
                    c.undo();
                    Ok(())
                }
                Intent::CloseSession => {
                    // Changes were saved or given up: their autosaves go too.
                    let files = self.autosave_files(&c);
                    self.writer.submit(WriteJob::Remove(files));
                    c.replace_project(Controller::new_project("Untitled"), None);
                    self.select = Some(None);
                    self.saved_at = None;
                    self.prefs.last_project = None;
                    reopen_prefs = true;
                    crate::log::info("session closed");
                    Ok(())
                }
                Intent::Redo => {
                    c.redo();
                    Ok(())
                }
                Intent::Paste(p, r, col, clip) => {
                    if let Some(id) = c.paste_cart(p, r, col, &clip) {
                        self.select = Some(Some(id));
                    }
                    Ok(())
                }
                Intent::PasteAttrs(from, targets, what) => {
                    c.paste_attributes(&from, &targets, what);
                    Ok(())
                }
                Intent::Save => match c.begin_save_shared() {
                    Ok((path, project)) => {
                        let then_remove = self.autosave_files(&c);
                        let backups = crate::backups::folder(project.id);
                        // Turned into text with the lock let go (as autosave is): a
                        // large session takes a while, and a trigger must not wait.
                        drop(c);
                        let bytes = match Controller::encode_snapshot(&project) {
                            Ok(b) => b,
                            Err(e) => {
                                // Not saved after all: the session is unsaved again.
                                self.lock().save_finished(&path, false);
                                self.after_save = None;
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
                        self.writer.submit(WriteJob::Session {
                            path,
                            bytes,
                            then_remove,
                        });
                        continue;
                    }
                    Err(e) => {
                        self.after_save = None;
                        Err(e.to_string())
                    }
                },
            };
            drop(c);
            if let Err(e) = result {
                self.prompts.error = Some(e);
            }
        }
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
        // Copied after the lock is let go.
        let project = Project::clone(&project);
        self.revert = Some(Revert {
            project,
            path,
            dirty,
            saved_at: self.saved_at,
            last_project: self.prefs.last_project.clone(),
        });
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
        if self.job.as_ref().is_some_and(|j| j.control.in_bytes) {
            self.cancel_job();
        } else if self.opening.take().is_some() {
            crate::log::info("cancelled opening a session");
        } else if let Some(r) = self.revert.take() {
            crate::log::info("cancelled loading a session; going back");
            self.loading_since = Some(Instant::now());
            self.reverting = true;
            let mut c = self.lock();
            c.replace_project(r.project, r.path);
            if r.dirty {
                c.set_dirty();
            }
            drop(c);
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
    }

    pub fn poll_open(&mut self) {
        let Some((path, startup, rx)) = &self.opening else {
            return;
        };
        let Ok(result) = rx.try_recv() else { return };
        let (path, startup) = (path.clone(), *startup);
        self.opening = None;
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
                self.remember_for_revert();
                {
                    let mut c = self.lock();
                    c.use_resolved(found);
                    c.replace_project(project, Some(path.clone()));
                }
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
        // A write that hangs (network or cloud folder, a lock) is said so on the status
        // line, without an alert in the middle of a show. Saves and autosaves share a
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
        let target = match c.path() {
            Some(p) => Some(autosave_path(p)),
            None => recovery_dir().map(|d| d.join(format!("Untitled-{}.bubble", self.session_id))),
        };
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

    /// Looks for unsaved work left by a previous session.
    pub fn find_recoverable(&mut self) {
        let mut found = Vec::new();
        // The lock is let go before the disk is asked anything.
        let session = self.lock().path().map(|p| p.to_path_buf());
        if let Some(p) = session {
            let a = autosave_path(&p);
            // Any autosave still there is offered, whether or not it is newer than the
            // session file. A Save removes the autosaves it replaced (and only those:
            // see `WriteJob::RemoveOlder`), so one that is left holds edits the saved
            // file does not, such as those made while a slow Save was under way, which
            // land in a file older than the session file. (The one risk is a leftover
            // of a Save that was cut short before it could remove it: the choice then
            // is Restore or Discard, and nothing is lost either way.)
            if a.is_file() {
                found.push((a, Some(p)));
            }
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
        self.prompts.recover = found;
    }

    pub fn save_or_save_as(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if snap.path.is_some() {
            intents.push(Intent::Save);
        } else {
            self.begin_new_session(String::new(), AfterCreate::SaveAs);
        }
    }

    /// Turns finished file dialogs into intents.
    pub fn file_results(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        for (purpose, paths) in self.files.poll() {
            if paths.is_empty() {
                // Cancelled: an agreed change ends with its panel.
                if matches!(purpose, Purpose::Open) {
                    self.change_agreed = false;
                }
                continue;
            }
            match purpose {
                Purpose::Assign { page, row, col, .. } => {
                    self.assign_into_session(page, row, col, paths)
                }
                Purpose::Relink(a) => intents.push(Intent::Relink(a, paths[0].clone())),
                Purpose::Open => self.open_any(paths[0].clone(), snap, intents),
                Purpose::ChooseFolder => self.set_session_location(paths[0].clone()),
            }
        }
    }

    /// Leaving the open session (close, new, open, import as a new session, restore a
    /// backup) is always asked about first: the save question when there are changes,
    /// otherwise "Close …?". Nothing open, or a change already agreed (a file chosen in
    /// the Open panel that followed the question), goes ahead.
    pub fn request(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if std::mem::take(&mut self.change_agreed) {
            self.perform(a, intents);
        } else if snap.dirty {
            self.prompts.confirm_discard = Some(a);
        } else if session_open(snap) {
            self.prompts.confirm_change = Some(a);
        } else {
            self.perform(a, intents);
        }
    }

    /// Ends an agreed change that did not happen (its file was imported into the
    /// session instead, or the question that followed was cancelled).
    pub fn end_change(&mut self) {
        self.change_agreed = false;
    }

    /// As [`request`](Self::request), for a change the person has just chosen in a
    /// question of its own (Import ▸ New session): only unsaved changes are asked about.
    pub fn request_chosen(&mut self, a: PendingAction, snap: &Snapshot, intents: &mut Vec<Intent>) {
        if snap.dirty && !std::mem::take(&mut self.change_agreed) {
            self.prompts.confirm_discard = Some(a);
        } else {
            self.perform(a, intents);
        }
    }

    pub fn perform(&mut self, a: PendingAction, intents: &mut Vec<Intent>) {
        match a {
            PendingAction::New => self.begin_new_session(String::new(), AfterCreate::Empty),
            PendingAction::Open(p) => intents.push(Intent::Open(p)),
            PendingAction::Import(p) => {
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().trim_start_matches('~').to_string())
                    .unwrap_or_default();
                self.begin_new_session(stem, AfterCreate::Import(p));
            }
            PendingAction::Close => intents.push(Intent::CloseSession),
            PendingAction::Restore(p) => intents.push(Intent::RestoreBackup(p)),
            PendingAction::Browse => {
                self.change_agreed = true;
                self.files.request(Purpose::Open);
            }
        }
    }

}

/// A session is open, or carts are on the wall (an untitled session).
fn session_open(snap: &Snapshot) -> bool {
    snap.path.is_some() || snap.project.carts().next().is_some()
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
    use super::*;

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
        (Core::new(Arc::new(|| {})), tempfile::tempdir().unwrap())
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
        core.after_save = Some(AfterSave::Quit);
        core.apply(vec![Intent::AssignFiles(0, 0, 0, vec![file]), Intent::Save]);
        assert_eq!(core.waiting.len(), 1);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "a later save would quit");
        assert!(core.prompts.error.is_some(), "the user was not told");
        assert!(!core.has_unapplied_work());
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
        core.after_save = Some(AfterSave::Quit);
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
        core.after_save = Some(AfterSave::Quit);
        core.apply(vec![
            Intent::AssignFiles(0, 0, 0, vec![file]),
            Intent::AddPage,
        ]);
        core.lock()
            .replace_project(Controller::new_project("Other"), None);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none());
        assert!(core.prompts.error.is_some());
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
        core.apply(vec![
            Intent::AssignFiles(0, 3, 5, vec![wav.clone()]),
            Intent::AddPage,
            Intent::RenamePage(pages, "first".into()),
            Intent::AddPage,
            Intent::RenamePage(pages + 1, "second".into()),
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
            assert_eq!(p.pages[pages].name, "first");
            assert_eq!(p.pages[pages + 1].name, "second");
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

    /// Runs a Save As through the real intent path (disk check on a helper thread, then
    /// the write on the writer's thread) and takes the result.
    fn save_as_through_core(core: &mut Core, file: &Path, moves: Vec<(Uuid, PathBuf)>) {
        core.apply(vec![Intent::SaveAsWith(file.to_path_buf(), moves)]);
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
            core.after_save = Some(AfterSave::Quit);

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
            core.after_save = Some(AfterSave::Quit);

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
            core.after_save = Some(AfterSave::Quit);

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
    fn an_edit_made_before_a_new_session_opens_is_dropped_and_said() {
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
        assert_eq!(core.lock().project().name, "Ordered");
        assert_eq!(page_count(&core), fresh, "the edit landed in the new session");
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("edit was not done"), "said: {said}");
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
                .error
                .as_deref()
                .is_some_and(|e| e.contains("session changed"))
        );
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn save_and_quit_does_not_go_on_when_a_new_session_was_given_up_on() {
        let (mut core, dir) = core();
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        core.after_save = Some(AfterSave::Quit);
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

    /// Opens a session saved at `dir/a.bubble` that has been edited since a backup of it
    /// was kept (one page more). Returns the backup's file and its page count.
    fn session_with_a_backup(core: &mut Core, dir: &Path) -> (PathBuf, usize) {
        core.apply(vec![Intent::AddPage]);
        let backup = dir.join("backup.bubble");
        let mut kept = Project::clone(&core.lock().project_shared());
        bubble_project::io::save(&mut kept, &backup).unwrap();
        let kept_pages = kept.pages.len();
        let at = dir.join("a.bubble");
        let mut live = kept.clone();
        bubble_project::io::save(&mut live, &at).unwrap();
        core.lock().replace_project(live, Some(at));
        core.apply(vec![Intent::AddPage]);
        assert_eq!(page_count(core), kept_pages + 1);
        (backup, kept_pages)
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
        let broken = dir.path().join("broken.bubble");
        std::fs::write(&broken, b"this is not a session").unwrap();
        core.apply(vec![Intent::RestoreBackup(broken)]);
        core.settle(Duration::from_secs(5));
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.starts_with("Could not restore that backup:"), "said: {said}");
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
                .error
                .as_deref()
                .is_some_and(|e| e.contains("session changed"))
        );
        assert!(!core.has_unapplied_work());
    }

    #[test]
    fn an_edit_queued_behind_a_restore_is_dropped_and_a_given_up_one_stops_a_quit() {
        let (mut core, dir) = core();
        let (backup, kept_pages) = session_with_a_backup(&mut core, dir.path());
        core.prepare_delay = Duration::from_millis(150);
        core.apply(vec![Intent::RestoreBackup(backup.clone()), Intent::AddPage]);
        assert_eq!(core.waiting.len(), 1);
        core.settle(Duration::from_secs(5));
        // The backup is in, and the edit made for the session before it is not applied.
        assert_eq!(page_count(&core), kept_pages, "the edit landed in the restored session");
        let said = core.prompts.error.clone().unwrap_or_default();
        assert!(said.contains("edit was not done"), "said: {said}");
        core.prompts.error = None;
        // Given up on: the quit that waited on it does not go ahead.
        core.prepare_give_up = Duration::from_millis(50);
        core.prepare_delay = Duration::from_millis(500);
        core.after_save = Some(AfterSave::Quit);
        core.apply(vec![Intent::RestoreBackup(backup)]);
        core.settle(Duration::from_secs(5));
        assert!(core.after_save.is_none(), "the app would quit");
        assert!(!core.has_unapplied_work());
    }
}
