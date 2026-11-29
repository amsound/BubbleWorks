//! Where Bubble keeps its preferences (config) and its logs, autosaves, backups and
//! crash reports (data).
//!
//! `BUBBLE_HOME` (a test aid) moves both under one folder, `config/` and `data/`, so a
//! test run (the graphics audit) starts clean and leaves the real ones alone.

use std::path::PathBuf;

fn home() -> Option<PathBuf> {
    std::env::var_os("BUBBLE_HOME").map(PathBuf::from)
}

/// The preferences folder.
pub fn config_dir() -> Option<PathBuf> {
    match home() {
        Some(h) => Some(h.join("config")),
        None => directories::ProjectDirs::from("app", "Bubble", "Bubble")
            .map(|d| d.config_dir().to_path_buf()),
    }
}

/// The folder for logs, autosaves, backups and crash reports.
pub fn data_dir() -> Option<PathBuf> {
    match home() {
        Some(h) => Some(h.join("data")),
        None => directories::ProjectDirs::from("app", "Bubble", "Bubble")
            .map(|d| d.data_dir().to_path_buf()),
    }
}
