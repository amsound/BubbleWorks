//! Portable asset references and resolution.
//!
//! Paths in a project are stored POSIX-style (`/`) and relative to the project
//! directory whenever possible. Resolution order:
//! 1. stored path (relative to the project directory, or absolute);
//! 2. `absolute_hint` when it was recorded on this platform;
//! 3. search roots (`asset_search_paths`), by file name, accepted only when the
//!    fingerprint matches (or when no fingerprint is stored).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use uuid::Uuid;

use crate::fingerprint::{self, Match};
use crate::model::{AbsoluteHint, AssetRef, Extra, Platform, Project};
use crate::names;

/// Converts a filesystem path to the portable string form.
pub fn to_portable(path: &Path) -> String {
    let s = path.to_string_lossy().to_string();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s
    }
}

/// Converts a portable string back to a platform path.
pub fn from_portable(s: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(s.replace('/', "\\"))
    } else {
        PathBuf::from(s)
    }
}

fn is_absolute_portable(s: &str) -> bool {
    s.starts_with('/')
        || s.starts_with("\\\\")
        || (s.len() > 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic())
}

/// Lexically normalises `.` and `..` components.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Portable relative path from `base_dir` to `target` (both absolute), or `None`
/// when they do not share a root (e.g. different Windows drives).
pub fn relative_path(target: &Path, base_dir: &Path) -> Option<String> {
    let t = normalize(target);
    let b = normalize(base_dir);
    let tc: Vec<_> = t.components().collect();
    let bc: Vec<_> = b.components().collect();
    if tc.first() != bc.first() {
        return None;
    }
    let common = tc.iter().zip(&bc).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = Vec::new();
    for _ in common..bc.len() {
        parts.push("..".into());
    }
    for c in &tc[common..] {
        parts.push(c.as_os_str().to_string_lossy().to_string());
    }
    if parts.is_empty() {
        return Some(".".into());
    }
    Some(parts.join("/"))
}

/// Builds an [`AssetRef`] for a file, relative to `project_dir` when given.
pub fn make_asset_ref(project_dir: Option<&Path>, file: &Path) -> std::io::Result<AssetRef> {
    let abs = std::path::absolute(file)?;
    let path = match project_dir {
        Some(dir) => {
            relative_path(&abs, &std::path::absolute(dir)?).unwrap_or_else(|| to_portable(&abs))
        }
        None => to_portable(&abs),
    };
    Ok(AssetRef {
        id: Uuid::new_v4(),
        path,
        absolute_hint: Some(AbsoluteHint {
            platform: Platform::current(),
            path: abs.to_string_lossy().to_string(),
        }),
        fingerprint: Some(fingerprint::fingerprint_file(&abs)?),
        pasted: false,
        meta: None,
        extra: Extra::new(),
    })
}

/// Rewrites stored paths relative to a new project directory (used by Save As).
pub fn rebase_paths(project: &mut Project, old_dir: Option<&Path>, new_dir: &Path) {
    for a in &mut project.assets {
        if let Some(path) = rebased(&a.path, old_dir, new_dir) {
            a.path = path;
        }
    }
}

/// One stored path as it is from `new_dir`: the full path where there is no relative one
/// (another drive on Windows). `None` if it cannot be told.
pub fn rebased(path: &str, old_dir: Option<&Path>, new_dir: &Path) -> Option<String> {
    let current = match old_dir {
        Some(d) if !is_absolute_portable(path) => d.join(from_portable(path)),
        _ => from_portable(path),
    };
    let abs = std::path::absolute(&current).ok()?;
    Some(relative_path(&abs, new_dir).unwrap_or_else(|| to_portable(&normalize(&abs))))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    StoredPath,
    AbsoluteHint,
    Search,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Found {
        path: PathBuf,
        matched: Match,
        via: Via,
    },
    Missing {
        tried: Vec<PathBuf>,
    },
}

impl Resolution {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Resolution::Found { path, .. } => Some(path),
            Resolution::Missing { .. } => None,
        }
    }
}

