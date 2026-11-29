//! Writes files on two threads of its own: one for sessions, preferences and backups,
//! one for autosaves, each taking its jobs one at a time and in the order asked. A
//! session, an autosave or the preferences on a slow disk, a network folder or a file
//! antivirus is holding must never hold up a trigger, which runs on the interface thread
//! or waits for the session's lock; and a stuck autosave must not hold up a Save.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bubble_project::io::{SaveError, write_atomic};

/// How long quitting waits for files still being written.
const FINISH_WAIT: Duration = Duration::from_secs(10);

pub enum WriteJob {
    /// A session, with a backup of the old file. Once it is safely written, its
    /// `then_remove` files (the autosaves it replaces) are removed by a `RemoveOlder`
    /// on the autosave thread, numbered with this job. A file whose last autosave was
    /// asked for after this job (edits made once the save began) is kept, because the
    /// session just written does not hold those edits.
    Session {
        path: PathBuf,
        bytes: Vec<u8>,
        then_remove: Vec<PathBuf>,
    },
    Autosave {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    /// An autosave whose text is made here, on the writer's thread, so the interface
    /// does not spend time encoding a large session.
    AutosaveOf {
        path: PathBuf,
        project: Arc<bubble_project::model::Project>,
    },
    Prefs {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    /// A version of the session for Restore from Backup.
    Backup {
        dir: PathBuf,
        bytes: Vec<u8>,
    },
    Remove(Vec<PathBuf>),
    /// Removes autosave files, except any whose last write was asked for after the job
    /// numbered `cutoff` (a save): that one holds edits the save does not have.
    RemoveOlder {
        paths: Vec<PathBuf>,
        cutoff: u64,
    },
    Finish(Sender<()>),
    /// Test aid: holds its thread until the sender is dropped or sends.
    #[cfg(test)]
    Stall(Receiver<()>),
    /// Test aid: as `Stall`, but on the thread that writes sessions (a save that hangs).
    #[cfg(test)]
    StallSaves(Receiver<()>),
    /// Test aid: kills its thread (outside the per-job safety net).
    #[cfg(test)]
    Die,
    /// Test aid: the job panics instead of running.
    #[cfg(test)]
    Panic(Box<WriteJob>),
}

pub enum WriteDone {
    Session {
        path: PathBuf,
        result: Result<(), String>,
    },
    Autosave(Result<(), String>),
    /// A version was kept: the list of them has changed.
    Backup,
    Prefs(Result<(), String>),
}

/// Test aid: a disk that hangs, to see the status line's warning.
fn test_delay() {
    if let Some(ms) = std::env::var("BUBBLE_TEST_SLOW_SAVE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// The file a job is writing, for saying which one is slow.
fn job_file(job: &WriteJob) -> Option<String> {
    let path = match job {
        WriteJob::Session { path, .. }
        | WriteJob::Autosave { path, .. }
        | WriteJob::AutosaveOf { path, .. }
        | WriteJob::Prefs { path, .. } => path,
        WriteJob::Backup { dir, .. } => dir,
        WriteJob::Remove(_) | WriteJob::RemoveOlder { .. } | WriteJob::Finish(_) => return None,
        #[cfg(test)]
        WriteJob::Stall(_) => return Some("stalled.test".into()),
        #[cfg(test)]
        WriteJob::StallSaves(_) => return Some("stalled-save.test".into()),
        #[cfg(test)]
        WriteJob::Die => return None,
        #[cfg(test)]
        WriteJob::Panic(inner) => return job_file(inner),
    };
    Some(path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    ))
}

/// The write the thread is in the middle of, and whether it has been reported.
#[derive(Default)]
struct Running {
    job: Option<(Instant, String, bool)>,
}

impl Running {
    /// The file being written, and whether this is the first time it is asked after
    /// `limit` passed; `None` if nothing is running or it has not been long.
    fn slow(&mut self, now: Instant, limit: Duration) -> Option<(String, bool)> {
        let (t, file, reported) = self.job.as_mut()?;
        if now.duration_since(*t) < limit {
            return None;
        }
        let newly = !*reported;
        *reported = true;
        Some((file.clone(), newly))
    }
}

/// What the two threads and the interface share.
#[derive(Default)]
struct Shared {
    /// Autosave files a saved session no longer needs, with the number of the save
    /// (see `Writer::submit`), to be removed on the autosave thread.
    after_save: Mutex<Vec<(Vec<PathBuf>, u64)>>,
    /// The number of the last autosave written to each file.
    written: Mutex<HashMap<PathBuf, u64>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a job that did not run reports, so the interface is not left waiting for it
/// (an autosave counted as still being written, a save still marked as under way).
fn failure_of(job: &WriteJob, why: &str) -> Option<WriteDone> {
    match job {
        WriteJob::Session { path, .. } => Some(WriteDone::Session {
            path: path.clone(),
            result: Err(why.to_string()),
        }),
        WriteJob::Autosave { .. } | WriteJob::AutosaveOf { .. } => {
            Some(WriteDone::Autosave(Err(why.to_string())))
        }
        WriteJob::Prefs { .. } => Some(WriteDone::Prefs(Err(why.to_string()))),
        WriteJob::Backup { .. } => Some(WriteDone::Backup),
        #[cfg(test)]
        WriteJob::Panic(inner) => failure_of(inner, why),
        _ => None,
    }
}

fn run(job: WriteJob, seq: u64, done: &Sender<WriteDone>, shared: &Shared) {
    let text = |path: &PathBuf, e: std::io::Error| {
        SaveError::Io {
            path: path.display().to_string(),
            source: e,
        }
        .to_string()
    };
    let result = match job {
        WriteJob::Session {
            path,
            bytes,
            then_remove,
        } => {
            test_delay();
            let result = write_atomic(&path, &bytes, true).map_err(|e| text(&path, e));
            if result.is_ok() && !then_remove.is_empty() {
                // Removed on the autosave thread (see `Writer::finished`), behind any
                // autosave of theirs still being written.
                lock(&shared.after_save).push((then_remove, seq));
            }
            WriteDone::Session { path, result }
        }
        WriteJob::AutosaveOf { path, project } => {
            test_delay();
            let json = bubble_project::io::to_json_string(&project);
            let result = write_atomic(&path, json.as_bytes(), false).map_err(|e| text(&path, e));
            if result.is_ok() {
                lock(&shared.written).insert(path, seq);
            }
            WriteDone::Autosave(result)
        }
        WriteJob::Autosave { path, bytes } => {
            test_delay();
            let result = write_atomic(&path, &bytes, false).map_err(|e| text(&path, e));
            if result.is_ok() {
                lock(&shared.written).insert(path, seq);
            }
            WriteDone::Autosave(result)
        }
        WriteJob::Prefs { path, bytes } => {
            WriteDone::Prefs(write_atomic(&path, &bytes, false).map_err(|e| text(&path, e)))
        }
        WriteJob::Backup { dir, bytes } => {
            let now = jiff::Zoned::now().datetime();
            if let Err(e) = crate::backups::keep(&dir, &bytes, now) {
                crate::log::info(&format!("no backup in {}: {e}", dir.display()));
            }
            WriteDone::Backup
        }
        WriteJob::Remove(paths) => {
            let mut written = lock(&shared.written);
            for p in paths {
                let _ = std::fs::remove_file(&p);
                written.remove(&p);
            }
            return;
        }
        WriteJob::RemoveOlder { paths, cutoff } => {
            let mut written = lock(&shared.written);
            for p in paths {
                if written.get(&p).is_some_and(|s| *s > cutoff) {
                    continue;
                }
                let _ = std::fs::remove_file(&p);
                written.remove(&p);
            }
            return;
        }
        WriteJob::Finish(ack) => {
            let _ = ack.send(());
            return;
        }
        #[cfg(test)]
        WriteJob::Die => return,
        #[cfg(test)]
        WriteJob::Panic(_) => panic!("test: a write job panics"),
        #[cfg(test)]
        WriteJob::Stall(release) | WriteJob::StallSaves(release) => {
            let _ = release.recv();
            return;
        }
    };
    let _ = done.send(result);
}

/// One writing thread with its queue. The session and preferences have one, the
/// autosaves another, so an autosave stuck on a network folder cannot hold up a Save.
struct Lane {
    name: &'static str,
    running: Arc<Mutex<Running>>,
    jobs: Mutex<Sender<(WriteJob, u64)>>,
}

impl Lane {
    fn new(
        name: &'static str,
        done: &Sender<WriteDone>,
        repaint: &Arc<dyn Fn() + Send + Sync>,
        shared: &Arc<Shared>,
    ) -> Self {
        // If the thread cannot start, the first job finds that out and says so.
        let (tx, _) = channel();
        let lane = Lane {
            name,
            running: Arc::new(Mutex::new(Running::default())),
            jobs: Mutex::new(tx),
        };
        if let Some(tx) = lane.start(done, repaint, shared) {
            *lock(&lane.jobs) = tx;
        }
        lane
    }

    /// Starts the thread; `None` if the system would not.
    fn start(
        &self,
        done: &Sender<WriteDone>,
        repaint: &Arc<dyn Fn() + Send + Sync>,
        shared: &Arc<Shared>,
    ) -> Option<Sender<(WriteJob, u64)>> {
        let (tx, rx) = channel::<(WriteJob, u64)>();
        let (done, repaint, running, shared) =
            (done.clone(), repaint.clone(), self.running.clone(), shared.clone());
        std::thread::Builder::new()
            .name(self.name.into())
            .spawn(move || {
                for (job, seq) in rx {
                    lock(&running).job = job_file(&job).map(|f| (Instant::now(), f, false));
                    #[cfg(test)]
                    if matches!(job, WriteJob::Die) {
                        panic!("test: the writer thread dies");
                    }
                    // A job that panics must not take the thread, the jobs behind it
                    // or the interface's bookkeeping with it: it is reported as failed.
                    let failed = failure_of(&job, "the file writer failed while writing this");
                    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(job, seq, &done, &shared)
                    }));
                    if ran.is_err() {
                        crate::log::info("a file write panicked; reported as failed");
                        if let Some(f) = failed {
                            let _ = done.send(f);
                        }
                    }
                    lock(&running).job = None;
                    repaint();
                }
            })
            .ok()?;
        Some(tx)
    }

    /// Queues a job. If the thread has died, starts it again, once, and says so in the
    /// log. Nothing here touches the disk: if it cannot be started the job comes back
    /// to be reported as failed.
    fn submit(
        &self,
        job: WriteJob,
        seq: u64,
        done: &Sender<WriteDone>,
        repaint: &Arc<dyn Fn() + Send + Sync>,
        shared: &Arc<Shared>,
    ) -> Result<(), WriteJob> {
        let mut jobs = lock(&self.jobs);
        let item = match jobs.send((job, seq)) {
            Ok(()) => return Ok(()),
            Err(e) => e.0,
        };
        crate::log::info(&format!("the file writer ({}) stopped; starting it again", self.name));
        // Whatever it was in the middle of is lost with it.
        lock(&self.running).job = None;
        let Some(tx) = self.start(done, repaint, shared) else {
            crate::log::info(&format!("the file writer ({}) could not be started", self.name));
            return Err(item.0);
        };
        *jobs = tx;
        jobs.send(item).map_err(|e| e.0.0)
    }
}

/// Where a job goes: the autosaves (and removing their files, so a removal always
/// follows a write of the same file) on one thread, everything else on the other.
fn is_autosave_lane(job: &WriteJob) -> bool {
    match job {
        WriteJob::Autosave { .. }
        | WriteJob::AutosaveOf { .. }
        | WriteJob::Remove(_)
        | WriteJob::RemoveOlder { .. } => true,
        #[cfg(test)]
        WriteJob::Stall(_) => true,
        #[cfg(test)]
        WriteJob::Panic(inner) => is_autosave_lane(inner),
        _ => false,
    }
}

pub struct Writer {
    /// Sessions, preferences and backups.
    main: Lane,
    /// Autosaves.
    auto: Lane,
    done_tx: Sender<WriteDone>,
    done: Receiver<WriteDone>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    shared: Arc<Shared>,
    /// Numbers the jobs in the order they are asked for.
    seq: AtomicU64,
}

impl Writer {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (done_tx, done) = channel();
        let shared = Arc::new(Shared::default());
        Writer {
            main: Lane::new("bubble-writer", &done_tx, &repaint, &shared),
            auto: Lane::new("bubble-autosave", &done_tx, &repaint, &shared),
            done_tx,
            done,
            repaint,
            shared,
            seq: AtomicU64::new(0),
        }
    }

