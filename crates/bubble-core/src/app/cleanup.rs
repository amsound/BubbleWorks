//! Session Settings ▸ General ▸ "Unused audio files": the audio files in the session's
//! Audio folder that nothing uses, and moving them to the Recycle Bin when asked.
//!
//! Kept light and away from the audio: the interface thread only takes shared copies
//! of the session's states (no copying, no disk), and a helper thread does the
//! reading, only while Session Settings is open. Nothing here touches the engine.
//!
//! A file counts as used when any of these names it: the session now, every state
//! undo or redo could bring back, the cart or page on the clipboard, the saved
//! session file, its autosaves and its backups (D-89), and any other session in the same
//! folder with its autosaves and backups (it shares the Audio folder). Files are matched by name, as the file finder finds
//! them, so anything it could pick up again is kept. Only files directly inside the
//! Audio folder, with an audio extension, are ever counted or moved.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use bubble_project::io::LoadError;
use bubble_project::names::loosely;
use bubble_project::session::AUDIO_DIR;
use bubble_project::{AssetRef, Project};
use jiff::civil::DateTime;
use uuid::Uuid;

use super::Core;
use crate::autosave::autosave_path;
use crate::dialogs::AUDIO_EXTS;
use crate::log::info as log_info;

/// After an edit, how long the session must stay still before counting again.
const SETTLE: Duration = Duration::from_millis(800);

/// How long to wait before asking for a thread again when the system had none.
const THREAD_AGAIN: Duration = Duration::from_secs(1);

/// The unused files found, with their sizes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unused {
    pub files: Vec<(PathBuf, u64)>,
    pub bytes: u64,
    /// How many more only a backup uses. They stay, until that backup has made room for
    /// newer ones.
    pub for_backups: usize,
}

/// What Session Settings shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnusedState {
    Counting,
    Counted(Unused),
    /// The count could not be made safely (a session or backup could not be read), so
    /// nothing is offered.
    Failed(String),
}

/// How the session stood when counted: a change means counting again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stand {
    edits: u64,
    project: usize,
    kept: usize,
    path: Option<PathBuf>,
    clip: Vec<String>,
}

/// What the helper thread needs: shared, never copied on the interface thread.
struct Input {
    dir: PathBuf,
    kept: Vec<Arc<Project>>,
    clip: Vec<String>,
    saved: Option<PathBuf>,
    /// Where the backups of all sessions are.
    backups: Option<PathBuf>,
}

#[derive(Default)]
pub struct Cleanup {
    /// None while Session Settings is closed.
    pub state: Option<UnusedState>,
    counted: Option<Stand>,
    seen: Option<(Stand, Instant)>,
    counting: Option<(Stand, Receiver<Result<Unused, String>>)>,
    moving: Option<Receiver<Result<String, String>>>,
    /// Set while the helper thread moves files: a job (copying or converting files
    /// into the session) waits for it before it starts on the disk.
    pub(crate) gate: Arc<AtomicBool>,
    /// When the system had no thread for the last count.
    refused: Option<Instant>,
    /// For tests: there are no threads, and how often one was asked for.
    #[cfg(test)]
    pub(crate) no_threads: Option<std::cell::Cell<u32>>,
}

