//! A small text log of start-up and notable events, so a launch that never shows a
//! window (no console on Windows) can still be diagnosed. One file in the app's data
//! folder, `Logs/bubble.log`. When it passes 4 MB (at start-up or while running: Bubble
//! may run for weeks without a restart) it becomes `bubble.1.log`, the older ones move
//! up (`bubble.2.log`, `bubble.3.log`) and the oldest goes, so history is kept.
//!
//! Callers never wait for the disk: a line goes to a small queue and a thread of its
//! own writes it. If the queue is full (the disk is stuck) the line is dropped and
//! counted, and a later line says how many were lost.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Largest a log file grows before it is rotated.
const MAX_BYTES: u64 = 4_000_000;
/// Old files kept: `bubble.1.log` to `bubble.3.log`.
const OLD_FILES: u32 = 3;
/// Lines that can wait for the writing thread.
const QUEUE: usize = 4096;
/// How long a flush (before exit or a crash) waits for the disk.
const FLUSH_WAIT: Duration = Duration::from_millis(1500);

enum Msg {
    Line(String),
    /// Everything before this has been written when the sender is told.
    Flush(std::sync::mpsc::Sender<()>),
}

static TX: OnceLock<SyncSender<Msg>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
/// Lines dropped because the queue was full, not yet reported in the log.
static DROPPED: AtomicU64 = AtomicU64::new(0);
static PATH: OnceLock<PathBuf> = OnceLock::new();
/// A test aid's view of every line logged (the overnight soak counts failures and stalls
/// from it). Set only by the soak; it must be quick and must not log.
static TAP: OnceLock<fn(&str)> = OnceLock::new();

/// Lets `f` see every line logged from now on (once; a test aid).
pub fn set_tap(f: fn(&str)) {
    let _ = TAP.set(f);
}

/// Folder holding the log (and crash reports, one level up in `Crashes`).
pub fn dir() -> Option<PathBuf> {
    crate::dirs::data_dir().map(|d| d.join("Logs"))
}

/// The file being written, with the rotation.
struct Sink {
    path: PathBuf,
    file: Option<std::fs::File>,
    /// Bytes in the current file.
    written: u64,
    max: u64,
    /// Size at which the file is next rotated: `max`, or later after a rotation that
    /// could not be done (so it is not retried at every line).
    limit: u64,
}

fn old_path(path: &Path, n: u32) -> PathBuf {
    path.with_file_name(format!("bubble.{n}.log"))
}

impl Sink {
    /// Opens `path` for appending, rotating first if it is already past `max`.
    fn open(path: PathBuf, max: u64) -> Sink {
        let mut s = Sink {
            path,
            file: None,
            written: 0,
            max,
            limit: max,
        };
        s.written = std::fs::metadata(&s.path).map_or(0, |m| m.len());
        if s.written > s.limit {
            s.rotate();
        } else {
            s.reopen();
        }
        s
    }

    fn reopen(&mut self) {
        self.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .ok();
    }

    /// `bubble.log` becomes `bubble.1.log`, and so on; the oldest is dropped. The
    /// current file is never deleted: if it cannot be moved (a viewer has an old file
    /// open, say) it goes to a free dated name, and failing that it just keeps growing
    /// and the move is tried again after another 256 KB.
    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(old_path(&self.path, OLD_FILES));
        for n in (1..OLD_FILES).rev() {
            let _ = std::fs::rename(old_path(&self.path, n), old_path(&self.path, n + 1));
        }
        let dated = || {
            let when = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
            self.path.with_file_name(format!("bubble.{when}.log"))
        };
        let moved = std::fs::rename(&self.path, old_path(&self.path, 1)).is_ok()
            || {
                let to = dated();
                !to.exists() && std::fs::rename(&self.path, to).is_ok()
            };
        if moved {
            self.written = 0;
            self.limit = self.max;
        } else {
            self.limit = self.written + 262_144;
        }
        self.reopen();
    }

    fn write(&mut self, line: &str) {
        if self.written + line.len() as u64 > self.limit {
            self.rotate();
        }
        if let Some(f) = &mut self.file {
            let _ = f.write_all(line.as_bytes());
        }
        self.written += line.len() as u64;
    }

    fn flush(&mut self) {
        if let Some(f) = &mut self.file {
            let _ = f.flush();
        }
    }
}

