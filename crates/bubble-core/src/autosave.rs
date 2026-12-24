//! Where unsaved work is kept between autosaves and after a crash.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bubble_project::names::loosely;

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

/// The autosaves found of a session.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LeftBehind {
    pub files: Vec<PathBuf>,
    /// Where the session's own unsaved work goes so that none of them is written over;
    /// `None` when there are none, and the usual place is free.
    pub place: Option<PathBuf>,
}

/// The autosaves there are of `session`: the usual one, and `<session>.bubble.autosave2`
/// and on, written while another was still offered.
pub fn left_behind(session: &Path) -> LeftBehind {
    look(
        session,
        |dir| std::fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect(),
        Path::try_exists,
        one_file,
    )
}

/// Whether two names open the same file. On a Mac by the file's number: not every disk or
/// share gives a path back as the file is named there.
fn one_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    let id = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).map(|m| (m.dev(), m.ino()))
    };
    #[cfg(not(unix))]
    let id = |p: &Path| p.canonicalize();
    matches!((id(a), id(b)), (Ok(a), Ok(b)) if a == b)
}

/// [`left_behind`], with `list` for what is in a folder, `exists` for one file and `one`
/// for whether two names are the same file. A folder that cannot be listed (a share's rights, a disk fault) does not mean that there
/// are none: they are looked for by name. If that fails too, the session's own work goes
/// under a name no autosave has.
fn look(
    session: &Path,
    list: impl Fn(&Path) -> std::io::Result<Vec<PathBuf>>,
    exists: impl Fn(&Path) -> std::io::Result<bool>,
    one: impl Fn(&Path, &Path) -> bool,
) -> LeftBehind {
    let usual = autosave_path(session);
    let (Some(dir), Some(name)) = (session.parent(), usual.file_name()) else {
        return LeftBehind::default();
    };
    let numbered = |n: u64| {
        let mut s = usual.as_os_str().to_owned();
        s.push(n.to_string());
        PathBuf::from(s)
    };
    // Windows and most Mac disks take capitals as the same.
    let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    // A Mac disk also accents, however they are written, and more: then the disk has to say
    // so, or it could be the work of another session with nearly the same name.
    let loose = loosely(&name.to_string_lossy());
    let ours = |p: &PathBuf| {
        let Some(n) = p.file_name().map(|n| loosely(&n.to_string_lossy())) else { return false };
        let Some(end) = n.strip_prefix(&loose) else { return false };
        let mut as_ours = usual.as_os_str().to_owned();
        as_ours.push(end);
        let as_ours = PathBuf::from(as_ours);
        end.bytes().all(|b| b.is_ascii_digit()) && (lower(p) == lower(&as_ours) || one(p, &as_ours))
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    match list(dir) {
        Ok(all) => {
            let mut files: Vec<PathBuf> = all
                .into_iter()
                .filter(ours)
                .filter(|p| !p.is_dir())
                .collect();
            files.sort();
            // The disk is asked only about names that could be one: on a slow share the
            // interface waits for each answer.
            let spelt = |p: &Path| p.file_name().map(|n| loosely(&n.to_string_lossy()));
            let taken = |f: &PathBuf, p: &PathBuf| {
                lower(f) == lower(p) || (spelt(f) == spelt(p) && one(f, p))
            };
            let free = |p: &PathBuf| !files.iter().any(|f| taken(f, p));
            let place = (!files.is_empty())
                .then(|| (2..).map(numbered).find(free))
                .flatten();
            LeftBehind { files, place }
        }
        Err(e) => {
            crate::log::info(&format!("could not look for autosaves in {}: {e}", dir.display()));
            let mut files = Vec::new();
            for p in std::iter::once(usual.clone()).chain((2..).map(numbered)) {
                match exists(&p) {
                    Ok(true) => files.push(p),
                    Ok(false) => {
                        let place = (!files.is_empty()).then_some(p);
                        return LeftBehind { files, place };
                    }
                    Err(e) => {
                        crate::log::info(&format!("nor for {}: {e}", p.display()));
                        break;
                    }
                }
            }
            LeftBehind {
                files,
                place: Some(numbered(new_session_id())),
            }
        }
    }
}

/// Where unsaved work of the session in `c` is to be written now; `None` when there is
/// none worth it: Bubble's own changes, with work from before a crash still offered, are
/// made again the next time it opens, and would only be a second thing to ask about.
pub fn target(c: &bubble_control::Controller, session_id: u64) -> Option<PathBuf> {
    let beside = c.autosaved_at().is_some_and(|(s, _)| Some(s) == c.path());
    if beside && !c.changed_by_hand() {
        return None;
    }
    place(c, session_id)
}

/// Where the unsaved work of the session in `c` is kept: beside its file, or for one never
/// saved in the recovery folder. One recovered goes on in the file it came from: a file of
/// its own would leave two of it behind after a crash, or none.
pub fn place(c: &bubble_control::Controller, session_id: u64) -> Option<PathBuf> {
    match c.path() {
        Some(p) => Some(match c.autosaved_at() {
            Some((session, at)) if session == p => at.to_path_buf(),
            _ => autosave_path(p),
        }),
        None => c.kept_at().map(Path::to_path_buf).or_else(|| untitled(session_id)),
    }
}

/// This run's own file for a session never saved.
pub fn untitled(session_id: u64) -> Option<PathBuf> {
    recovery_dir().map(|d| d.join(format!("Untitled-{session_id}.bubble")))
}

/// An autosave that has not finished after this long is reported in the alerts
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

    /// Or it would be written over.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_autosave_is_found_however_the_accents_of_its_name_are_written() {
        let dir = tempfile::tempdir().unwrap();
        for (on_disk, opened) in [("Caf\u{e9}", "Cafe\u{301}"), ("Cafe\u{301}", "Caf\u{e9}")] {
            let at = |n: &str| dir.path().join(format!("{n}.bubble.autosave"));
            std::fs::write(at(on_disk), b"{}").unwrap();
            assert!(at(opened).is_file());
            let found = left_behind(&dir.path().join(format!("{opened}.bubble")));
            assert_eq!(found.files.len(), 1, "{opened:?}");
            assert!(found.place.is_some());
            std::fs::remove_file(at(on_disk)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn two_names_are_one_file_by_its_number_not_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|n| dir.path().join(n));
        std::fs::write(&a, b"x").unwrap();
        // As a share that gives each name back as it was typed.
        std::fs::hard_link(&a, &b).unwrap();
        std::fs::write(&c, b"x").unwrap();
        assert_ne!(a.canonicalize().unwrap(), b.canonicalize().unwrap());
        assert!(one_file(&a, &b) && !one_file(&a, &c) && !one_file(&a, &dir.path().join("d")));
    }

    /// Its work would be offered as this one's, and written over it or thrown away.
    #[test]
    fn the_autosave_of_a_session_with_nearly_the_same_name_is_not_this_ones() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(format!("{n}.bubble"));
        for (theirs, own) in [("K\u{131}r", "Kir"), ("Kir", "K\u{131}r")] {
            for end in ["", "2"] {
                let mut file = autosave_path(&at(theirs)).into_os_string();
                file.push(end);
                std::fs::write(&file, b"{}").unwrap();
                assert_eq!(left_behind(&at(own)), LeftBehind::default(), "{own:?}");
                assert_eq!(left_behind(&at(theirs)).files, [PathBuf::from(&file)]);
                std::fs::remove_file(file).unwrap();
            }
        }
        // On a disk that keeps these apart; and one that does not.
        let theirs = autosave_path(&at("Strasse"));
        for one in [false, true] {
            let list = |_: &Path| Ok(vec![theirs.clone()]);
            let spelt = |p: &Path| loosely(&p.to_string_lossy());
            let same = |a: &Path, b: &Path| one && spelt(a) == spelt(b);
            let own = at("Stra\u{df}e");
            let found = look(&own, list, Path::try_exists, same);
            assert_eq!(found.files.len(), usize::from(one));
            let second = PathBuf::from(format!("{}.autosave2", own.display()));
            assert_eq!(found.place, one.then_some(second));
        }
    }

    #[test]
    fn the_disk_is_asked_only_about_names_that_could_be_one() {
        let dir = Path::new("shows");
        let file = |n: &str| dir.join(n);
        let all: Vec<_> = ["", "2", "3"]
            .iter()
            .map(|n| file(&format!("Show.bubble.autosave{n}")))
            .chain([file("Show.bubble"), file("Other.bubble.autosave"), file("notes.txt")])
            .collect();
        let asked = std::cell::RefCell::new(Vec::new());
        let one = |a: &Path, b: &Path| {
            asked.borrow_mut().push((a.to_path_buf(), b.to_path_buf()));
            loosely(&a.to_string_lossy()) == loosely(&b.to_string_lossy())
        };
        let found = look(&file("Show.bubble"), |_| Ok(all.clone()), |_| Ok(false), one);
        assert_eq!(found.files.len(), 3);
        assert_eq!(found.place, Some(file("Show.bubble.autosave4")));
        assert_eq!(asked.take(), []);
        // Written in another way: once to know it, and once for a free name beside it.
        let all = vec![file("Cafe\u{301}.bubble.autosave2")];
        let found = look(&file("Caf\u{e9}.bubble"), |_| Ok(all.clone()), |_| Ok(false), one);
        assert_eq!(found.place, Some(file("Caf\u{e9}.bubble.autosave3")));
        assert_eq!(asked.take().len(), 2);
    }

    #[test]
    fn autosaves_are_looked_for_by_name_when_the_folder_cannot_be_listed() {
        use std::io::{Error, ErrorKind};
        let session = Path::new("shows").join("Show.bubble");
        let at = |end: &str| Path::new("shows").join(format!("Show.bubble.autosave{end}"));
        let look = |there: &[PathBuf], refused: bool| {
            look(
                &session,
                |_| Err(Error::from(ErrorKind::PermissionDenied)),
                |p| match refused {
                    true => Err(Error::from(ErrorKind::PermissionDenied)),
                    false => Ok(there.iter().any(|t| t == p)),
                },
                |_, _| false,
            )
        };
        assert_eq!(look(&[], false), LeftBehind::default());
        let both = [at(""), at("2")];
        let found = look(&both, false);
        assert_eq!((found.files.as_slice(), found.place), (both.as_slice(), Some(at("3"))));
        // Nothing is known: a name that no autosave has.
        let found = look(&[], true);
        let place = found.place.expect("another place than the usual one");
        assert!(found.files.is_empty() && place != at("") && place != at("2"));
        let end = place.to_string_lossy().rsplit("autosave").next().unwrap().to_string();
        assert!(!end.is_empty() && end.bytes().all(|b| b.is_ascii_digit()), "never found again");
    }
}