    /// Queues a job. If its thread has died it is started again; if that fails the
    /// job is reported as failed (on the status line or in an alert). The disk is
    /// never touched on the caller's thread.
    pub fn submit(&self, job: WriteJob) {
        let lane = if is_autosave_lane(&job) { &self.auto } else { &self.main };
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sent = lane.submit(job, seq, &self.done_tx, &self.repaint, &self.shared);
        if let Err(job) = sent {
            if let Some(done) = failure_of(&job, "the file writer could not be started") {
                let _ = self.done_tx.send(done);
            }
            (self.repaint)();
        }
    }

    /// The file whose write has been going on for over `limit` (a stuck disk), and
    /// whether this is the first time it is asked (so it is logged once). Either
    /// thread's.
    pub fn slow(&self, limit: Duration) -> Option<(String, bool)> {
        let now = Instant::now();
        let ask = |lane: &Lane| lock(&lane.running).slow(now, limit);
        // A newly slow one is returned first, leaving the other's news for next time.
        let a = ask(&self.main);
        if matches!(a, Some((_, true))) {
            return a;
        }
        let b = ask(&self.auto);
        if matches!(b, Some((_, true))) {
            return b;
        }
        a.or(b)
    }

    /// Asks for the autosave files of the saves that have finished to be removed, on
    /// the autosave thread behind any write of theirs still going. Those of an autosave
    /// asked for after the save are kept (see `WriteJob::RemoveOlder`).
    fn remove_replaced_autosaves(&self) {
        let saved = std::mem::take(&mut *lock(&self.shared.after_save));
        for (paths, cutoff) in saved {
            self.submit(WriteJob::RemoveOlder { paths, cutoff });
        }
    }

