//! A loom MODEL of the ordering protocol of the writer lanes in `src/writer.rs`. It is a
//! model, NOT a test of that code: the real `Writer` uses std threads, channels, the
//! clock and the disk, none of which loom can drive, so the protocol is re-stated here
//! with loom's threads, locks and condition variables, and the files are numbers. If
//! `writer.rs` changes its protocol, change this model with it.
//!
//! What is modelled (names follow `writer.rs`):
//! - two lanes, each a FIFO queue with its own consumer thread, running one job at a time;
//!   autosaves and `RemoveOlder` go to the autosave lane, sessions to the other;
//! - job numbering: `submit` takes the next number (`fetch_add`) and THEN queues the job,
//!   as a separate step, exactly as `Writer::submit` does;
//! - a session that has run notes its `then_remove` files with its own number
//!   (`after_save`); `finished()`/`finish()` turn those notes into `RemoveOlder` jobs on
//!   the autosave lane; `RemoveOlder` spares a file whose last autosave carries a number
//!   above the cutoff (`written`);
//! - `finish()`: a `Finish` job on the session lane, wait for its ack, ask for the
//!   removals, a `Finish` job on the autosave lane, wait for its ack. The 10 second shared
//!   deadline is NOT modelled (loom has no clock); the waits here are unbounded, so loom
//!   reporting no deadlock shows that `finish()` always gets its acks, not that it does so
//!   in time.
//!
//! Not modelled: the lane thread dying and restarting, panicking jobs, write errors,
//! `Remove`, the done channel, `slow()`.
//!
//! Run it on a Windows PC (PowerShell, in the repository folder; `--release` because loom
//! is slow in debug builds; use a separate target folder so the flag does not rebuild the
//! normal one):
//!   $env:RUSTFLAGS = "--cfg loom"; $env:CARGO_TARGET_DIR = "C:\loom-target"
//!   cargo test --release -p bubble-core --test writer_loom
//!   Remove-Item Env:RUSTFLAGS; Remove-Item Env:CARGO_TARGET_DIR
//! `$env:LOOM_MAX_PREEMPTIONS` (default 2 here) widens the search; `$env:LOOM_LOG=1`
//! traces a failing interleaving.
#![cfg(loom)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool as StdAtomicBool, Ordering::SeqCst as StdSeqCst};

use loom::sync::atomic::{AtomicU64, Ordering::SeqCst};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread::{self, JoinHandle};

/// Files are numbered; 0 is "no autosave of it on disk", otherwise the number of the job
/// that last wrote it (`Shared::written` in the real code, which also tracks existence).
const FILES: usize = 2;

type Seq = u64;

