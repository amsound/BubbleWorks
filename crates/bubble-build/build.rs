//! Stamps the build time and commit into `BUBBLE_BUILD`.
//!
//! Cargo runs this again whenever a crate's sources change or a commit is made, so the
//! stamp is the time the code was last built after a change. A build with nothing
//! changed keeps the earlier stamp, as it is the same exe. "With uncommitted changes"
//! is as of that moment; a change only to docs or scripts does not stamp again.

use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // Read when the script runs, not baked in when it was compiled: a build script compiled
    // in another checkout of the code would otherwise stamp that checkout's commit.
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let root = Path::new(&dir).join("../..");
    let root = root.as_path();
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    // Only paths that exist: Cargo counts a missing one as changed, and would stamp
    // (and recompile the interface) on every build.
    let watch = |p: &Path| {
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    };
    watch(&root.join("Cargo.lock"));
    watch(&root.join("Cargo.toml"));
    // Each crate's sources, not whole folders (Finder's .DS_Store files, test data).
    for group in ["crates", "vendor"] {
        let Ok(dirs) = std::fs::read_dir(root.join(group)) else {
            continue;
        };
        for d in dirs.flatten().map(|d| d.path()).filter(|d| d.is_dir()) {
            for part in ["src", "ui", "build.rs", "Cargo.toml"] {
                watch(&d.join(part));
            }
        }
    }
    // A commit: git says where HEAD and the branches are (in a worktree `.git` is a
    // file, and HEAD lives in the main repository's worktrees folder).
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        watch(&root.join(dir).join("HEAD"));
    }
    if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
        let common = root.join(common);
        watch(&common.join("refs/heads"));
        watch(&common.join("packed-refs"));
    }

    let commit = match git(&["rev-parse", "--short=7", "HEAD"]) {
        Some(c) if !c.is_empty() => {
            let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| !s.is_empty());
            if dirty {
                format!("commit {c}, with uncommitted changes")
            } else {
                format!("commit {c}")
            }
        }
        _ => "commit unknown".to_string(),
    };
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!(
        "cargo:rustc-env=BUBBLE_BUILD=built {} UTC, {commit}",
        utc(secs)
    );
}

/// "YYYY-MM-DD HH:MM" in UTC from seconds since 1970 (days to a civil date, after
/// Howard Hinnant's algorithm), so the build needs no date library or `date` command.
fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let (h, m) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}")
}
