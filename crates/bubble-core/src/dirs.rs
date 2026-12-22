//! Where Bubble keeps its preferences (config) and its logs, autosaves, backups and
//! crash reports (data).
//!
//! `BUBBLE_HOME` (a test aid) moves both under one folder, `config/` and `data/`, so a
//! test run (the graphics audit) starts clean and leaves the real ones alone.

use std::path::PathBuf;

fn home() -> Option<PathBuf> {
    std::env::var_os("BUBBLE_HOME").map(PathBuf::from)
}

/// Bubble's folders as the system places them. On a Mac they are named after the app's
/// bundle id (`~/Library/Application Support/app.bubbleworks.BubbleWorks`); Windows keeps
/// `Bubble\Bubble` (its path is made from the organisation and app names, so the Mac's
/// names would move it).
fn project() -> Option<directories::ProjectDirs> {
    #[cfg(target_os = "macos")]
    {
        static OLD_IN_USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let dirs = directories::ProjectDirs::from("app", "bubbleworks", "BubbleWorks")?;
        if *OLD_IN_USE.get_or_init(|| !move_old_mac_folder(dirs.data_dir())) {
            // An older copy is running from the old folder: this run uses it too, so a
            // second launch hands its file over to that copy as usual.
            return directories::ProjectDirs::from("app", "Bubble", "Bubble");
        }
        Some(dirs)
    }
    #[cfg(not(target_os = "macos"))]
    directories::ProjectDirs::from("app", "Bubble", "Bubble")
}

/// Releases up to 0.2.8 kept everything in `app.Bubble.Bubble`: moved once, whole, to
/// the new name, so preferences, recent sessions and autosaves come along. Nothing is
/// moved if the new folder already exists, or while an older copy is running.
/// Returns false only when the old folder is left because a copy is using it.
#[cfg(target_os = "macos")]
fn move_old_mac_folder(new: &std::path::Path) -> bool {
    let Some(parent) = new.parent() else { return true };
    let old = parent.join("app.Bubble.Bubble");
    if new.exists() || !old.is_dir() {
        return true;
    }
    // A 0.2.x copy still running holds its lock there: moving the folder from under it
    // would split the two (this copy would hand its file to a folder nobody watches).
    // Left for a later start.
    if let Ok(f) = std::fs::OpenOptions::new()
        .write(true)
        .open(old.join("instance.lock"))
    {
        match f.try_lock() {
            Ok(()) => {
                let _ = f.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => return false,
            Err(_) => {}
        }
    }
    // Logged once the log can be written (the log lives in this folder too).
    if let Err(e) = std::fs::rename(&old, new) {
        eprintln!("could not move {} to {}: {e}", old.display(), new.display());
    }
    true
}

/// The preferences folder.
pub fn config_dir() -> Option<PathBuf> {
    match home() {
        Some(h) => Some(h.join("config")),
        None => project().map(|d| d.config_dir().to_path_buf()),
    }
}

/// The folder for logs, autosaves, backups and crash reports.
pub fn data_dir() -> Option<PathBuf> {
    match home() {
        Some(h) => Some(h.join("data")),
        None => project().map(|d| d.data_dir().to_path_buf()),
    }
}