/// The writing thread: takes what is queued, writes it in one go, then flushes.
/// `dropped` counts lines turned away by a full queue (the global [`DROPPED`] when
/// running for real; a test passes its own so tests do not share state).
fn writer(mut sink: Sink, rx: Receiver<Msg>, dropped: &AtomicU64) {
    let stamp = |t: Instant| format!("[{:8.3}]", t.duration_since(start()).as_secs_f64());
    while let Ok(first) = rx.recv() {
        let mut acks = Vec::new();
        let mut next = Some(first);
        while let Some(msg) = next.take().or_else(|| rx.try_recv().ok()) {
            match msg {
                Msg::Line(l) => sink.write(&l),
                Msg::Flush(ack) => acks.push(ack),
            }
        }
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            sink.write(&format!("{} {lost} log line(s) dropped\n", stamp(Instant::now())));
        }
        sink.flush();
        for a in acks {
            let _ = a.send(());
        }
    }
}

fn start() -> Instant {
    *START.get_or_init(Instant::now)
}

/// Which build this is ("built … UTC, commit …"), as given to `init`; empty before.
static BUILD: OnceLock<&'static str> = OnceLock::new();

/// Which build this is, for crash reports; "" if `init` has not run (tests).
pub fn build() -> &'static str {
    BUILD.get().copied().unwrap_or("")
}

/// Opens the log; call once, first thing in `main`, with which build this is (the
/// application's build stamp), which the first line records.
pub fn init(build: &'static str) {
    let _ = BUILD.set(build);
    start();
    let sink = dir().and_then(|d| {
        std::fs::create_dir_all(&d).ok()?;
        let path = d.join("bubble.log");
        // Rotated at start-up once it passes 1 MB, as before.
        let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000);
        let mut s = Sink::open(path.clone(), MAX_BYTES);
        if big && s.written > 0 {
            s.rotate();
        }
        let _ = PATH.set(path);
        Some(s)
    });
    if let Some(sink) = sink {
        let (tx, rx) = sync_channel(QUEUE);
        if std::thread::Builder::new()
            .name("bubble-log".into())
            .spawn(move || writer(sink, rx, &DROPPED))
            .is_ok()
        {
            let _ = TX.set(tx);
        }
    }
    info(&format!(
        "---- BubbleWorks {} ({build}) starting ({} {}) at {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S")
    ));
}

fn line(msg: &str) -> String {
    format!("[{:8.3}] {msg}\n", start().elapsed().as_secs_f64())
}

/// Appends a line, stamped with the seconds since start. Never fails and never waits:
/// if the queue is full the line is dropped and counted.
pub fn info(msg: &str) {
    if let Some(tap) = TAP.get() {
        tap(msg);
    }
    if let Some(tx) = TX.get() {
        queue_line(tx, &DROPPED, PATH.get().map(PathBuf::as_path), line(msg));
    }
}