/// `Finish`'s acknowledgement (a channel in the real code).
struct Ack {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Ack {
    fn new() -> Arc<Ack> {
        Arc::new(Ack { done: Mutex::new(false), cv: Condvar::new() })
    }
    fn signal(&self) {
        *self.done.lock().unwrap() = true;
        self.cv.notify_all();
    }
    fn wait(&self) {
        let mut g = self.done.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }
}

enum Job {
    Autosave { file: usize },
    Session { then_remove: Vec<usize> },
    RemoveOlder { files: Vec<usize>, cutoff: Seq },
    Finish(Arc<Ack>),
}

/// A lane's queue (the channel and the `jobs` lock around its sender) and its closing.
struct Lane {
    queue: Mutex<(VecDeque<(Job, Seq)>, bool)>,
    cv: Condvar,
}

impl Lane {
    fn new() -> Arc<Lane> {
        Arc::new(Lane { queue: Mutex::new((VecDeque::new(), false)), cv: Condvar::new() })
    }
    fn send(&self, job: Job, seq: Seq) {
        self.queue.lock().unwrap().0.push_back((job, seq));
        self.cv.notify_one();
    }
    fn close(&self) {
        self.queue.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
    /// The next job, waiting for one; `None` once closed and empty.
    fn next(&self) -> Option<(Job, Seq)> {
        let mut g = self.queue.lock().unwrap();
        loop {
            if let Some(item) = g.0.pop_front() {
                return Some(item);
            }
            if g.1 {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }
}

#[derive(Default)]
struct Shared {
    /// `(files, number of the save)`, noted by a session that has run.
    after_save: Mutex<Vec<(Vec<usize>, Seq)>>,
    /// The number of the last autosave written to each file; 0 for none.
    written: Mutex<[Seq; FILES]>,
    /// What ran on the autosave lane, in order: `(file, number)` of each autosave.
    autosave_ran: Mutex<Vec<(usize, Seq)>>,
    /// What ran on the session lane, in order: the number of each session.
    session_ran: Mutex<Vec<Seq>>,
}

struct Writer {
    main: Arc<Lane>,
    auto: Arc<Lane>,
    seq: AtomicU64,
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn run(job: Job, seq: Seq, shared: &Shared) {
    match job {
        Job::Autosave { file } => {
            shared.written.lock().unwrap()[file] = seq;
            shared.autosave_ran.lock().unwrap().push((file, seq));
        }
        Job::Session { then_remove } => {
            if !then_remove.is_empty() {
                shared.after_save.lock().unwrap().push((then_remove, seq));
            }
            shared.session_ran.lock().unwrap().push(seq);
        }
        Job::RemoveOlder { files, cutoff } => {
            let mut written = shared.written.lock().unwrap();
            for f in files {
                if written[f] > cutoff {
                    continue;
                }
                written[f] = 0;
            }
        }
        Job::Finish(ack) => ack.signal(),
    }
}

impl Writer {
    /// `session_lane: false` starts only the autosave lane's thread (to keep a model
    /// small); nothing may then be sent to the session lane.
    fn new(session_lane: bool) -> Arc<Writer> {
        let shared = Arc::new(Shared::default());
        let (main, auto) = (Lane::new(), Lane::new());
        let mut threads = Vec::new();
        for (lane, is_auto) in [(main.clone(), false), (auto.clone(), true)] {
            if !is_auto && !session_lane {
                continue;
            }
            let shared = shared.clone();
            threads.push(thread::spawn(move || {
                while let Some((job, seq)) = lane.next() {
                    run(job, seq, &shared);
                }
            }));
        }
        Arc::new(Writer { main, auto, seq: AtomicU64::new(0), shared, threads: Mutex::new(threads) })
    }

    fn lane_of(&self, job: &Job) -> &Arc<Lane> {
        match job {
            Job::Autosave { .. } | Job::RemoveOlder { .. } => &self.auto,
            _ => &self.main,
        }
    }

    /// `Writer::submit`: take the next number, then (separately) queue the job.
    fn submit(&self, job: Job) -> Seq {
        let seq = self.seq.fetch_add(1, SeqCst) + 1;
        self.lane_of(&job).send(job, seq);
        seq
    }

    fn remove_replaced_autosaves(&self) {
        let saved = std::mem::take(&mut *self.shared.after_save.lock().unwrap());
        for (files, cutoff) in saved {
            self.submit(Job::RemoveOlder { files, cutoff });
        }
    }

    /// The interface's per-frame poll (the part of `finished()` that matters here).
    fn finished(&self) {
        self.remove_replaced_autosaves();
    }

    /// `Writer::finish` without the deadline.
    fn finish(&self) {
        let wait_for = |lane: &Arc<Lane>| {
            let ack = Ack::new();
            let seq = self.seq.fetch_add(1, SeqCst) + 1;
            lane.send(Job::Finish(ack.clone()), seq);
            ack.wait();
        };
        wait_for(&self.main);
        self.remove_replaced_autosaves();
        wait_for(&self.auto);
    }

    /// Ends the model's lane threads (the real ones live as long as the program).
    fn shutdown(&self) {
        self.main.close();
        self.auto.close();
        for t in std::mem::take(&mut *self.threads.lock().unwrap()) {
            t.join().unwrap();
        }
    }
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    if b.preemption_bound.is_none() {
        b.preemption_bound = Some(2);
    }
    if std::env::var_os("LOOM_MAX_BRANCHES").is_none() {
        b.max_branches = 20_000;
    }
    b.check(f);
}

/// One submitter (the interface's save path) autosaves file 0, saves the session (which
/// replaces file 0's autosave) and, if `edit_after`, autosaves file 0 again (edits made
/// once the save began) while the interface thread polls, then quits with `finish()`.
fn save_and_quit(edit_after: bool) {
    let w = Writer::new(true);
    let submitter = {
        let w = w.clone();
        thread::spawn(move || {
            w.submit(Job::Autosave { file: 0 });
            w.submit(Job::Session { then_remove: vec![0] });
            edit_after.then(|| w.submit(Job::Autosave { file: 0 }))
        })
    };
    w.finished(); // a frame's poll, at any point while the submitter works
    let last_edit = submitter.join().unwrap();
    w.finish(); // quitting
    let written = *w.shared.written.lock().unwrap();
    match last_edit {
        // The edit was asked for after the save: it must survive every RemoveOlder.
        Some(seq) => assert_eq!(written[0], seq, "an autosave newer than the save was removed or not written"),
        // Nothing newer: after ONE finish() the autosave the save replaced is gone.
        None => assert_eq!(written[0], 0, "the autosave the save replaced was left behind"),
    }
    assert!(w.shared.after_save.lock().unwrap().is_empty(), "a save's removal was never asked for");
    w.shutdown();
}

/// The "remove older than N" rule: an autosave asked for before a save goes, one asked
/// for after it stays, however the removal, the autosaves and the polls interleave, and
/// one `finish()` is enough to get the removal done.
#[test]
fn the_save_removes_older_autosaves_and_spares_newer_ones() {
    model(|| save_and_quit(false));
    model(|| save_and_quit(true));
}

/// `finish()` waits for both lanes: when it returns, everything asked for before it, on
/// either lane, has run, in the order asked on each lane, and the removal of the saved
/// session's autosave (asked for by `finish()` itself, between its two waits) is done.
#[test]
fn finish_returns_only_after_both_lanes_have_run_everything_asked_before_it() {
    model(|| {
        let w = Writer::new(true);
        let a = w.submit(Job::Autosave { file: 0 });
        let s = w.submit(Job::Session { then_remove: vec![0] });
        let b = w.submit(Job::Autosave { file: 1 });
        w.finish();
        let written = *w.shared.written.lock().unwrap();
        assert_eq!(written, [0, b], "file 0 is the save's, file 1 a newer autosave");
        assert_eq!(*w.shared.session_ran.lock().unwrap(), vec![s]);
        let ran = w.shared.autosave_ran.lock().unwrap().clone();
        assert_eq!(ran, vec![(0, a), (1, b)], "autosave lane out of order");
        w.shutdown();
    });
}

/// Numbering is unique and one submitter's jobs stay in the order it asked, on every
/// interleaving of two submitters.
#[test]
fn numbers_are_unique_and_each_submitters_jobs_keep_their_order() {
    model(|| {
        let w = Writer::new(false);
        let submit_two = |w: Arc<Writer>, file: usize| {
            thread::spawn(move || [w.submit(Job::Autosave { file }), w.submit(Job::Autosave { file })])
        };
        let (a, b) = (submit_two(w.clone(), 0), submit_two(w.clone(), 1));
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        w.shutdown(); // drains the queue first
        let mut all = vec![a[0], a[1], b[0], b[1]];
        all.sort();
        assert_eq!(all, vec![1, 2, 3, 4], "a number was used twice or skipped");
        let ran = w.shared.autosave_ran.lock().unwrap().clone();
        assert_eq!(ran.len(), 4, "a job was lost");
        for (file, mine) in [(0, a), (1, b)] {
            let order: Vec<Seq> = ran.iter().filter(|r| r.0 == file).map(|r| r.1).collect();
            assert_eq!(order, mine.to_vec(), "submitter {file}'s jobs ran out of order");
        }
    });
}

/// What the protocol does NOT promise, pinned so a change is noticed: because the number
/// is taken before the job is queued (two steps), two submitters racing can have the
/// higher number queued first, so a lane's order across submitters can differ from the
/// numbering. The "remove older" rule is built to be safe either way (it compares the
/// numbers of writes, not their order).
#[test]
fn across_submitters_the_queue_order_can_differ_from_the_numbering() {
    static SEEN: StdAtomicBool = StdAtomicBool::new(false);
    model(|| {
        let w = Writer::new(false);
        let one = |w: Arc<Writer>, file: usize| thread::spawn(move || w.submit(Job::Autosave { file }));
        let (a, b) = (one(w.clone(), 0), one(w.clone(), 1));
        a.join().unwrap();
        b.join().unwrap();
        w.shutdown();
        let ran = w.shared.autosave_ran.lock().unwrap().clone();
        if ran.windows(2).any(|p| p[0].1 > p[1].1) {
            SEEN.store(true, StdSeqCst);
        }
    });
    assert!(SEEN.load(StdSeqCst), "loom found no interleaving with the queue out of numbered order");
}