/// Resolves the assets of one project.
pub struct Resolver {
    project_dir: Option<PathBuf>,
    search_roots: Vec<PathBuf>,
    /// File name (as [`names::as_read`]) → candidate paths, built lazily from the search roots.
    index: Option<HashMap<String, Vec<PathBuf>>>,
}

const SEARCH_MAX_DEPTH: usize = 6;
const SEARCH_MAX_ENTRIES: usize = 100_000;

impl Resolver {
    pub fn new(project_dir: Option<&Path>, project: &Project) -> Self {
        Self::from_search_paths(project_dir, &project.asset_search_paths)
    }

    /// As [`Self::new`], from the project's search paths alone, so a lookup can be
    /// handed to another thread without a copy of the whole project.
    pub fn from_search_paths(project_dir: Option<&Path>, search_paths: &[String]) -> Self {
        let search_roots = search_paths
            .iter()
            .filter_map(|s| {
                let p = from_portable(s);
                if p.is_absolute() {
                    Some(p)
                } else {
                    project_dir.map(|d| normalize(&d.join(p)))
                }
            })
            .collect();
        Resolver {
            project_dir: project_dir.map(Path::to_path_buf),
            search_roots,
            index: None,
        }
    }

    /// The absolute location the stored path points to.
    pub fn stored_location(&self, asset: &AssetRef) -> PathBuf {
        let p = from_portable(&asset.path);
        if is_absolute_portable(&asset.path) {
            p
        } else if let Some(d) = &self.project_dir {
            normalize(&d.join(p))
        } else {
            p
        }
    }

    /// Whether the asset is a pasted one still to be copied into the session's folder. An
    /// earlier Bubble copies the file and leaves the mark, which then says nothing: it is
    /// one of the session's own.
    pub fn is_to_be_copied(&self, asset: &AssetRef) -> bool {
        let own = |d: &PathBuf| self.stored_location(asset).starts_with(normalize(d));
        asset.pasted && !self.project_dir.as_ref().is_some_and(own)
    }

    pub fn resolve(&mut self, asset: &AssetRef) -> Resolution {
        let mut tried = Vec::new();
        let stored = self.stored_location(asset);
        // Then only the very file will do.
        let exact = self.is_to_be_copied(asset);
        if stored.is_file()
            && let Some(found) = found(&stored, asset, exact, Via::StoredPath)
        {
            return found;
        }
        tried.push(stored);
        if let Some(h) = &asset.absolute_hint
            && h.platform == Platform::current()
        {
            let p = PathBuf::from(&h.path);
            if p.is_file()
                && let Some(found) = found(&p, asset, exact, Via::AbsoluteHint)
            {
                return found;
            }
            tried.push(p);
        }
        let name = file_name(&asset.path);
        let mut candidates = self.index().get(&names::as_read(name)).cloned().unwrap_or_default();
        // An accent may be written in another way by now (a session brought from a Mac);
        // a file whose name is written the same goes first.
        let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
        candidates.sort_by_key(|p| lower(p) != Some(name.to_lowercase()));
        for c in candidates {
            match fingerprint::check(&c, asset.fingerprint.as_ref()) {
                Ok(Match::Exact) => {
                    return Resolution::Found {
                        path: c,
                        matched: Match::Exact,
                        via: Via::Search,
                    };
                }
                Ok(Match::Unverified) if !exact => {
                    return Resolution::Found {
                        path: c,
                        matched: Match::Unverified,
                        via: Via::Search,
                    };
                }
                _ => tried.push(c),
            }
        }
        Resolution::Missing { tried }
    }

    fn index(&mut self) -> &HashMap<String, Vec<PathBuf>> {
        if self.index.is_none() {
            let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
            let mut budget = SEARCH_MAX_ENTRIES;
            for root in &self.search_roots {
                walk(root, 0, &mut budget, &mut map);
            }
            self.index = Some(map);
        }
        self.index.as_ref().expect("built above")
    }
}