    /// Files written since the last call.
    pub fn finished(&self) -> Vec<WriteDone> {
        // Results first: a save's removals are noted before its result is sent, so
        // every result collected here has its removals ready to be asked for.
        let done = self.done.try_iter().collect();
        self.remove_replaced_autosaves();
        done
    }

    /// Waits for everything queued on both threads (Bubble is quitting), `FINISH_WAIT`
    /// in all. The saves' autosave removals are asked for in between, once the
    /// session threads' saves are safely down.
    pub fn finish(&self) {
        let deadline = Instant::now() + FINISH_WAIT;
        let wait_for = |lane: &Lane| {
            let (ack, wait) = channel();
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let job = WriteJob::Finish(ack);
            if lane
                .submit(job, seq, &self.done_tx, &self.repaint, &self.shared)
                .is_err()
            {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            wait.recv_timeout(left).is_ok()
        };
        let mut all = wait_for(&self.main);
        self.remove_replaced_autosaves();
        all &= wait_for(&self.auto);
        if !all {
            crate::log::info("quitting with a file still being written");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writer() -> Writer {
        Writer::new(Arc::new(|| {}))
    }

    #[test]
    fn a_session_is_written_and_only_then_its_autosave_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (file, auto) = (dir.path().join("a.bubble"), dir.path().join("a.autosave"));
        std::fs::write(&auto, "old").unwrap();
        let w = writer();
        w.submit(WriteJob::Session {
            path: file.clone(),
            bytes: b"new".to_vec(),
            then_remove: vec![auto.clone()],
        });
        w.finish();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert!(!auto.exists());
        assert!(matches!(
            w.finished().as_slice(),
            [WriteDone::Session { result: Ok(()), .. }]
        ));
    }

    #[test]
    fn a_failed_save_keeps_its_autosave_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let auto = dir.path().join("a.autosave");
        std::fs::write(&auto, "old").unwrap();
        // A file where the session's folder would have to be.
        let blocker = dir.path().join("not-a-folder");
        std::fs::write(&blocker, "").unwrap();
        let w = writer();
        w.submit(WriteJob::Session {
            path: blocker.join("a.bubble"),
            bytes: b"new".to_vec(),
            then_remove: vec![auto.clone()],
        });
        w.finish();
        assert!(auto.exists());
        assert!(matches!(
            w.finished().as_slice(),
            [WriteDone::Session { result: Err(_), .. }]
        ));
    }

    #[test]
    fn a_long_write_is_slow_once_and_then_not_at_all() {
        let t0 = Instant::now();
        let limit = Duration::from_secs(10);
        let mut r = Running::default();
        assert!(r.slow(t0, limit).is_none());
        r.job = Some((t0, "a.bubble".into(), false));
        assert!(r.slow(t0 + Duration::from_secs(5), limit).is_none());
        assert_eq!(
            r.slow(t0 + Duration::from_secs(11), limit),
            Some(("a.bubble".into(), true))
        );
        assert_eq!(
            r.slow(t0 + Duration::from_secs(20), limit),
            Some(("a.bubble".into(), false))
        );
        r.job = None;
        assert!(r.slow(t0 + Duration::from_secs(30), limit).is_none());
    }

    #[test]
    fn jobs_run_in_the_order_asked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.autosave");
        let w = writer();
        w.submit(WriteJob::Autosave {
            path: file.clone(),
            bytes: b"first".to_vec(),
        });
        w.submit(WriteJob::Remove(vec![file.clone()]));
        w.submit(WriteJob::Autosave {
            path: file.clone(),
            bytes: b"last".to_vec(),
        });
        w.finish();
        assert_eq!(std::fs::read(&file).unwrap(), b"last");
    }

