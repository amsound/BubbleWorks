//! Session Settings ▸ General ▸ "Unused audio files": the audio files in the session's
//! Audio folder that nothing uses, and moving them to the Recycle Bin when asked.
//!
//! Kept light and away from the audio: the interface thread only takes shared copies
//! of the session's states (no copying, no disk), and a helper thread does the
//! reading, only while Session Settings is open. Nothing here touches the engine.
//!
//! A file counts as used when any of these names it: the session now, every state
//! undo or redo could bring back, the cart or page on the clipboard, the saved
//! session file and its autosave, and any other session file in the same folder (it
//! shares the Audio folder). Files are matched by name, as the file finder finds
//! them, so anything it could pick up again is kept. Only files directly inside the
//! Audio folder, with an audio extension, are ever counted or moved.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bubble_project::session::AUDIO_DIR;
use bubble_project::{AssetRef, Project};

use super::Core;
use crate::autosave::autosave_path;
use crate::dialogs::AUDIO_EXTS;
use crate::log::info as log_info;

/// After an edit, how long the session must stay still before counting again.
const SETTLE: Duration = Duration::from_millis(800);

/// The unused files found, with their sizes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unused {
    pub files: Vec<(PathBuf, u64)>,
    pub bytes: u64,
}

/// What Session Settings shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnusedState {
    Counting,
    Counted(Unused),
    /// The count could not be made safely (a session file could not be read), so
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
        if let Some(rx) = &self.cleanup.moving
            && let Ok(r) = rx.try_recv()
        {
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
            && let Ok(r) = rx.try_recv()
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
        // conversion's new WAVs): never count, or move, part way through.
        let busy = self.job.is_some() || self.opening.is_some() || self.cleanup.moving.is_some();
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
            if !busy && settled && self.cleanup.counting.is_none() {
                let (tx, rx) = channel();
                let wake = self.repaint.clone();
                let spawned = std::thread::Builder::new()
                    .name("unused-files".into())
                    .spawn(move || {
                        let _ = tx.send(count_unused(&input));
                        wake();
                    });
                if spawned.is_ok() {
                    self.cleanup.counting = Some((stand, rx));
                }
            }
        }
        before != self.cleanup.state
    }

    /// Moves `files` (what the person was shown) to the Recycle Bin, on a helper
    /// thread. Only those still unused when counted again there are moved. Adding
    /// files waits until it is done (see `drain_waiting`). `owner` is the window
    /// any question Windows asks belongs to (an HWND; 0 for none).
    pub fn recycle_unused(&mut self, files: Vec<PathBuf>, owner: isize) {
        if self.job.is_some() || self.opening.is_some() || self.cleanup.moving.is_some() {
            return;
        }
        let Some((_, input)) = self.unused_input() else {
            return;
        };
        let (tx, rx) = channel();
        let wake = self.repaint.clone();
        self.cleanup.gate.store(true, Ordering::Release);
        let open = Open(self.cleanup.gate.clone());
        let spawned = std::thread::Builder::new()
            .name("recycle-unused".into())
            .spawn(move || {
                let r = recycle_checked(&input, &files, owner);
                drop(open);
                let _ = tx.send(r);
                wake();
            });
        if spawned.is_ok() {
            self.cleanup.moving = Some(rx);
            self.cleanup.state = Some(UnusedState::Counting);
        }
    }

    /// The session as it stands, and what counting needs; None for a session with no
    /// folder yet (never saved), which has no Audio folder.
    fn unused_input(&self) -> Option<(Stand, Input)> {
        let (kept, edits, path, dir) = {
            let c = self.lock();
            (c.projects_kept(), c.edit_count(), c.path().map(Path::to_path_buf), c.project_dir())
        };
        let dir = dir?;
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
        Some((stand, Input { dir, kept, clip, saved: path }))
    }
}

/// The names (lower case) a file of this asset could have: its path's and its
/// absolute hint's, as the file finder looks for both.
fn names_of(a: &AssetRef) -> impl Iterator<Item = String> + '_ {
    std::iter::once(a.path.as_str())
        .chain(a.absolute_hint.as_ref().map(|h| h.path.as_str()))
        .map(file_name_lower)
}

fn file_name_lower(portable: &str) -> String {
    portable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(portable)
        .to_lowercase()
}

/// Every name the session's states, its clipboard, and the session files in its
/// folder use. Fails rather than guess when a session file cannot be read.
fn used_names(input: &Input) -> Result<HashSet<String>, String> {
    let mut used: HashSet<String> = input.clip.iter().cloned().collect();
    let mut add = |p: &Project| {
        for a in &p.assets {
            used.extend(names_of(a));
        }
    };
    for p in &input.kept {
        add(p);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(s) = &input.saved {
        files.push(s.clone());
        files.push(autosave_path(s));
    }
    // Other sessions saved in this folder share its Audio folder.
    let entries = std::fs::read_dir(&input.dir)
        .map_err(|e| format!("Could not look in {}:\n{e}", input.dir.display()))?;
    for e in entries.flatten() {
        let p = e.path();
        let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let ext = bubble_project::io::EXTENSION;
        if name.ends_with(&format!(".{ext}")) || name.ends_with(&format!(".{ext}.autosave")) {
            files.push(p);
        }
    }
    files.sort();
    files.dedup();
    for f in files {
        if !f.is_file() {
            continue;
        }
        let p = bubble_project::io::load(&f)
            .map_err(|e| format!("Could not read {}:\n{e}", f.display()))?;
        add(&p);
    }
    Ok(used)
}

/// The audio files directly inside the Audio folder that no name in use matches.
fn count_unused(input: &Input) -> Result<Unused, String> {
    let used = used_names(input)?;
    let audio = input.dir.join(AUDIO_DIR);
    let mut u = Unused::default();
    let Ok(entries) = std::fs::read_dir(&audio) else {
        // No Audio folder: nothing to clean up.
        return Ok(u);
    };
    for e in entries.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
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
        if used.contains(&name.to_lowercase()) {
            continue;
        }
        u.bytes += meta.len();
        u.files.push((e.path(), meta.len()));
    }
    u.files.sort_by_key(|(p, _)| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    Ok(u)
}

/// Counts again, then moves only those of `asked` still unused.
fn recycle_checked(input: &Input, asked: &[PathBuf], owner: isize) -> Result<String, String> {
    let now = count_unused(input)?;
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
        };
        let u = count_unused(&input).unwrap();
        assert_eq!(names(&u), ["Old (2).WAV", "Unused.wav"]);
        assert_eq!(u.bytes, 10);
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
        };
        assert!(count_unused(&input).is_err());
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
        };
        let asked = [audio.join("Keep.wav"), audio.join("Bubble test unused file.wav")];
        let r = recycle_checked(&input, &asked, 0).unwrap();
        assert!(r.contains("moved 1"), "{r}");
        assert!(audio.join("Keep.wav").exists());
        assert!(!audio.join("Bubble test unused file.wav").exists());
    }
}