/// The file at the asset's own place. Another one there by now is still taken, and said to
/// have changed, but not if it has to be the very file it was (`exact`).
fn found(path: &Path, asset: &AssetRef, exact: bool, via: Via) -> Option<Resolution> {
    let matched = match fingerprint::check(path, asset.fingerprint.as_ref()) {
        Ok(Match::Changed) | Err(_) if exact => return None,
        matched => matched.unwrap_or(Match::Unverified),
    };
    Some(Resolution::Found { path: path.to_path_buf(), matched, via })
}

fn file_name(portable: &str) -> &str {
    portable.rsplit(['/', '\\']).next().unwrap_or(portable)
}

fn walk(dir: &Path, depth: usize, budget: &mut usize, map: &mut HashMap<String, Vec<PathBuf>>) {
    if depth > SEARCH_MAX_DEPTH || *budget == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let hidden = p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if !hidden {
                walk(&p, depth + 1, budget, map);
            }
        } else if ft.is_file()
            && let Some(n) = p.file_name()
        {
            map.entry(names::as_read(&n.to_string_lossy()))
                .or_default()
                .push(p);
        }
    }
}

/// Outcome of a relink operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelinkReport {
    /// Assets whose path was updated (including the one relinked explicitly).
    pub relinked: Vec<Uuid>,
}