/// The body of [`info`], with its state passed in (so tests can use their own).
fn queue_line(tx: &SyncSender<Msg>, dropped: &AtomicU64, path: Option<&Path>, text: String) {
    match tx.try_send(Msg::Line(text)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        // The writing thread has died: better a short direct write than losing
        // everything from here on.
        Err(TrySendError::Disconnected(Msg::Line(text))) => append_to(path, &text),
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Adds a line to the file from this thread (best effort; for when the queue cannot).
fn append_direct(text: &str) {
    append_to(PATH.get().map(PathBuf::as_path), text);
}

fn append_to(path: Option<&Path>, text: &str) {
    if let Some(p) = path
        && let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(p)
    {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Waits (a moment at most) until everything logged so far is on the disk. Call before
/// exiting.
pub fn flush() {
    if let Some(tx) = TX.get() {
        flush_queue(tx, FLUSH_WAIT);
    }
}

/// The body of [`flush`]: waits for the writer at most `limit`; if the queue is full
/// the flush is not even queued.
fn flush_queue(tx: &SyncSender<Msg>, limit: Duration) {
    let (ack, wait) = std::sync::mpsc::channel();
    if tx.try_send(Msg::Flush(ack)).is_ok() {
        let _ = wait.recv_timeout(limit);
    }
}

/// For a panic or crash on the main thread or at exit, which may be the last thing that
/// happens: the line is on the disk when this returns, or after a moment at most if the
/// disk is stuck. Not for other threads, which must not wait (they may hold the
/// session's lock): they use [`info`].
pub fn info_now(msg: &str) {
    if let Some(tap) = TAP.get() {
        tap(msg);
    }
    let text = line(msg);
    // The writing thread itself cannot wait for itself.
    if std::thread::current().name() == Some("bubble-log") {
        append_direct(&text);
        return;
    }
    write_now(TX.get(), PATH.get().map(PathBuf::as_path), text, FLUSH_WAIT);
}

/// The body of [`info_now`] (after its own-thread check), with its state passed in.
fn write_now(tx: Option<&SyncSender<Msg>>, path: Option<&Path>, text: String, limit: Duration) {
    if let Some(tx) = tx
        && tx.try_send(Msg::Line(text.clone())).is_ok()
    {
        flush_queue(tx, limit);
        return;
    }
    // The queue is full or gone: write it on a helper thread, waited for a moment only.
    let (done, wait) = std::sync::mpsc::channel();
    let path = path.map(Path::to_path_buf);
    if std::thread::Builder::new()
        .name("bubble-log-direct".into())
        .spawn(move || {
            append_to(path.as_deref(), &text);
            let _ = done.send(());
        })
        .is_ok()
    {
        let _ = wait.recv_timeout(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_file_moves_up_and_old_ones_are_kept_to_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        let mut s = Sink::open(path.clone(), 100);
        // Each round fills a file (60 bytes a line: two lines pass 100).
        for round in 0..6 {
            s.write(&format!("round {round} first {:-<40}\n", ""));
            s.write(&format!("round {round} second {:-<40}\n", ""));
        }
        s.flush();
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        assert!(read(&path).contains("round 5 second"));
        assert!(read(&old_path(&path, 1)).contains("round 5 first"));
        assert!(read(&old_path(&path, 2)).contains("round 4 second"));
        assert!(old_path(&path, 3).exists());
        assert!(!old_path(&path, 4).exists());
        // History is not thrown away: the oldest kept file holds an earlier round.
        assert!(!read(&old_path(&path, 3)).contains("round 0"));
    }

    #[test]
    fn a_log_that_cannot_be_moved_is_never_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        std::fs::write(&path, "history\n").unwrap();
        // Old names taken by folders with something in them: no rename can land there.
        for n in 1..=OLD_FILES {
            let d = old_path(&path, n);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("x"), "").unwrap();
        }
        let mut s = Sink::open(path.clone(), 4);
        s.write("more\n");
        s.flush();
        let all: String = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(all.contains("history") && all.contains("more"));
    }

    #[test]
    fn a_log_already_past_the_limit_is_rotated_when_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        std::fs::write(&path, "x".repeat(200)).unwrap();
        let mut s = Sink::open(path.clone(), 100);
        s.write("new\n");
        s.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(std::fs::read(old_path(&path, 1)).unwrap().len(), 200);
    }

    // ---- the queue, the writing thread and the bounded waits ----------------------
    //
    // The logger proper is a process-wide singleton (`TX`, `DROPPED`, `PATH`), which
    // tests must not touch: they would leak into each other when run in parallel. These
    // tests build their own queue, counter and file and call the same functions `info`,
    // `flush` and `info_now` are made of (`queue_line`, `flush_queue`, `write_now`).

    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::mpsc::sync_channel;

    /// Longest any test step may take on a slow PC before the test fails instead of hanging.
    const WATCHDOG: Duration = Duration::from_secs(20);

    /// A writing thread for a test, with its own counter of dropped lines.
    struct Writer {
        done: std::sync::mpsc::Receiver<()>,
    }

    fn start_writer(path: &Path, max: u64, rx: Receiver<Msg>, dropped: Arc<AtomicU64>) -> Writer {
        let sink = Sink::open(path.to_path_buf(), max);
        let (tx_done, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            writer(sink, rx, &dropped);
            let _ = tx_done.send(());
        });
        Writer { done }
    }

    impl Writer {
        /// The writer ends once every sender is gone; waits for it, within the watchdog.
        fn finish(self) {
            self.done
                .recv_timeout(WATCHDOG)
                .expect("the writing thread did not finish");
        }
    }

    /// Everything the writer has put on the disk once it has dealt with all that was
    /// queued before the call. A real wait for the acknowledgement, bounded.
    fn sync(tx: &SyncSender<Msg>) {
        let (ack, wait) = std::sync::mpsc::channel();
        // A blocking send: the writer is draining, so there is room soon.
        tx.send(Msg::Flush(ack)).unwrap();
        wait.recv_timeout(WATCHDOG).expect("the writer never acknowledged");
    }

    /// Runs `f` on a thread and returns how long it took; fails if it is not back within
    /// `limit` (a hang in the code under test must fail the test, not stall the run).
    fn within<F: FnOnce() + Send + 'static>(limit: Duration, f: F) -> Duration {
        let (done, wait) = std::sync::mpsc::channel();
        let t = Instant::now();
        std::thread::spawn(move || {
            f();
            let _ = done.send(());
        });
        wait.recv_timeout(limit)
            .unwrap_or_else(|_| panic!("did not return within {limit:?}"));
        t.elapsed()
    }

    fn lines_of(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_full_queue_drops_and_counts_and_a_later_line_says_how_many() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        let dropped = Arc::new(AtomicU64::new(0));
        let (tx, rx) = sync_channel(2);
        // No writer yet: nothing leaves the queue, so it fills.
        for i in 0..5 {
            queue_line(&tx, &dropped, Some(&path), format!("line {i}\n"));
        }
        assert_eq!(dropped.load(Ordering::Relaxed), 3, "3 of 5 do not fit in 2");

        // The disk comes back: the two that fit are written, then the loss is reported.
        let w = start_writer(&path, MAX_BYTES, rx, dropped.clone());
        sync(&tx);
        let lines = lines_of(&path);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "line 0");
        assert_eq!(lines[1], "line 1");
        assert!(lines[2].ends_with("3 log line(s) dropped"), "{}", lines[2]);
        assert_eq!(dropped.load(Ordering::Relaxed), 0, "reported, so counted afresh");

        // The queue takes lines again, and the loss is not reported twice.
        queue_line(&tx, &dropped, Some(&path), "line 5\n".into());
        sync(&tx);
        let lines = lines_of(&path);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3], "line 5");
        drop(tx);
        w.finish();
    }

    #[test]
    fn with_the_writing_thread_gone_a_line_is_appended_directly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        let mut sink = Sink::open(path.clone(), MAX_BYTES);
        sink.write("before\n");
        sink.flush();
        drop(sink);
        let dropped = AtomicU64::new(0);
        let (tx, rx) = sync_channel(4);
        drop(rx); // the writer died
        queue_line(&tx, &dropped, Some(&path), "after\n".into());
        assert_eq!(lines_of(&path), ["before", "after"]);
        assert_eq!(dropped.load(Ordering::Relaxed), 0, "not a drop: it was written");
        // No file known (the log never opened): nothing to write to, and no panic.
        queue_line(&tx, &dropped, None, "nowhere\n".into());
        assert_eq!(lines_of(&path), ["before", "after"]);
    }

    #[test]
    fn flush_and_info_now_are_quick_when_the_writer_keeps_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        let dropped = Arc::new(AtomicU64::new(0));
        let (tx, rx) = sync_channel(16);
        let w = start_writer(&path, MAX_BYTES, rx, dropped.clone());
        let (tx2, path2) = (tx.clone(), path.clone());
        let took = within(WATCHDOG, move || {
            queue_line(&tx2, &AtomicU64::new(0), Some(&path2), "queued\n".into());
            flush_queue(&tx2, Duration::from_secs(10));
            // Back only once the line is on the disk.
            assert_eq!(lines_of(&path2), ["queued"]);
            write_now(Some(&tx2), Some(&path2), "now\n".into(), Duration::from_secs(10));
            assert_eq!(lines_of(&path2), ["queued", "now"]);
        });
        assert!(took < Duration::from_secs(10), "waited for its whole limit: {took:?}");
        drop(tx);
        w.finish();
    }

    #[test]
    fn flush_and_info_now_return_within_their_bound_when_the_writer_is_stuck() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        std::fs::write(&path, "").unwrap();
        let limit = Duration::from_millis(300);
        // A "stuck disk": the receiver is alive and never reads (held until the end).
        let (tx, rx) = sync_channel::<Msg>(3);

        // Room in the queue: the flush is queued and waits, but only for the limit.
        let t2 = tx.clone();
        let took = within(WATCHDOG, move || flush_queue(&t2, limit));
        assert!(took >= limit / 2, "did not wait for the writer at all: {took:?}");
        assert!(took < limit + Duration::from_secs(5), "{took:?}");

        // The same for info_now: its line is queued and it waits for the limit only.
        let (t2, p2) = (tx.clone(), path.clone());
        let took = within(WATCHDOG, move || write_now(Some(&t2), Some(&p2), "stuck\n".into(), limit));
        assert!(took < limit + Duration::from_secs(5), "{took:?}");

        // The queue is now full (flush, line and the earlier flush's message are stuck in
        // it): a flush does not even wait, and info_now writes the line itself.
        let t2 = tx.clone();
        let took = within(WATCHDOG, move || flush_queue(&t2, limit));
        assert!(took < limit, "a flush into a full queue waited: {took:?}");
        let (t2, p2) = (tx.clone(), path.clone());
        let took = within(WATCHDOG, move || write_now(Some(&t2), Some(&p2), "direct\n".into(), limit));
        assert!(took < limit + Duration::from_secs(5), "{took:?}");
        assert_eq!(lines_of(&path), ["direct"], "the full queue's line went straight to the file");

        // No queue at all (the log never started) behaves the same: written directly.
        let p2 = path.clone();
        within(WATCHDOG, move || write_now(None, Some(&p2), "none\n".into(), limit));
        assert_eq!(lines_of(&path), ["direct", "none"]);
        drop(rx);
    }

    #[test]
    fn rotation_with_several_writers_keeps_every_line_that_was_not_dropped() {
        const THREADS: usize = 4;
        const PER_THREAD: usize = 150;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bubble.log");
        let dropped = Arc::new(AtomicU64::new(0));
        // About 600 lines of ~45 bytes against a 9 000 byte limit: two rotations, which
        // the three old files kept can all hold, so any missing line is a real loss.
        let (tx, rx) = sync_channel(1024);
        let w = start_writer(&path, 9_000, rx, dropped.clone());
        let producers: Vec<_> = (0..THREADS)
            .map(|t| {
                let (tx, dropped, path) = (tx.clone(), dropped.clone(), path.clone());
                std::thread::spawn(move || {
                    for i in 0..PER_THREAD {
                        let text = format!("w{t} n{i:04} {:-<24}\n", "");
                        queue_line(&tx, &dropped, Some(&path), text);
                    }
                })
            })
            .collect();
        for p in producers {
            p.join().unwrap();
        }
        sync(&tx);
        drop(tx);
        w.finish();

        assert!(path.is_file(), "the live file is gone");
        assert!(old_path(&path, 1).is_file(), "no rotation happened: the test proves nothing");
        assert!(!old_path(&path, OLD_FILES + 1).exists());
        // Read every file, newest content last, and sort the lines into ours and reports.
        let mut seen = Vec::new();
        let mut reported = 0u64;
        for n in (1..=OLD_FILES).rev() {
            if old_path(&path, n).is_file() {
                seen.extend(lines_of(&old_path(&path, n)));
            }
        }
        seen.extend(lines_of(&path));
        let mut unique = HashSet::new();
        for l in &seen {
            if let Some(n) = l.strip_suffix(" log line(s) dropped") {
                reported += n.rsplit(' ').next().unwrap().parse::<u64>().unwrap();
            } else {
                assert!(unique.insert(l.clone()), "a line was written twice: {l}");
            }
        }
        let missing = THREADS * PER_THREAD - unique.len();
        assert_eq!(missing as u64, reported, "{missing} lines gone but {reported} reported dropped");
        // Each thread's own lines stay in the order it sent them.
        for t in 0..THREADS {
            let mine: Vec<&String> = seen.iter().filter(|l| l.starts_with(&format!("w{t} "))).collect();
            assert!(mine.windows(2).all(|w| w[0] < w[1]), "thread {t} lines out of order");
        }
    }
}