    #[test]
    fn a_stuck_autosave_does_not_hold_up_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bubble");
        let w = writer();
        let (release, stalled) = channel();
        w.submit(WriteJob::Stall(stalled));
        w.submit(WriteJob::Session {
            path: file.clone(),
            bytes: b"saved".to_vec(),
            then_remove: vec![],
        });
        let t = Instant::now();
        let mut got = false;
        while t.elapsed() < Duration::from_secs(5) && !got {
            got = w
                .finished()
                .iter()
                .any(|d| matches!(d, WriteDone::Session { result: Ok(()), .. }));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(got, "the save waited for the stuck autosave thread");
        assert_eq!(std::fs::read(&file).unwrap(), b"saved");
        // The stuck one is named for the status line.
        assert_eq!(
            w.slow(Duration::ZERO),
            Some(("stalled.test".to_string(), true))
        );
        drop(release);
        w.finish();
    }

    #[test]
    fn a_save_that_replaces_an_autosave_removes_it_even_after_a_late_autosave_write() {
        let dir = tempfile::tempdir().unwrap();
        let (file, auto) = (dir.path().join("a.bubble"), dir.path().join("a.autosave"));
        let w = writer();
        let (release, stalled) = channel();
        w.submit(WriteJob::Stall(stalled));
        // An autosave waiting behind the stuck one.
        w.submit(WriteJob::Autosave {
            path: auto.clone(),
            bytes: b"late".to_vec(),
        });
        w.submit(WriteJob::Session {
            path: file,
            bytes: b"saved".to_vec(),
            then_remove: vec![auto.clone()],
        });
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5)
            && !w
                .finished()
                .iter()
                .any(|d| matches!(d, WriteDone::Session { .. }))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(release);
        w.finish();
        let _ = w.finished();
        w.finish();
        assert!(!auto.exists(), "the old autosave came back");
    }

    #[test]
    fn a_dead_writer_thread_is_started_again_not_replaced_by_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bubble");
        let w = writer();
        w.submit(WriteJob::Die);
        std::thread::sleep(Duration::from_millis(300));
        w.submit(WriteJob::Session {
            path: file.clone(),
            bytes: b"after".to_vec(),
            then_remove: vec![],
        });
        w.finish();
        assert_eq!(std::fs::read(&file).unwrap(), b"after");
    }

    #[test]
    fn a_save_never_removes_an_autosave_of_newer_edits() {
        let dir = tempfile::tempdir().unwrap();
        let (file, auto) = (dir.path().join("a.bubble"), dir.path().join("a.autosave"));
        std::fs::write(&auto, "old").unwrap();
        let w = writer();
        let (release, stalled) = channel();
        w.submit(WriteJob::Stall(stalled));
        w.submit(WriteJob::Session {
            path: file,
            bytes: b"saved".to_vec(),
            then_remove: vec![auto.clone()],
        });
        // Edits after the save began: their autosave was asked for after it.
        w.submit(WriteJob::Autosave {
            path: auto.clone(),
            bytes: b"newer".to_vec(),
        });
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5)
            && !w
                .finished()
                .iter()
                .any(|d| matches!(d, WriteDone::Session { .. }))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(release);
        w.finish();
        assert_eq!(std::fs::read(&auto).unwrap(), b"newer");
    }

    #[test]
    fn a_job_that_panics_is_reported_failed_and_the_jobs_behind_it_still_run() {
        let dir = tempfile::tempdir().unwrap();
        let (file, other) = (dir.path().join("a.bubble"), dir.path().join("b.bubble"));
        let w = writer();
        w.submit(WriteJob::Panic(Box::new(WriteJob::Session {
            path: file.clone(),
            bytes: b"lost".to_vec(),
            then_remove: vec![],
        })));
        w.submit(WriteJob::Panic(Box::new(WriteJob::Autosave {
            path: dir.path().join("a.autosave"),
            bytes: vec![],
        })));
        w.submit(WriteJob::Session {
            path: other.clone(),
            bytes: b"kept".to_vec(),
            then_remove: vec![],
        });
        w.finish();
        let done = w.finished();
        assert!(done.iter().any(|d| matches!(
            d,
            WriteDone::Session { path, result: Err(_) } if *path == file
        )));
        assert!(done
            .iter()
            .any(|d| matches!(d, WriteDone::Autosave(Err(_)))));
        assert!(done.iter().any(|d| matches!(
            d,
            WriteDone::Session { path, result: Ok(()) } if *path == other
        )));
        assert_eq!(std::fs::read(&other).unwrap(), b"kept");
        // Nothing is left marked as being written.
        assert!(w.slow(Duration::ZERO).is_none());
    }

    // ---- the saving threads under load ----
    //
    // `Writer` is not `Sync` (it owns the receiving end of the results), so threads share
    // it through a `Mutex`: the lock is held only for a call, as `submit` never waits.
    // Every test runs under a watchdog, so a deadlock fails the test instead of hanging it.

    use crate::testutil::{repeat, with_watchdog};
    use std::sync::atomic::AtomicU64;
    use std::sync::{Barrier, Mutex};

    /// What the interface would have been told about finished writes, gathered by polling.
    #[derive(Default)]
    struct Told {
        sessions: usize,
        autosaves: usize,
        prefs: usize,
        failed: usize,
    }

    impl Told {
        fn take(&mut self, w: &Writer) {
            for done in w.finished() {
                match done {
                    WriteDone::Session { result: Ok(()), .. } => self.sessions += 1,
                    WriteDone::Autosave(Ok(())) => self.autosaves += 1,
                    WriteDone::Prefs(Ok(())) => self.prefs += 1,
                    WriteDone::Session { .. } | WriteDone::Autosave(_) | WriteDone::Prefs(_) => {
                        self.failed += 1
                    }
                    WriteDone::Backup => {}
                }
            }
        }
    }

    const THREADS: usize = 4;
    const JOBS: usize = 6;

    /// One round: several threads submit sessions and autosaves at once while the
    /// "interface" polls for results. Panics if anything is lost, out of order or stuck.
    fn storm_round(dir: &std::path::Path) {
        let w = Arc::new(Mutex::new(writer()));
        let barrier = Arc::new(Barrier::new(THREADS));
        let threads: Vec<_> = (0..THREADS)
            .map(|t| {
                let (w, barrier, dir) = (w.clone(), barrier.clone(), dir.to_path_buf());
                std::thread::spawn(move || {
                    let session = dir.join(format!("s{t}.bubble"));
                    let auto = dir.join(format!("a{t}.autosave"));
                    let submit = |job| lock(&w).submit(job);
                    barrier.wait();
                    for k in 0..JOBS {
                        submit(WriteJob::Session {
                            path: session.clone(),
                            bytes: k.to_string().into_bytes(),
                            then_remove: vec![],
                        });
                        submit(WriteJob::Autosave {
                            path: auto.clone(),
                            bytes: k.to_string().into_bytes(),
                        });
                    }
                    // The last two writes settle whether the autosave stays. An even
                    // thread autosaves and then saves (the autosave goes); an odd one saves
                    // and then autosaves edits made meanwhile (the autosave stays).
                    let save = WriteJob::Session {
                        path: session.clone(),
                        bytes: b"last".to_vec(),
                        then_remove: vec![auto.clone()],
                    };
                    let autosave = |bytes: &[u8]| WriteJob::Autosave {
                        path: auto.clone(),
                        bytes: bytes.to_vec(),
                    };
                    if t % 2 == 0 {
                        submit(autosave(b"before"));
                        submit(save);
                    } else {
                        submit(save);
                        submit(autosave(b"after"));
                    }
                })
            })
            .collect();
        // The interface polls while they submit, as it does every frame.
        let mut told = Told::default();
        while !threads.iter().all(|t| t.is_finished()) {
            told.take(&lock(&w));
            std::thread::yield_now();
        }
        for t in threads {
            t.join().expect("a submitting thread panicked");
        }
        // Quit: wait for everything, let the saves' removals be asked for, wait again.
        lock(&w).finish();
        told.take(&lock(&w));
        lock(&w).finish();
        told.take(&lock(&w));

        // Nothing lost, nothing failed: one result for every write submitted.
        assert_eq!(told.failed, 0);
        assert_eq!(told.sessions, THREADS * (JOBS + 1), "a save was lost");
        assert_eq!(told.autosaves, THREADS * (JOBS + 1), "an autosave was lost");
        // Each submitter's own writes ran in the order it asked.
        for t in 0..THREADS {
            let session = dir.join(format!("s{t}.bubble"));
            let auto = dir.join(format!("a{t}.autosave"));
            assert_eq!(std::fs::read(&session).unwrap(), b"last", "thread {t}: saves out of order");
            if t % 2 == 0 {
                assert!(!auto.exists(), "thread {t}: an autosave older than its save stayed");
            } else {
                assert_eq!(
                    std::fs::read(&auto).unwrap(),
                    b"after",
                    "thread {t}: a newer autosave was removed or reordered"
                );
            }
        }
    }

    #[test]
    fn submitters_on_several_threads_keep_order_lose_nothing_and_never_deadlock() {
        repeat(submitters_on_several_threads_keep_order_lose_nothing_and_never_deadlock_once);
    }

    fn submitters_on_several_threads_keep_order_lose_nothing_and_never_deadlock_once() {
        with_watchdog("writer storm", Duration::from_secs(60), || {
            let start = Instant::now();
            let mut rounds = 0;
            // Round after round with fresh writers (a slow machine does fewer, but at
            // least two), so an occasional bad interleaving has many chances to show.
            while rounds < 2 || (rounds < 12 && start.elapsed() < Duration::from_millis(2500)) {
                let dir = tempfile::tempdir().unwrap();
                storm_round(dir.path());
                rounds += 1;
            }
        });
    }

    #[test]
    fn submitting_and_polling_never_wait_on_stalled_lanes_and_all_lands_when_they_free() {
        repeat(submitting_and_polling_never_wait_on_stalled_lanes_and_all_lands_when_they_free_once);
    }

    fn submitting_and_polling_never_wait_on_stalled_lanes_and_all_lands_when_they_free_once() {
        with_watchdog("stalled lanes", Duration::from_secs(60), || {
            let dir = tempfile::tempdir().unwrap();
            let w = Arc::new(Mutex::new(writer()));
            let (release_saves, saves) = channel();
            let (release_autosaves, autosaves) = channel();
            {
                let w = lock(&w);
                w.submit(WriteJob::StallSaves(saves));
                w.submit(WriteJob::Stall(autosaves));
            }
            // Many threads submit behind the stuck jobs; the longest wait for any call is
            // kept. The lanes are stuck until released below, so a submit that waited for
            // them would never come back, and the watchdog would say so.
            let worst = Arc::new(AtomicU64::new(0));
            let threads: Vec<_> = (0..THREADS)
                .map(|t| {
                    let (w, worst, dir) = (w.clone(), worst.clone(), dir.path().to_path_buf());
                    std::thread::spawn(move || {
                        for k in 0..JOBS {
                            let jobs = [
                                WriteJob::Session {
                                    path: dir.join(format!("s{t}.bubble")),
                                    bytes: k.to_string().into_bytes(),
                                    then_remove: vec![],
                                },
                                WriteJob::Autosave {
                                    path: dir.join(format!("a{t}.autosave")),
                                    bytes: k.to_string().into_bytes(),
                                },
                                WriteJob::Prefs {
                                    path: dir.join(format!("p{t}.json")),
                                    bytes: k.to_string().into_bytes(),
                                },
                            ];
                            for job in jobs {
                                let t0 = Instant::now();
                                lock(&w).submit(job);
                                worst.fetch_max(t0.elapsed().as_micros() as u64, Ordering::SeqCst);
                            }
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            // The interface's own per-frame calls do not wait either, and the stuck writes
            // are reported as slow (once a lane has picked its stuck job up).
            let mut told = Told::default();
            let mut slowest_poll = Duration::ZERO;
            let began = Instant::now();
            let slow = loop {
                let t0 = Instant::now();
                told.take(&lock(&w));
                let slow = lock(&w).slow(Duration::ZERO);
                slowest_poll = slowest_poll.max(t0.elapsed());
                if slow.is_some() || began.elapsed() > Duration::from_secs(10) {
                    break slow;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert!(slow.is_some(), "the stuck writes are not reported as slow");
            assert!(slowest_poll < Duration::from_secs(1), "polling waited {slowest_poll:?}");
            assert!(
                Duration::from_micros(worst.load(Ordering::SeqCst)) < Duration::from_secs(1),
                "a submit waited {} us for a stuck lane",
                worst.load(Ordering::SeqCst)
            );
            // Nothing was written while both lanes were held.
            assert!(!dir.path().join("s0.bubble").exists());
            assert!(!dir.path().join("a0.autosave").exists());
            assert!(!dir.path().join("p0.json").exists());

            // Free them: everything queued is written, each file ends as its submitter
            // last asked, and each write is reported.
            drop(release_saves);
            drop(release_autosaves);
            lock(&w).finish();
            told.take(&lock(&w));
            lock(&w).finish();
            told.take(&lock(&w));
            let last = (JOBS - 1).to_string().into_bytes();
            for t in 0..THREADS {
                for file in [format!("s{t}.bubble"), format!("a{t}.autosave"), format!("p{t}.json")] {
                    assert_eq!(std::fs::read(dir.path().join(&file)).unwrap(), last, "{file}");
                }
            }
            assert_eq!((told.sessions, told.autosaves, told.prefs), (THREADS * JOBS, THREADS * JOBS, THREADS * JOBS));
            assert_eq!(told.failed, 0);
        });
    }

    #[test]
    fn quitting_waits_for_every_queued_write_on_both_lanes() {
        repeat(quitting_waits_for_every_queued_write_on_both_lanes_once);
    }

    fn quitting_waits_for_every_queued_write_on_both_lanes_once() {
        with_watchdog("quit with writes in flight", Duration::from_secs(60), || {
            let dir = tempfile::tempdir().unwrap();
            let (file, auto) = (dir.path().join("a.bubble"), dir.path().join("a.autosave"));
            let w = Arc::new(Mutex::new(writer()));
            let (release_saves, saves) = channel();
            let (release_autosaves, autosaves) = channel();
            {
                let w = lock(&w);
                w.submit(WriteJob::StallSaves(saves));
                w.submit(WriteJob::Stall(autosaves));
                // Written only once the stuck jobs ahead of them are let go.
                w.submit(WriteJob::Session {
                    path: file.clone(),
                    bytes: b"saved".to_vec(),
                    then_remove: vec![],
                });
                w.submit(WriteJob::Autosave {
                    path: auto.clone(),
                    bytes: b"edits".to_vec(),
                });
            }
            // Quitting, on its own thread as the interface would not be free to wait.
            let (returned, returned_rx) = channel();
            let quitter = {
                let w = w.clone();
                std::thread::spawn(move || {
                    lock(&w).finish();
                    let _ = returned.send(Instant::now());
                })
            };
            // It cannot come back while both lanes are stuck (this holds however slowly
            // the other thread gets going: it can only be too early to prove anything).
            assert!(
                returned_rx.recv_timeout(Duration::from_millis(150)).is_err(),
                "finish() came back with writes still queued behind stuck jobs"
            );
            let released_at = Instant::now();
            drop(release_saves);
            drop(release_autosaves);
            let came_back = returned_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("finish() never came back once the lanes were free");
            quitter.join().unwrap();
            assert!(came_back >= released_at);
            // When it did, both files were already there.
            assert_eq!(std::fs::read(&file).unwrap(), b"saved");
            assert_eq!(std::fs::read(&auto).unwrap(), b"edits");
        });
    }
}