/// Points `asset_id` at `new_file`, then tries to relink every other asset that is
/// currently missing using the same directory move.
pub fn relink(
    project: &mut Project,
    project_dir: Option<&Path>,
    asset_id: Uuid,
    new_file: &Path,
) -> std::io::Result<RelinkReport> {
    let mut report = RelinkReport::default();
    let new_abs = std::path::absolute(new_file)?;
    let resolver = Resolver::new(project_dir, project);
    let Some(asset) = project.asset(asset_id).cloned() else {
        return Ok(report);
    };
    let old_abs = resolver.stored_location(&asset);

    // Work out the directory mapping old_prefix → new_prefix from the common suffix.
    let oc: Vec<_> = old_abs.components().collect();
    let nc: Vec<_> = new_abs.components().collect();
    let suffix = oc
        .iter()
        .rev()
        .zip(nc.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_prefix: PathBuf = oc[..oc.len() - suffix.max(1).min(oc.len())]
        .iter()
        .collect();
    let new_prefix: PathBuf = nc[..nc.len() - suffix.max(1).min(nc.len())]
        .iter()
        .collect();

    let set_path = |a: &mut AssetRef, abs: &Path| {
        a.path = project_dir
            .and_then(|d| std::path::absolute(d).ok())
            .and_then(|d| relative_path(abs, &d))
            .unwrap_or_else(|| to_portable(abs));
        a.absolute_hint = Some(AbsoluteHint {
            platform: Platform::current(),
            path: abs.to_string_lossy().to_string(),
        });
        a.pasted = false;
    };

    {
        let fp = fingerprint::fingerprint_file(&new_abs)?;
        let a = project.asset_mut(asset_id).expect("checked above");
        set_path(a, &new_abs);
        a.fingerprint = Some(fp);
        report.relinked.push(asset_id);
    }

    let new_dir = new_abs.parent().map(Path::to_path_buf);
    let others: Vec<AssetRef> = project
        .assets
        .iter()
        .filter(|a| a.id != asset_id)
        .cloned()
        .collect();
    let mut resolver = Resolver::new(project_dir, project);
    for other in others {
        if matches!(resolver.resolve(&other), Resolution::Found { .. }) {
            continue;
        }
        let loc = resolver.stored_location(&other);
        let mut candidates = Vec::new();
        if let Ok(rest) = loc.strip_prefix(&old_prefix) {
            candidates.push(new_prefix.join(rest));
        }
        if let (Some(d), Some(n)) = (&new_dir, loc.file_name()) {
            candidates.push(d.join(n));
        }
        for c in candidates {
            if !c.is_file() {
                continue;
            }
            let ok = matches!(
                fingerprint::check(&c, other.fingerprint.as_ref()),
                Ok(Match::Exact | Match::Unverified)
            ) && !(other.pasted && other.fingerprint.is_none());
            if ok {
                let a = project.asset_mut(other.id).expect("exists");
                set_path(a, &c);
                report.relinked.push(other.id);
                break;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// A project in `proj_dir` with one asset per file (path stored relative, no hint),
    /// and the ids in order.
    fn project_of(proj_dir: &Path, files: &[PathBuf]) -> (Project, Vec<Uuid>) {
        let mut p = Project::new("T");
        let mut ids = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let mut a = make_asset_ref(Some(proj_dir), f).unwrap();
            a.absolute_hint = None;
            ids.push(a.id);
            p.pages[0].ensure_cart(0, i as u16).asset = Some(a.id);
            p.assets.push(a);
        }
        (p, ids)
    }

    fn resolver_over(proj_dir: Option<&Path>, roots: &[&Path]) -> Resolver {
        let paths: Vec<String> = roots.iter().map(|r| to_portable(r)).collect();
        Resolver::from_search_paths(proj_dir, &paths)
    }

    #[test]
    fn a_path_from_a_folder_with_no_way_to_it_is_the_full_one() {
        // Two drives, or a folder that is not a full path, where there are no drives.
        let (old, new, full) = if cfg!(windows) {
            (r"C:\Shows\Old", r"D:\Shows\New", "C:/Shows/")
        } else {
            ("/Shows/Old", "New", "/Shows/")
        };
        let from = |path: &str| rebased(path, Some(Path::new(old)), Path::new(new)).unwrap();
        assert_eq!(from("Audio/a.wav"), format!("{full}Old/Audio/a.wav"));
        assert_eq!(from("../Shared/b.wav"), format!("{full}Shared/b.wav"));
        assert_eq!(from(&format!("{full}c.wav")), format!("{full}c.wav"));
        // And relative again on the way back.
        let back = rebased(&from("Audio/a.wav"), Some(Path::new(new)), Path::new(old));
        assert_eq!(back.as_deref(), Some("Audio/a.wav"));
    }

    #[test]
    fn a_session_folder_moved_whole_still_finds_its_files_by_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Show");
        write(&old.join("Audio/a.wav"), b"aaaa");
        write(&dir.path().join("Shared/b.wav"), b"bbbb");
        let (mut p, ids) = project_of(
            &old,
            &[old.join("Audio/a.wav"), dir.path().join("Shared/b.wav")],
        );
        // A stale absolute hint (the old place) must not matter once moved.
        p.assets[0].absolute_hint = Some(AbsoluteHint {
            platform: Platform::current(),
            path: old.join("Audio/a.wav").to_string_lossy().to_string(),
        });
        assert_eq!(p.assets[0].path, "Audio/a.wav");
        assert_eq!(p.assets[1].path, "../Shared/b.wav");

        let moved = dir.path().join("Elsewhere/Show2");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&old, &moved).unwrap();

        let mut r = Resolver::new(Some(&moved), &p);
        match r.resolve(p.asset(ids[0]).unwrap()) {
            Resolution::Found { path, matched, via } => {
                assert_eq!(path, normalize(&moved.join("Audio/a.wav")));
                assert_eq!((matched, via), (Match::Exact, Via::StoredPath));
            }
            m => panic!("{m:?}"),
        }
        // The one outside the folder goes missing: its relative path now leads nowhere.
        assert!(matches!(
            r.resolve(p.asset(ids[1]).unwrap()),
            Resolution::Missing { .. }
        ));
    }

    #[test]
    fn a_file_with_its_name_changed_is_not_found_by_its_content() {
        // The search looks up file names, not fingerprints: a renamed file is missing
        // until the user points at it (relink then fingerprints the file chosen).
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&proj.join("Audio/old-name.wav"), b"the same bytes");
        let (mut p, ids) = project_of(&proj, &[proj.join("Audio/old-name.wav")]);
        fs::rename(
            proj.join("Audio/old-name.wav"),
            proj.join("Audio/new-name.wav"),
        )
        .unwrap();
        p.asset_search_paths = vec!["Audio".into()];
        let mut r = Resolver::new(Some(&proj), &p);
        assert!(matches!(
            r.resolve(p.asset(ids[0]).unwrap()),
            Resolution::Missing { .. }
        ));
        // Chosen by hand it relinks, and the content matches what was stored.
        let report = relink(&mut p, Some(&proj), ids[0], &proj.join("Audio/new-name.wav")).unwrap();
        assert_eq!(report.relinked, vec![ids[0]]);
        assert_eq!(p.assets[0].path, "Audio/new-name.wav");
        let mut r = Resolver::new(Some(&proj), &p);
        assert!(matches!(
            r.resolve(p.asset(ids[0]).unwrap()),
            Resolution::Found {
                matched: Match::Exact,
                via: Via::StoredPath,
                ..
            }
        ));
    }

    #[test]
    fn a_moved_file_is_found_in_a_search_folder_whatever_the_case_of_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/Jingle.WAV"), b"jingle");
        let (p, ids) = project_of(&proj, &[dir.path().join("Audio/Jingle.WAV")]);
        fs::rename(
            dir.path().join("Audio/Jingle.WAV"),
            dir.path().join("Audio/jingle.wav"),
        )
        .ok();
        fs::create_dir_all(dir.path().join("Library/deep/er")).unwrap();
        fs::rename(
            dir.path().join("Audio/jingle.wav"),
            dir.path().join("Library/deep/er/JINGLE.wav"),
        )
        .unwrap();
        let mut r = resolver_over(Some(&proj), &[&dir.path().join("Library")]);
        match r.resolve(p.asset(ids[0]).unwrap()) {
            Resolution::Found { path, matched, via } => {
                assert_eq!((matched, via), (Match::Exact, Via::Search));
                assert!(path.ends_with("JINGLE.wav"), "{path:?}");
            }
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn a_file_is_found_by_its_name_however_the_accents_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = ("Caf\u{e9}.wav", "Cafe\u{301}.wav");
        for (on_disk, named) in [(one, two), (two, one)] {
            let (root, first) = (dir.path().join("Lib"), dir.path().join("First"));
            write(&root.join(on_disk), b"aaaa");
            let mut a = make_asset_ref(None, &root.join(on_disk)).unwrap();
            a.absolute_hint = None;
            a.path = format!("Audio/{named}");
            let place = |r: Resolution| match r {
                Resolution::Found { path, .. } => path.parent().unwrap().to_path_buf(),
                r => panic!("{r:?}"),
            };
            assert_eq!(place(resolver_over(None, &[&root]).resolve(&a)), root);
            // With nothing to tell them apart by, the name written the same goes first.
            a.fingerprint = None;
            write(&first.join(named), b"bbbb");
            assert_eq!(place(resolver_over(None, &[&root, &first]).resolve(&a)), first);
            fs::remove_dir_all(&root).unwrap();
            fs::remove_dir_all(&first).unwrap();
        }
    }

    #[test]
    fn a_same_named_file_with_other_content_is_not_taken_from_a_search_folder() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/a.wav"), b"original audio");
        let (p, ids) = project_of(&proj, &[dir.path().join("Audio/a.wav")]);
        fs::remove_dir_all(dir.path().join("Audio")).unwrap();
        // Same length (the cheap check) and a different length: both are refused.
        write(&dir.path().join("Lib1/a.wav"), b"another audio!");
        write(&dir.path().join("Lib2/a.wav"), b"short");
        let mut r = resolver_over(
            Some(&proj),
            &[&dir.path().join("Lib1"), &dir.path().join("Lib2")],
        );
        match r.resolve(p.asset(ids[0]).unwrap()) {
            Resolution::Missing { tried } => {
                let names: Vec<_> = tried.iter().filter_map(|t| t.parent()?.file_name()).collect();
                assert!(names.iter().any(|n| *n == "Lib1"), "{tried:?}");
                assert!(names.iter().any(|n| *n == "Lib2"), "{tried:?}");
            }
            m => panic!("a different file was taken silently: {m:?}"),
        }
    }

    #[test]
    fn the_right_file_is_picked_among_several_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/a.wav"), b"the real one");
        let (p, ids) = project_of(&proj, &[dir.path().join("Audio/a.wav")]);
        fs::remove_dir_all(dir.path().join("Audio")).unwrap();
        for n in ["A", "B", "C"] {
            write(&dir.path().join("Lib").join(n).join("a.wav"), n.as_bytes());
        }
        write(&dir.path().join("Lib/D/a.wav"), b"the real one");
        let mut r = resolver_over(Some(&proj), &[&dir.path().join("Lib")]);
        match r.resolve(p.asset(ids[0]).unwrap()) {
            Resolution::Found { path, matched, .. } => {
                assert_eq!(matched, Match::Exact);
                assert!(path.ends_with("D/a.wav") || path.ends_with("D\\a.wav"), "{path:?}");
            }
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn an_asset_with_no_fingerprint_is_taken_unverified_from_a_search_folder() {
        // What the code does: with nothing to compare, the first file of that name is
        // used, and it says so (Unverified) so the interface can flag it.
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/a.wav"), b"x");
        let (mut p, ids) = project_of(&proj, &[dir.path().join("Audio/a.wav")]);
        p.assets[0].fingerprint = None;
        fs::remove_dir_all(dir.path().join("Audio")).unwrap();
        write(&dir.path().join("Lib/a.wav"), b"whatever");
        let mut r = resolver_over(Some(&proj), &[&dir.path().join("Lib")]);
        assert!(matches!(
            r.resolve(p.asset(ids[0]).unwrap()),
            Resolution::Found {
                matched: Match::Unverified,
                via: Via::Search,
                ..
            }
        ));
    }

    #[test]
    fn a_missing_search_folder_is_no_trouble() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/a.wav"), b"aaa");
        let (mut p, ids) = project_of(&proj, &[dir.path().join("Audio/a.wav")]);
        fs::remove_dir_all(dir.path().join("Audio")).unwrap();
        p.asset_search_paths = vec![
            "does/not/exist".into(),
            to_portable(&dir.path().join("nor-this")),
            // A file where a folder is expected.
            "Show".into(),
        ];
        write(&proj.join("Show"), b"not a folder");
        let mut r = Resolver::new(Some(&proj), &p);
        match r.resolve(p.asset(ids[0]).unwrap()) {
            Resolution::Missing { tried } => assert!(!tried.is_empty()),
            m => panic!("{m:?}"),
        }
        // A relative search path with no session folder to be relative to is ignored.
        let mut r = Resolver::from_search_paths(None, &["Audio".to_string()]);
        assert!(matches!(
            r.resolve(p.asset(ids[0]).unwrap()),
            Resolution::Missing { .. }
        ));
    }

    #[test]
    fn the_search_goes_no_deeper_than_its_limit_and_skips_hidden_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Lib");
        // One file at each depth, 0 (the root itself) to limit + 3.
        let mut at = root.clone();
        for d in 0..=SEARCH_MAX_DEPTH + 3 {
            write(&at.join(format!("depth{d}.wav")), b"x");
            at = at.join("d");
        }
        write(&root.join(".hidden/secret.wav"), b"x");
        let mut map = HashMap::new();
        let mut budget = SEARCH_MAX_ENTRIES;
        walk(&root, 0, &mut budget, &mut map);
        for d in 0..=SEARCH_MAX_DEPTH {
            assert!(map.contains_key(&format!("depth{d}.wav")), "depth {d} not indexed");
        }
        for d in SEARCH_MAX_DEPTH + 1..=SEARCH_MAX_DEPTH + 3 {
            assert!(!map.contains_key(&format!("depth{d}.wav")), "depth {d} was indexed");
        }
        assert!(!map.contains_key("secret.wav"), "a hidden folder was searched");
    }

    #[test]
    fn the_walk_stops_when_its_entry_budget_is_spent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Lib");
        for f in 0..20 {
            for n in 0..10 {
                write(&root.join(format!("f{f}/n{n}.wav")), b"x");
            }
        }
        let mut map = HashMap::new();
        let mut budget = 50;
        let t = Instant::now();
        walk(&root, 0, &mut budget, &mut map);
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(budget, 0, "the budget was not used up on a larger tree");
        let files: usize = map.values().map(Vec::len).sum();
        assert!(files <= 50, "{files} files indexed on a budget of 50 entries");
        assert!(files > 0);
        // A second root shares the one budget: nothing more once it is spent.
        let other = dir.path().join("Other");
        write(&other.join("late.wav"), b"x");
        walk(&other, 0, &mut budget, &mut map);
        assert!(!map.contains_key("late.wav"));
    }

    #[test]
    fn a_wide_and_deep_tree_is_searched_within_a_bound_and_the_file_is_still_found() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/needle.wav"), b"needle");
        let (mut p, ids) = project_of(&proj, &[dir.path().join("Audio/needle.wav")]);
        fs::remove_dir_all(dir.path().join("Audio")).unwrap();
        let lib = dir.path().join("Lib");
        // 300 folders of 5 files, and a chain far deeper than the limit.
        for f in 0..300 {
            for n in 0..5 {
                write(&lib.join(format!("w{f}/s{n}.wav")), b"x");
            }
        }
        let mut deep = lib.join("chain");
        for _ in 0..40 {
            deep = deep.join("d");
        }
        write(&deep.join("buried.wav"), b"x");
        write(&lib.join("w7/needle.wav"), b"needle");
        p.asset_search_paths = vec![to_portable(&lib)];
        let t = Instant::now();
        let mut r = Resolver::new(Some(&proj), &p);
        let found = r.resolve(p.asset(ids[0]).unwrap());
        let gone = r.resolve(&AssetRef {
            path: "buried.wav".into(),
            fingerprint: None,
            absolute_hint: None,
            ..p.assets[0].clone()
        });
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the search took {:?}",
            t.elapsed()
        );
        assert!(matches!(found, Resolution::Found { via: Via::Search, .. }), "{found:?}");
        assert!(matches!(gone, Resolution::Missing { .. }), "beyond the depth limit");
    }

    #[test]
    fn relinking_does_not_take_a_same_named_file_of_other_content_for_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        let old = dir.path().join("Audio");
        write(&old.join("a.wav"), b"aaaa");
        write(&old.join("b.wav"), b"bbbb");
        write(&old.join("c.wav"), b"cccc");
        let (mut p, ids) = project_of(
            &proj,
            &[old.join("a.wav"), old.join("b.wav"), old.join("c.wav")],
        );
        fs::remove_dir_all(&old).unwrap();
        let new = dir.path().join("New");
        write(&new.join("a.wav"), b"aaaa");
        write(&new.join("b.wav"), b"NOT the same file");
        // c.wav is simply not there.
        let before_b = p.assets[1].clone();
        let report = relink(&mut p, Some(&proj), ids[0], &new.join("a.wav")).unwrap();
        assert_eq!(report.relinked, vec![ids[0]], "{report:?}");
        assert_eq!(p.assets[1], before_b, "a file of other content was relinked");
        assert!(p.assets[0].path.ends_with("New/a.wav"), "{}", p.assets[0].path);
    }

    #[test]
    fn relinking_to_a_file_that_is_not_there_fails_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("Show");
        write(&dir.path().join("Audio/a.wav"), b"aaaa");
        let (mut p, ids) = project_of(&proj, &[dir.path().join("Audio/a.wav")]);
        let before = p.clone();
        let r = relink(&mut p, Some(&proj), ids[0], &dir.path().join("nowhere/a.wav"));
        assert!(r.is_err());
        assert_eq!(p, before);
        // An asset that is not in the project is no error and no change.
        let r = relink(&mut p, Some(&proj), Uuid::new_v4(), &dir.path().join("Audio/a.wav"));
        assert_eq!(r.unwrap(), RelinkReport::default());
        assert_eq!(p, before);
    }
}
