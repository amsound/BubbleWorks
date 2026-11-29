//! Where unsaved work is kept between autosaves and after a crash.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `<session>.bubble.autosave`, next to the session file.
pub fn autosave_path(project: &Path) -> PathBuf {
    let mut s = project.as_os_str().to_owned();
    s.push(".autosave");
    PathBuf::from(s)
}

/// Folder for autosaves of sessions never saved (`Untitled-<id>.bubble`).
pub fn recovery_dir() -> Option<PathBuf> {
    crate::dirs::data_dir().map(|d| d.join("Recovered"))
}

/// An autosave that has not finished after this long is reported on the status line
/// (see `Writer::slow`).
pub const SLOW_AFTER: Duration = Duration::from_secs(10);

/// A number for this run's untitled autosave file (`Untitled-<id>.bubble`) that no other
/// run (or other `Core` in this process) shares. Plain decimal digits, read left to
/// right: the start time in milliseconds, then the last four digits of the process id,
/// then a two-digit count of ids made in this process. Two instances started in the
/// same second differ in their process ids; two in one process, in the count.
pub fn new_session_id() -> u64 {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let pid = u64::from(std::process::id()) % 10_000;
    let made = MADE.fetch_add(1, Ordering::Relaxed) % 100;
    // About 1.8e12 ms since 1970, times 1e6: far below u64::MAX (1.8e19).
    millis * 1_000_000 + pid * 100 + made
}

/// How long to wait before trying an autosave again after `failures` failures in a row:
/// 5 s, 15 s, 30 s, then every 60 s. Never spins, and a disk that stays away costs one
/// try a minute. (0 failures: no extra wait.)
pub fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 => 0,
        1 => 5,
        2 => 15,
        3 => 30,
        _ => 60,
    })
}

/// Autosaves handed to the writer and not yet back. Ordinary autosaves start only when
/// there are none (a stuck disk must not collect a queue of them); the one at exit
/// always goes, and is counted too.
#[derive(Default)]
pub struct InFlight {
    count: u32,
}

impl InFlight {
    pub fn start(&mut self) {
        self.count += 1;
    }

    pub fn finish(&mut self) {
        self.count = self.count.saturating_sub(1);
    }

    pub fn is_writing(&self) -> bool {
        self.count > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_made_together_are_all_different() {
        let ids: std::collections::HashSet<u64> = (0..50).map(|_| new_session_id()).collect();
        assert_eq!(ids.len(), 50);
        // The process id is in there, so a second instance cannot share it.
        let pid = u64::from(std::process::id()) % 10_000;
        assert!(ids.iter().all(|id| id / 100 % 10_000 == pid));
    }

    #[test]
    fn retries_back_off_to_a_minute() {
        let secs: Vec<u64> = (0..7).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [0, 5, 15, 30, 60, 60, 60]);
    }

    #[test]
    fn autosaves_are_counted_until_all_are_back() {
        let mut f = InFlight::default();
        assert!(!f.is_writing());
        f.start();
        f.start();
        f.finish();
        assert!(f.is_writing());
        f.finish();
        f.finish();
        assert!(!f.is_writing());
    }
}
