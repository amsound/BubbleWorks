//! Earlier versions of each session, kept in Bubble's own folder so they survive a
//! session folder being moved or deleted, and stay out of cloud sync. One folder per
//! session (by its id), one file per version, named by the time it was made.
//!
//! A session's file is small, so these are generous: the latest versions, enough for
//! hours of work, then one for each of the last two weeks.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use jiff::civil::{Date, DateTime};
use uuid::Uuid;

/// The newest versions, all kept.
const RECENT_KEPT: usize = 30;
/// Beyond those, the last version of each of this many days.
const DAYS_KEPT: i32 = 14;

const TIME_NAME: &str = "%Y-%m-%d %H-%M-%S";

/// The folder of every session's folder of versions.
pub fn root() -> Option<PathBuf> {
    crate::dirs::data_dir().map(|d| d.join("Backups"))
}

/// The folder of a session's versions.
pub fn folder(session: Uuid) -> Option<PathBuf> {
    root().map(|d| d.join(session.to_string()))
}

/// Which backups must stay and which are on their way out. The interface thread takes this
/// lock, so nothing touches the disk while holding it.
struct Marks {
    /// Chosen to be restored: [`keep`] leaves them alone.
    chosen: Vec<Weak<PathBuf>>,
    /// Being removed: too late to choose, whether or not the file is still there.
    going: Vec<PathBuf>,
}

static MARKS: Mutex<Marks> = Mutex::new(Marks {
    chosen: Vec::new(),
    going: Vec::new(),
});

fn marks() -> MutexGuard<'static, Marks> {
    MARKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A backup chosen to be restored. While it (or a copy) is about, its file is not removed
/// to make room for newer versions: not while the question is up, nor by the save that
/// answering it with Save makes, which is a new version itself.
#[derive(Clone, Debug)]
pub struct Chosen {
    file: Arc<PathBuf>,
    time: DateTime,
    /// It was already being removed when it was chosen.
    going: bool,
}

impl Chosen {
    /// None if the file is not named as a version is.
    pub fn new(file: PathBuf) -> Option<Self> {
        let time = time_of(&file)?;
        let file = Arc::new(file);
        let mut marks = marks();
        marks.chosen.retain(|c| c.strong_count() > 0);
        marks.chosen.push(Arc::downgrade(&file));
        let going = marks.going.contains(&file);
        drop(marks);
        Some(Chosen { file, time, going })
    }

    /// Whether there is a backup to restore. If so, it stays while this is about.
    pub fn is_there(&self) -> bool {
        !self.going && self.file.is_file()
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The question before it replaces a session with nothing to save, naming it as its
    /// menu item does.
    pub fn question(&self, session: &str, today: Date) -> String {
        format!(
            "Replace \u{201c}{session}\u{201d} with the backup from {}?",
            label(self.time, today)
        )
    }

    /// Said with the question about unsaved changes, which comes instead of
    /// [`question`](Self::question) when there are some.
    pub fn after_changes(&self, today: Date) -> String {
        format!(
            "The session will then be replaced with the backup from {}.",
            label(self.time, today)
        )
    }

    /// What is said when it could not be restored.
    pub fn not_restored(&self, today: Date, why: &str) -> String {
        format!(
            "Could not restore the backup from {}:\n{why}\n\nYour session was not changed.",
            label(self.time, today)
        )
    }
}

/// When a version was made, from its file's name.
pub(crate) fn time_of(file: &Path) -> Option<DateTime> {
    DateTime::strptime(TIME_NAME, file.file_stem()?.to_str()?).ok()
}

/// Keeps `bytes` as the session's newest version, unless the newest already is the same,
/// and removes those no longer kept. On the file writer's thread.
pub fn keep(dir: &Path, bytes: &[u8], now: DateTime) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if let Some((newest, _)) = versions(dir).first()
        && std::fs::read(newest).is_ok_and(|b| b == bytes)
    {
        return Ok(());
    }
    let name = format!("{}.bubble", now.strftime(TIME_NAME));
    bubble_project::io::write_atomic(&dir.join(name), bytes, false)?;
    let today = now.date();
    remove(to_remove(&versions(dir), today), |f| {
        let _ = std::fs::remove_file(f);
    });
    Ok(())
}

/// Removes those of `files` nobody has chosen. They are marked first, so one chosen from
/// then on is known to be going, and `delete` runs with the lock let go.
fn remove(mut files: Vec<PathBuf>, delete: impl Fn(&Path)) {
    {
        let mut marks = marks();
        files.retain(|f| {
            !marks
                .chosen
                .iter()
                .filter_map(Weak::upgrade)
                .any(|c| *c == *f)
        });
        marks.going.extend(files.iter().cloned());
    }
    for f in &files {
        delete(f);
    }
    marks().going.retain(|g| !files.contains(g));
}

/// A session's versions, newest first, with their times.
pub fn versions(dir: &Path) -> Vec<(PathBuf, DateTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, DateTime)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let time = time_of(&path)?;
            Some((path, time))
        })
        .collect();
    found.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
    found
}

/// Given versions newest first: all but the newest few and each recent day's last.
fn to_remove(versions: &[(PathBuf, DateTime)], today: Date) -> Vec<PathBuf> {
    let mut days = HashSet::new();
    versions
        .iter()
        .enumerate()
        .filter_map(|(i, (path, time))| {
            let day = time.date();
            let first_of_day = days.insert(day);
            let recent_day = today
                .since(day)
                .is_ok_and(|span| span.get_days() < DAYS_KEPT);
            (i >= RECENT_KEPT && !(first_of_day && recent_day)).then(|| path.clone())
        })
        .collect()
}