/// Lets jobs go on once the move is over, however it ends.
struct Open(Arc<AtomicBool>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Cleanup {
    /// Files are being moved to the Recycle Bin.
    pub fn moving(&self) -> bool {
        self.moving.is_some()
    }

    /// [`helper`], for tests also with no thread to be had.
    fn helper<T: Send + 'static>(
        &self,
        name: &str,
        wake: Arc<dyn Fn() + Send + Sync>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<Receiver<T>> {
        #[cfg(test)]
        if let Some(asked) = &self.no_threads {
            asked.set(asked.get() + 1);
            return None;
        }
        helper(name, wake, work)
    }

    /// For tests: a move under way until the sender answers.
    #[cfg(test)]
    pub(crate) fn pretend_moving(&mut self) -> std::sync::mpsc::Sender<Result<String, String>> {
        let (tx, rx) = channel();
        self.moving = Some(rx);
        tx
    }
}

impl Core {
    /// Keeps the unused-files count up to date while Session Settings is `open`;
    /// forgets it when closed. Returns true when what is shown changed.
    pub fn poll_unused(&mut self, open: bool) -> bool {
        let before = self.cleanup.state.clone();
        // (A thread that stopped short is over too: files added wait for it.)
        if let Some(r) = self.cleanup.moving.as_ref().and_then(|rx| {
            answer(rx, || {
                format!(
                    "Something went wrong while the unused audio files were moved to the \
                     {BIN}. Those not moved were left where they are."
                )
            })
        }) {
            self.cleanup.moving = None;
            self.cleanup.counted = None;
            match r {
                Ok(done) => log_info(&done),
                Err(e) => {
                    log_info(&format!("unused audio files: {e}"));
                    self.prompts.error = Some(e);
                }
            }
        }
        if !open {
            // A count still running finishes on its own; its answer is dropped.
            let moving = self.cleanup.moving.take();
            let gate = self.cleanup.gate.clone();
            self.cleanup = Cleanup { moving, gate, ..Cleanup::default() };
            return before.is_some();
        }
        if let Some((stand, rx)) = &self.cleanup.counting
            && let Some(r) = answer(rx, || "Could not count the unused audio files".into())
        {
            let stand = stand.clone();
            self.cleanup.counting = None;
            self.cleanup.counted = Some(stand);
            self.cleanup.state = Some(match r {
                Ok(u) => UnusedState::Counted(u),
                Err(e) => UnusedState::Failed(e),
            });
        }
        // A job or an opening adds files the session takes only when it finishes (a
        // conversion's new WAVs): never count, or move, part way through. Nor while files
        // copied in are looked at before their tiles have them.
        let busy = self.files_coming() || self.cleanup.moving.is_some();
        if busy {
            // Counted again after it, even if the session has not changed by then.
            self.cleanup.counting = None;
            self.cleanup.counted = None;
        }
        let Some((stand, input)) = self.unused_input() else {
            self.cleanup.state = Some(UnusedState::Counted(Unused::default()));
            self.cleanup.counted = None;
            return before != self.cleanup.state;
        };
        let now = Instant::now();
        if self.cleanup.seen.as_ref().is_none_or(|(s, _)| *s != stand) {
            self.cleanup.seen = Some((stand.clone(), now));
        }
        let current = self.cleanup.counted.as_ref() == Some(&stand) && !busy;
        if !current {
            self.cleanup.state = Some(UnusedState::Counting);
            let settled = self.cleanup.counted.is_none()
                || self
                    .cleanup
                    .seen
                    .as_ref()
                    .is_some_and(|(_, at)| now.duration_since(*at) >= SETTLE);
            // The system may refuse a thread for a moment: not asked again at every frame.
            let refused = |at: Instant| now.duration_since(at) < THREAD_AGAIN;
            let free = self.cleanup.counting.is_none() && !self.cleanup.refused.is_some_and(refused);
            if !busy && settled && free {
                let wake = self.repaint.clone();
                self.cleanup.counting = self
                    .cleanup
                    .helper("unused-files", wake, move || count_unused(&input))
                    .map(|rx| (stand, rx));
                self.cleanup.refused = self.cleanup.counting.is_none().then_some(now);
            }
        }
        before != self.cleanup.state
    }

    /// Moves `files` (what the person was shown) to the Recycle Bin, on a helper
    /// thread. Only those still unused when counted again there are moved. Adding
    /// files waits until it is done (see `drain_waiting`). `owner` is the window
    /// any question Windows asks belongs to (an HWND; 0 for none).
    pub fn recycle_unused(&mut self, files: Vec<PathBuf>, owner: isize) {
        if self.files_coming() || self.cleanup.moving.is_some() {
            return;
        }
        let Some((_, input)) = self.unused_input() else {
            return;
        };
        self.cleanup.gate.store(true, Ordering::Release);
        let open = Open(self.cleanup.gate.clone());
        self.cleanup.moving = self.cleanup.helper("recycle-unused", self.repaint.clone(), move || {
            let _open = open;
            recycle_checked(&input, &files, owner)
        });
        if self.cleanup.moving.is_some() {
            self.cleanup.state = Some(UnusedState::Counting);
        }
    }

    /// Files may be in the session's folder that it does not have yet.
    fn files_coming(&self) -> bool {
        self.has_jobs()
            || self.has_unapplied_work()
            || self.opening.is_some()
            || self.looking_outside()
    }

    /// The session as it stands, and what counting needs; None for a session with no
    /// folder yet (never saved), which has no Audio folder.
    fn unused_input(&self) -> Option<(Stand, Input)> {
        let (mut kept, edits, path, dir) = {
            let c = self.lock();
            (c.projects_kept(), c.edit_count(), c.path().map(Path::to_path_buf), c.project_dir())
        };
        let dir = dir?;
        kept.extend(self.revert_projects().cloned());
        let mut clip: Vec<String> = Vec::new();
        let mut take = |a: &Option<AssetRef>| {
            if let Some(a) = a {
                clip.extend(names_of(a));
            }
        };
        if let Some(c) = &self.clipboard {
            take(&c.asset);
        }
        if let Some(p) = &self.page_clip {
            for (_, _, c) in &p.carts {
                take(&c.asset);
            }
        }
        let stand = Stand {
            edits,
            project: Arc::as_ptr(&kept[0]) as usize,
            kept: kept.len(),
            path: path.clone(),
            clip: clip.clone(),
        };
        let backups = crate::backups::root();
        Some((stand, Input { dir, kept, clip, saved: path, backups }))
    }
}

/// Wakes the interface once it goes.
struct Wake(Arc<dyn Fn() + Send + Sync>);

impl Drop for Wake {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Does `work` on a thread of its own and wakes the interface when it is over, also if it
/// stopped short: nothing else might, and its end would not be seen.
fn helper<T: Send + 'static>(
    name: &str,
    wake: Arc<dyn Fn() + Send + Sync>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<Receiver<T>> {
    let (tx, rx) = channel();
    let wake = Wake(wake);
    let run = move || {
        // Goes after `tx`, so that the end can be seen by then.
        let _wake = wake;
        let tx = tx;
        let _ = tx.send(work());
    };
    std::thread::Builder::new().name(name.into()).spawn(run).ok().map(|_| rx)
}

/// What a helper thread has answered; `stopped` if it ended without an answer.
fn answer<T>(
    rx: &Receiver<Result<T, String>>,
    stopped: impl Fn() -> String,
) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(r) => Some(r),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(stopped())),
    }
}

/// The names a file of this asset could have (as [`loosely`] spells them, so that a file
/// is kept when in doubt): its path's and its absolute hint's, as the file finder looks
/// for both.
fn names_of(a: &AssetRef) -> impl Iterator<Item = String> + '_ {
    std::iter::once(a.path.as_str())
        .chain(a.absolute_hint.as_ref().map(|h| h.path.as_str()))
        .map(|p| loosely(p.rsplit(['/', '\\']).next().unwrap_or(p)))
}

/// The names in use.
#[derive(Default)]
struct Names {
    used: HashSet<String>,
    /// Those the backups use.
    backups: HashSet<String>,
}

/// How often a file that cannot be read is tried, and how long after each other: it may be
/// being written, or held by an antivirus or OneDrive for a moment.
const TRIES: u32 = 6;
const TRY_AGAIN: Duration = Duration::from_millis(300);

/// The session in a file; none if the file has gone by now, or is a folder.
fn read(file: &Path) -> Result<Option<Project>, LoadError> {
    let mut tries = 1;
    loop {
        match bubble_project::io::load(file) {
            Ok(p) => return Ok(Some(p)),
            Err(LoadError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(_) if file.is_dir() => return Ok(None),
            Err(e) if tries == TRIES || matches!(e, LoadError::TooNew(_)) => return Err(e),
            Err(_) => std::thread::sleep(TRY_AGAIN),
        }
        tries += 1;
    }
}

/// What is in a folder. Nothing is left out: what could not be read may name a file.
fn list(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    std::fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect()
}

fn not_looked(dir: &Path, e: std::io::Error) -> String {
    format!("Could not look in {}:\n{e}", dir.display())
}

/// Every name the session's states, its clipboard, the session files in its folder and
/// their backups use. Fails rather than guess when one of them cannot be read.
fn used_names(input: &Input) -> Result<Names, String> {
    let mut names = Names {
        used: input.clip.iter().cloned().collect(),
        ..Names::default()
    };
    let add = |to: &mut HashSet<String>, p: &Project| to.extend(p.assets.iter().flat_map(names_of));
    // The sessions whose backups count: what to call them, but for the one open.
    let mut sessions: BTreeMap<Uuid, Option<String>> = BTreeMap::new();
    for p in &input.kept {
        add(&mut names.used, p);
        sessions.insert(p.id, None);
    }
    let not_read = |f: &Path, e| format!("Could not read {}:\n{e}", f.display());
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(s) = &input.saved {
        files.push(s.clone());
        files.push(autosave_path(s));
    }
    // Other sessions saved in this folder share its Audio folder.
    for p in list(&input.dir).map_err(|e| not_looked(&input.dir, e))? {
        let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let ext = bubble_project::io::EXTENSION;
        // What macOS keeps beside a file on a disk of another kind (exFAT, a share): it has
        // the file's name, and is no session.
        if name.starts_with("._") {
            continue;
        }
        let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
        if name.ends_with(&format!(".{ext}")) || base.ends_with(&format!(".{ext}.autosave")) {
            files.push(p);
        } else if name.ends_with(&format!(".{ext}.bak")) {
            // The version before the last save, which every save leaves beside the file.
            if let Some(old) = read(&p).map_err(|e| not_read(&p, e))? {
                add(&mut names.backups, &old);
            }
        }
    }
    files.sort();
    files.dedup();
    for f in files {
        if let Some(p) = read(&f).map_err(|e| not_read(&f, e))? {
            add(&mut names.used, &p);
            sessions.entry(p.id).or_insert(Some(p.name));
        }
    }
    let Some(backups) = &input.backups else {
        return Ok(names);
    };
    for (id, session) in sessions {
        let dir = backups.join(id.to_string());
        let files = match list(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            files => files.map_err(|e| not_looked(&dir, e))?,
        };
        for f in files {
            let Some(time) = crate::backups::time_of(&f) else { continue };
            // One that went meanwhile, to make room for a newer one, is not restored.
            match read(&f) {
                Ok(p) => p.iter().for_each(|p| add(&mut names.backups, p)),
                Err(e) => {
                    log_info(&format!("unused audio files: {}: {e}", f.display()));
                    return Err(backup_not_read(session.as_deref(), time, &e));
                }
            }
        }
    }
    Ok(names)
}

/// What is said when a backup cannot tell which files it uses.
fn backup_not_read(session: Option<&str>, time: DateTime, e: &LoadError) -> String {
    let of = session.map_or(String::new(), |s| format!(" of \u{201c}{s}\u{201d}"));
    let from = crate::backups::label(time, jiff::Zoned::now().date());
    match e {
        LoadError::TooNew(_) => format!("The backup{of} from {from} needs a newer BubbleWorks"),
        e => format!("Could not read the backup{of} from {from}:\n{e}"),
    }
}

/// The audio files directly inside the Audio folder that no name in use matches.
fn count_unused(input: &Input) -> Result<Unused, String> {
    let names = used_names(input)?;
    let audio = input.dir.join(AUDIO_DIR);
    let mut u = Unused::default();
    let entries = match list(&audio) {
        // No Audio folder: nothing to clean up.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(u),
        entries => entries.map_err(|e| not_looked(&audio, e))?,
    };
    for path in entries {
        // (Not what a link leads to.)
        let Ok(meta) = path.symlink_metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let ext = Path::new(&name)
            .extension()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !AUDIO_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let name = loosely(&name);
        if names.used.contains(&name) {
            continue;
        }
        if names.backups.contains(&name) {
            u.for_backups += 1;
            continue;
        }
        u.bytes += meta.len();
        u.files.push((path, meta.len()));
    }
    u.files.sort_by_key(|(p, _)| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    Ok(u)
}

/// Counts again, then moves only those of `asked` still unused.
fn recycle_checked(input: &Input, asked: &[PathBuf], owner: isize) -> Result<String, String> {
    let now = count_unused(input)
        .map_err(|e| format!("{e}\n\nThe unused audio files were left where they are."))?;
    let still: HashSet<&PathBuf> = now.files.iter().map(|(p, _)| p).collect();
    let files: Vec<PathBuf> = asked.iter().filter(|p| still.contains(p)).cloned().collect();
    if files.is_empty() {
        return Ok("unused audio files: none left to move".into());
    }
    let audio = input.dir.join(AUDIO_DIR);
    recycle(&audio, &files, owner)?;
    let left = files.iter().filter(|p| p.exists()).count();
    let moved = files.len() - left;
    if left > 0 {
        return Err(format!(
            "{moved} of {} unused audio files were moved to the {BIN}; {left} could \
             not be moved and were left where they are.",
            files.len()
        ));
    }
    Ok(format!("unused audio files: moved {moved} to the {BIN} from {}", audio.display()))
}

/// Moves files to the Recycle Bin, never deleting them outright. Only on a fixed
/// drive: a network or removable drive has no Recycle Bin, so the files are left.
#[cfg(windows)]
fn recycle(folder: &Path, files: &[PathBuf], owner: isize) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    const DRIVE_FIXED: u32 = 3;
    // Windows deletes outright, ignoring "allow undo", any path that is not a full
    // one (a session opened as "Shows\Show.bubble" from a console has relative
    // paths): only full paths in the plain form it understands are passed.
    let full = |p: &Path| -> Option<PathBuf> {
        let a = std::path::absolute(p).ok()?;
        let s = a.to_string_lossy();
        (a.is_absolute() && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\")).then_some(a)
    };
    let refused = || {
        format!(
            "The unused audio files were left where they are: BubbleWorks could not be \
             sure of their full paths in {}.",
            folder.display()
        )
    };
    let folder = full(folder).ok_or_else(refused)?;
    let files: Vec<PathBuf> = files.iter().map(|f| full(f)).collect::<Option<_>>().ok_or_else(refused)?;
    // The shell's file operations may use COM; this helper thread has it to itself.
    // SAFETY: called once on this thread before any COM use; a failure just leaves
    // COM as it was.
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let mut root = [0u16; 512];
    // SAFETY: a NUL-ended path and a buffer of the length given.
    let ok = unsafe {
        GetVolumePathNameW(wide(&folder).as_ptr(), root.as_mut_ptr(), root.len() as u32)
    };
    // SAFETY: `root` is NUL-ended (zeroed, and filled by the call above).
    let kind = if ok != 0 { unsafe { GetDriveTypeW(root.as_ptr()) } } else { 0 };
    if kind != DRIVE_FIXED {
        return Err(format!(
            "The unused audio files were left where they are: {} is on a network or \
             removable drive, which has no Recycle Bin.",
            folder.display()
        ));
    }
    // Double-NUL-ended list of full paths.
    let mut from: Vec<u16> = Vec::new();
    for f in &files {
        from.extend(f.as_os_str().encode_wide());
        from.push(0);
    }
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        // Its question (only if a file can't go to the Recycle Bin) belongs to
        // BubbleWorks' window, so it is never hidden behind it.
        hwnd: owner as _,
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        // Recycle; ask nothing, except (FOF_WANTNUKEWARNING) when a file could only be
        // deleted outright (too big for the Recycle Bin): Windows then asks first.
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI
            | FOF_WANTNUKEWARNING) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: the struct points at `from`, which outlives the call.
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 && op.fAnyOperationsAborted == 0 {
        // The files still there are reported by the caller.
        log_info(&format!("unused audio files: SHFileOperation returned {r:#x}"));
    }
    Ok(())
}

/// What the place deleted files go is called (the owner's choice on a Mac: Bin, as
/// macOS names it in British English).
const BIN: &str = if cfg!(target_os = "macos") { "Bin" } else { "Recycle Bin" };

/// Moves files to the Bin (the system's Trash), never deleting them outright, as the
/// Finder does: each can be put back from there. A volume with no Bin (some network
/// shares) refuses, and the file stays where it is (the caller reports what is left).
#[cfg(target_os = "macos")]
fn recycle(folder: &Path, files: &[PathBuf], _owner: isize) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let fm = NSFileManager::defaultManager();
    let mut first_error = None;
    for f in files {
        let Some(path) = std::path::absolute(f).ok().and_then(|a| a.to_str().map(String::from))
        else {
            continue;
        };
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path));
        if let Err(e) = fm.trashItemAtURL_resultingItemURL_error(&url, None) {
            first_error.get_or_insert_with(|| e.localizedDescription().to_string());
        }
    }
    if let Some(e) = first_error {
        log_info(&format!(
            "unused audio files: the Bin refused some in {}: {e}",
            folder.display()
        ));
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn recycle(_folder: &Path, _files: &[PathBuf], _owner: isize) -> Result<(), String> {
    Err("Moving files to the Bin is not available on this computer yet.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bubble_project::Project;

    fn asset(path: &str) -> AssetRef {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4(),
            "path": path,
        }))
        .unwrap()
    }

    fn project_with(paths: &[&str]) -> Project {
        let mut p = Project::new("Show");
        p.assets = paths.iter().map(|s| asset(s)).collect();
        p
    }

    fn names(u: &Unused) -> Vec<String> {
        u.files
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn files_only_an_autosave_uses_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::create_dir_all(&audio).unwrap();
        for f in ["One.wav", "Two.wav", "Free.wav"] {
            std::fs::write(audio.join(f), b"x").unwrap();
        }
        for (name, f) in [("autosave", "One"), ("autosave2", "Two")] {
            let p = project_with(&[&format!("Audio/{f}.wav")]);
            let at = dir.path().join(format!("Show.bubble.{name}"));
            std::fs::write(at, bubble_project::io::to_json_string(&p)).unwrap();
        }
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![],
            clip: vec![],
            saved: None,
            backups: None,
        };
        assert_eq!(names(&count_unused(&input).unwrap()), ["Free.wav"]);
    }

    #[test]
    fn only_audio_files_nothing_uses_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::create_dir_all(audio.join("Sub")).unwrap();
        for f in ["Used.wav", "Unused.wav", "Old (2).WAV", "notes.txt", ".hidden.wav"] {
            std::fs::write(audio.join(f), b"12345").unwrap();
        }
        std::fs::write(audio.join("Sub").join("Deep.wav"), b"x").unwrap();
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![Arc::new(project_with(&["Audio/used.wav"]))],
            clip: vec![],
            saved: None,
            backups: None,
        };
        let u = count_unused(&input).unwrap();
        assert_eq!(names(&u), ["Old (2).WAV", "Unused.wav"]);
        assert_eq!(u.bytes, 10);
    }

    /// "é" as one character and as "e" with an accent: one file on a Mac. On Windows they
    /// are two, and both are kept.
    #[test]
    fn a_used_file_is_kept_however_its_accents_are_written() {
        let (one, two) = ("Caf\u{e9}.wav", "Cafe\u{301}.wav");
        for (on_disk, named) in [(one, two), (two, one)] {
            let dir = tempfile::tempdir().unwrap();
            let (input, own) = show(dir.path());
            let audio = dir.path().join(AUDIO_DIR);
            std::fs::write(audio.join(on_disk), b"x").unwrap();
            // The tile does play it.
            #[cfg(target_os = "macos")]
            assert!(audio.join(named).is_file());
            let path = format!("Audio/{named}");
            let tile = Input { kept: vec![Arc::new(project_with(&[&path]))], ..input };
            assert_eq!(names(&count_unused(&tile).unwrap()), ["Free.wav", "One.wav"]);
            let r = recycle_checked(&tile, &[audio.join(on_disk)], 0).unwrap();
            assert!(r.contains("none left") && audio.join(on_disk).exists(), "{r}");
            // Or only a backup.
            let kept = vec![Arc::new(Project { id: own_id(&own), ..Project::new("Show") })];
            std::fs::write(own.join("2026-04-13 11-27-05.bubble"), json(&[&path])).unwrap();
            let u = count_unused(&Input { kept, ..tile }).unwrap();
            assert_eq!((names(&u).len(), u.for_backups), (2, 1));
        }
    }

    fn own_id(backups: &Path) -> Uuid {
        backups.file_name().unwrap().to_str().unwrap().parse().unwrap()
    }

    #[test]
    fn files_undo_the_clipboard_or_a_saved_session_use_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::create_dir_all(&audio).unwrap();
        for f in ["Now.wav", "Undo.wav", "Clip.wav", "Saved.wav", "Other.wav", "Hint.wav", "Free.wav"] {
            std::fs::write(audio.join(f), b"x").unwrap();
        }
        // The session file as saved names Saved.wav; the session now does not.
        let saved = dir.path().join("Show.bubble");
        bubble_project::io::save(&mut project_with(&["Audio/Saved.wav"]), &saved).unwrap();
        // Another session in the same folder shares the Audio folder.
        bubble_project::io::save(
            &mut project_with(&["Audio/Other.wav"]),
            &dir.path().join("Copy of Show.bubble"),
        )
        .unwrap();
        let mut hinted = project_with(&["Somewhere/Else.wav"]);
        hinted.assets[0].absolute_hint = serde_json::from_value(serde_json::json!({
            "platform": "windows", "path": "C:\\Show\\Audio\\Hint.wav"
        }))
        .ok();
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![
                Arc::new(project_with(&["Audio/Now.wav"])),
                Arc::new(project_with(&["Audio/Undo.wav"])),
                Arc::new(hinted),
            ],
            clip: vec!["clip.wav".into()],
            saved: Some(saved),
            backups: None,
        };
        let u = count_unused(&input).unwrap();
        assert_eq!(names(&u), ["Free.wav"]);
    }

    #[test]
    fn a_session_file_that_cannot_be_read_stops_the_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(AUDIO_DIR)).unwrap();
        std::fs::write(dir.path().join(AUDIO_DIR).join("A.wav"), b"x").unwrap();
        std::fs::write(dir.path().join("Broken.bubble"), b"not a session").unwrap();
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![Arc::new(Project::new("Show"))],
            clip: vec![],
            saved: None,
            backups: None,
        };
        assert!(count_unused(&input).is_err());
    }

    #[test]
    fn a_helper_thread_that_stops_short_wakes_the_interface() {
        for stops in [false, true] {
            let (woken, wait) = channel();
            let rx = helper("test", Arc::new(move || woken.send(()).unwrap_or_default()), move || {
                if stops {
                    // (As a panic, without its message.)
                    std::panic::resume_unwind(Box::new("stopped"));
                }
                Ok(())
            })
            .unwrap();
            wait.recv_timeout(Duration::from_secs(20)).expect("not woken");
            assert_eq!(answer(&rx, || "stopped".into()).expect("not over").is_err(), stops);
        }
    }

    #[test]
    fn a_file_read_as_it_is_written_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = show(dir.path());
        let bak = dir.path().join("Show.bubble.bak");
        let whole = json(&["Audio/One.wav"]);
        std::fs::write(&bak, &whole[..whole.len() / 2]).unwrap();
        let counting = std::thread::spawn(move || count_unused(&input));
        std::thread::sleep(TRY_AGAIN / 2);
        assert!(!counting.is_finished(), "given up at once");
        std::fs::write(&bak, &whole).unwrap();
        let u = counting.join().unwrap().unwrap();
        assert_eq!((names(&u), u.for_backups), (vec!["Free.wav".into()], 1));
    }

    #[test]
    fn what_macos_keeps_beside_a_session_file_is_no_session() {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = show(dir.path());
        for f in ["._Show.bubble", "._Show.bubble.autosave", "._Show.bubble.bak"] {
            std::fs::write(dir.path().join(f), b"\0\x05\x16\x07").unwrap();
        }
        assert_eq!(names(&count_unused(&input).unwrap()).len(), 2);
    }

    #[test]
    fn an_audio_folder_that_cannot_be_listed_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = show(dir.path());
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::remove_dir_all(&audio).unwrap();
        assert_eq!(count_unused(&input), Ok(Unused::default()));
        std::fs::write(&audio, b"not a folder").unwrap();
        let e = count_unused(&input).unwrap_err();
        assert!(e.starts_with(&format!("Could not look in {}", audio.display())), "{e}");
    }

    /// A session "Show" with `One.wav` and `Free.wav` in its Audio folder, neither in use,
    /// and the folder of its backups.
    fn show(dir: &Path) -> (Input, PathBuf) {
        let audio = dir.join(AUDIO_DIR);
        std::fs::create_dir_all(&audio).unwrap();
        for f in ["One.wav", "Free.wav"] {
            std::fs::write(audio.join(f), b"x").unwrap();
        }
        let p = Project::new("Show");
        let backups = dir.join("Backups");
        let own = backups.join(p.id.to_string());
        std::fs::create_dir_all(&own).unwrap();
        let input = Input {
            dir: dir.to_path_buf(),
            kept: vec![Arc::new(p)],
            clip: vec![],
            saved: None,
            backups: Some(backups),
        };
        (input, own)
    }

    fn json(paths: &[&str]) -> String {
        bubble_project::io::to_json_string(&project_with(paths))
    }

    #[test]
    fn a_file_only_a_backup_uses_is_kept_until_the_backup_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (input, own) = show(dir.path());
        let backup = own.join("2026-04-13 11-27-05.bubble");
        std::fs::write(&backup, json(&["Audio/One.wav"])).unwrap();
        // Not a version: half written.
        std::fs::write(own.join(".2026-04-13 11-28-05.bubble.tmp"), b"{").unwrap();
        let u = count_unused(&input).unwrap();
        assert_eq!((names(&u), u.for_backups), (vec!["Free.wav".into()], 1));
        // Asked for all the same (a backup made since it was counted): not moved.
        let one = dir.path().join(AUDIO_DIR).join("One.wav");
        let r = recycle_checked(&input, std::slice::from_ref(&one), 0).unwrap();
        assert!(r.contains("none left") && one.exists(), "{r}");
        std::fs::remove_file(backup).unwrap();
        let u = count_unused(&input).unwrap();
        assert_eq!((names(&u).len(), u.for_backups), (2, 0));
    }

    #[test]
    fn the_backups_of_another_session_in_the_folder_count_too() {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = show(dir.path());
        let mut other = project_with(&[]);
        let theirs = input.backups.as_ref().unwrap().join(other.id.to_string());
        bubble_project::io::save(&mut other, &dir.path().join("Other.bubble")).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        let backup = theirs.join("2026-04-13 11-27-05.bubble");
        std::fs::write(&backup, json(&["Audio/One.wav"])).unwrap();
        assert_eq!(names(&count_unused(&input).unwrap()), ["Free.wav"]);
        // It is called by its name if it cannot be read.
        std::fs::write(&backup, b"{").unwrap();
        let e = count_unused(&input).unwrap_err();
        let first = e.lines().next().unwrap();
        assert!(first.starts_with("Could not read the backup of \u{201c}"), "{e}");
        assert!(first.contains("\u{201d} from 11:27 Mon 13 Apr"), "{e}");
    }

    #[test]
    fn the_version_kept_beside_the_session_file_counts_as_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = show(dir.path());
        std::fs::write(dir.path().join("Show.bubble.bak"), json(&["Audio/One.wav"])).unwrap();
        let u = count_unused(&input).unwrap();
        assert_eq!((names(&u), u.for_backups), (vec!["Free.wav".into()], 1));
    }

    #[test]
    fn a_backup_that_cannot_be_read_stops_the_count_and_says_which() {
        let dir = tempfile::tempdir().unwrap();
        let (input, own) = show(dir.path());
        let newer = json(&[]).replace("\"format_version\": 1", "\"format_version\": 99");
        assert!(newer.contains("99"));
        for (bytes, said) in [
            ("not a session", "Could not read the backup from 11:27 Mon 13 Apr"),
            (newer.as_str(), "The backup from 11:27 Mon 13 Apr"),
        ] {
            std::fs::write(own.join("2026-04-13 11-27-05.bubble"), bytes).unwrap();
            let e = count_unused(&input).unwrap_err();
            assert!(e.starts_with(said), "{e}");
            assert_eq!(e.ends_with("needs a newer BubbleWorks"), bytes == newer, "{e}");
            // Nor is anything moved that was counted before.
            let free = dir.path().join(AUDIO_DIR).join("Free.wav");
            let e = recycle_checked(&input, std::slice::from_ref(&free), 0).unwrap_err();
            assert!(e.ends_with("\n\nThe unused audio files were left where they are."), "{e}");
            assert!(free.exists());
        }
        // Its folder too: here a file is in its place.
        std::fs::remove_dir_all(&own).unwrap();
        std::fs::write(&own, b"").unwrap();
        assert!(count_unused(&input).unwrap_err().starts_with("Could not look in "));
    }

    #[test]
    fn a_file_used_again_before_the_move_is_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("Back.wav"), b"x").unwrap();
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![Arc::new(project_with(&["Audio/Back.wav"]))],
            clip: vec![],
            saved: None,
            backups: None,
        };
        let r = recycle_checked(&input, &[audio.join("Back.wav")], 0).unwrap();
        assert!(r.contains("none left"), "{r}");
        assert!(audio.join("Back.wav").exists());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn unused_files_go_to_the_recycle_bin_and_used_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join(AUDIO_DIR);
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("Keep.wav"), b"x").unwrap();
        std::fs::write(audio.join("Bubble test unused file.wav"), b"x").unwrap();
        let input = Input {
            dir: dir.path().to_path_buf(),
            kept: vec![Arc::new(project_with(&["Audio/Keep.wav"]))],
            clip: vec![],
            saved: None,
            backups: None,
        };
        let asked = [audio.join("Keep.wav"), audio.join("Bubble test unused file.wav")];
        let r = recycle_checked(&input, &asked, 0).unwrap();
        assert!(r.contains("moved 1"), "{r}");
        assert!(audio.join("Keep.wav").exists());
        assert!(!audio.join("Bubble test unused file.wav").exists());
    }
}