/// When a file was last written, by this computer's clock; none if that cannot be read.
pub fn written(file: &Path) -> Option<DateTime> {
    let at = std::fs::metadata(file).and_then(|m| m.modified()).ok()?;
    let at = jiff::Timestamp::try_from(at).ok()?;
    Some(at.to_zoned(jiff::tz::TimeZone::system()).datetime())
}

/// "11:27 today", "18:00 yesterday", "14:14 Sun 11 Apr" ("… 2025" from another year).
pub fn label(time: DateTime, today: Date) -> String {
    let clock = time.strftime("%H:%M");
    let day = time.date();
    if day == today {
        format!("{clock} today")
    } else if today.yesterday().is_ok_and(|y| y == day) {
        format!("{clock} yesterday")
    } else if day.year() == today.year() {
        format!("{clock} {}", time.strftime("%a %-d %b"))
    } else {
        format!("{clock} {}", time.strftime("%a %-d %b %Y"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn labels_read_like_the_time_they_were() {
        let today = date(2026, 4, 13);
        let at = |d: jiff::civil::Date| d.at(11, 27, 0, 0);
        assert_eq!(label(at(today), today), "11:27 today");
        assert_eq!(label(at(date(2026, 4, 12)), today), "11:27 yesterday");
        assert_eq!(label(at(date(2026, 4, 11)), today), "11:27 Sat 11 Apr");
        assert_eq!(label(at(date(2025, 4, 11)), today), "11:27 Fri 11 Apr 2025");
    }

    #[test]
    fn the_questions_name_the_backup_as_its_menu_item_does() {
        let today = date(2026, 4, 13);
        let of = |name: &str| Chosen::new(PathBuf::from(name)).unwrap();
        let b = of("2026-04-13 11-27-05.bubble");
        assert_eq!(
            b.question("Friday Show", today),
            "Replace \u{201c}Friday Show\u{201d} with the backup from 11:27 today?"
        );
        assert_eq!(
            b.after_changes(today),
            "The session will then be replaced with the backup from 11:27 today."
        );
        assert_eq!(
            of("2026-04-11 14-14-00.bubble").question("A", today),
            "Replace \u{201c}A\u{201d} with the backup from 14:14 Sat 11 Apr?"
        );
        assert!(Chosen::new(PathBuf::from("a.bubble")).is_none());
    }

    #[test]
    fn a_chosen_backup_is_not_removed_until_it_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut now = date(2026, 4, 1).at(9, 0, 0, 0);
        let mut add = |n: usize| {
            for _ in 0..n {
                keep(dir.path(), now.to_string().as_bytes(), now).unwrap();
                now = now.checked_add(jiff::Span::new().minutes(5)).unwrap();
            }
        };
        add(RECENT_KEPT);
        let oldest = versions(dir.path()).last().unwrap().0.clone();
        let chosen = Chosen::new(oldest.clone()).unwrap();
        let copy = chosen.clone();
        drop(chosen);
        add(3);
        assert!(oldest.is_file(), "removed while the question was up");
        assert_eq!(versions(dir.path()).len(), RECENT_KEPT + 1);
        drop(copy);
        add(1);
        assert!(!oldest.exists());
        assert_eq!(versions(dir.path()).len(), RECENT_KEPT);
    }

    #[test]
    fn choosing_does_not_wait_for_a_slow_removal_and_knows_what_is_going() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let f = dir.path().join(name);
            std::fs::write(&f, b"x").unwrap();
            f
        };
        let going = file("2026-04-01 09-00-00.bubble");
        let stays = file("2026-04-01 09-05-00.bubble");
        let kept = Chosen::new(file("2026-04-01 09-10-00.bubble")).unwrap();
        let removed = std::cell::RefCell::new(Vec::new());
        remove(vec![going.clone(), kept.file().to_path_buf()], |f| {
            removed.borrow_mut().push(f.to_path_buf());
            // In the middle of the removal, with the file still there: chosen on another
            // thread, which must not wait for this one.
            let (tx, rx) = std::sync::mpsc::channel();
            for f in [going.clone(), stays.clone()] {
                let tx = tx.clone();
                std::thread::spawn(move || tx.send((f.clone(), Chosen::new(f).unwrap())));
            }
            for _ in 0..2 {
                let (f, chosen) = rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("choosing waited for the removal");
                assert_eq!(chosen.is_there(), f == stays);
            }
            std::fs::remove_file(f).unwrap();
        });
        assert_eq!(removed.into_inner(), std::slice::from_ref(&going));
        assert!(kept.is_there());
        // The mark goes with the removal: a file of that name made later can be chosen.
        std::fs::write(&going, b"x").unwrap();
        assert!(Chosen::new(going).unwrap().is_there());
    }

    #[test]
    fn keeps_the_newest_and_one_per_recent_day_and_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        let start = date(2026, 4, 1).at(9, 0, 0, 0);
        let mut now = start;
        for i in 0..200 {
            keep(dir.path(), format!("{i}").as_bytes(), now).unwrap();
            now = now.checked_add(jiff::Span::new().hours(4)).unwrap();
        }
        let last = versions(dir.path());
        assert!(last.len() >= RECENT_KEPT && last.len() <= RECENT_KEPT + DAYS_KEPT as usize);
        assert_eq!(std::fs::read(&last[0].0).unwrap(), b"199");

        // The same again is not another version.
        let n = last.len();
        keep(dir.path(), b"199", now).unwrap();
        assert_eq!(versions(dir.path()).len(), n);
    }
}
