//! What happens when Bubble panics: a crash report is written, unsaved work is
//! autosaved if the session can be reached, and the next launch says so.
//!
//! The regular autosave (every 30 s) still covers a crash in which the session is
//! locked by the code that failed.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use bubble_control::Controller;

/// How an autosave that could not reach the session starts.
pub const BUSY: &str = "session busy";

/// Name of the file pointing at a report the user has not been told about.
const PENDING: &str = "pending";

thread_local! {
    /// Until when a panic on this thread writes no report ([`quiet_reports_for`]).
    static QUIET_UNTIL: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// For a thread that starts again after a panic: panics on it in the next `d` write
/// no crash report (each restart extends it), so a run of restarts leaves one report,
/// the first, not one each time. Contained as ever, and still logged by the thread.
pub fn quiet_reports_for(d: std::time::Duration) {
    QUIET_UNTIL.with(|q| q.set(Some(std::time::Instant::now() + d)));
}

/// Whether a panic on this thread now writes a report.
fn report_wanted() -> bool {
    QUIET_UNTIL.with(|q| q.get().is_none_or(|t| std::time::Instant::now() >= t))
}

/// Reports of background threads' panics still being written ([`finish_reports`]).
static WRITING: AtomicUsize = AtomicUsize::new(0);

/// One of them: counted until this goes, however its thread ends.
struct Writing;

impl Writing {
    fn new() -> Self {
        WRITING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        WRITING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Waits for crash reports still being written, at most `limit`: Bubble is about to end,
/// which would cut them short.
pub fn finish_reports(limit: std::time::Duration) {
    let until = std::time::Instant::now() + limit;
    while WRITING.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn crash_dir() -> Option<PathBuf> {
    crate::dirs::data_dir().map(|d| d.join("Crashes"))
}

/// Installs the panic hook. Runs on whichever thread panics, including the audio
/// thread, so it takes no lock it might wait on.
pub fn install(ctrl: Arc<Mutex<Controller>>, session_id: u64) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let on_main = std::thread::current().name() == Some("main");
        // Another thread's panic is contained and Bubble carries on, so it must not
        // slow that thread down: it may still hold the session lock (the hook runs
        // before unwinding), and turning a backtrace into text can take seconds on
        // Windows. Only the cheap capture happens here; a short-lived thread does the
        // formatting and writing. If it cannot start, no report is written. The session
        // is not saved either (the regular autosave covers it).
        if !on_main && !report_wanted() {
            previous(info);
            return;
        }
        if !on_main {
            let backtrace = std::backtrace::Backtrace::force_capture();
            let what = info.to_string();
            let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
            let writing = Writing::new();
            static REPORTS: AtomicUsize = AtomicUsize::new(1);
            let number = REPORTS.fetch_add(1, Ordering::SeqCst);
            let _ = std::thread::Builder::new()
                .name("bubble-crash-report".into())
                .spawn(move || {
                    let _writing = writing;
                    let report = format!(
                        "BubbleWorks {} ({}) crashed at {}\n\
                         OS: {} {}\n\
                         Thread: {thread}\n\
                         {what}\n\
                         Unsaved work: not needed (a background thread; BubbleWorks carries on)\n\n\
                         Backtrace:\n{backtrace}\n",
                        env!("CARGO_PKG_VERSION"),
                        crate::log::build(),
                        jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S %Z"),
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                    );
                    if let Some(file) = report_file(&format!("background {number}")) {
                        let _ = write_whole(&file, &report);
                    }
                });
            previous(info);
            return;
        }
        // The unsaved work and the report go to disk on a helper thread, waited for at
        // most a few seconds: a hung network folder or disk must not keep a crashed
        // Bubble on screen. The hook thread only captures the text.
        let (what, backtrace) = (info.to_string(), std::backtrace::Backtrace::force_capture());
        let ctrl = ctrl.clone();
        let began = std::time::Instant::now();
        let (done, wait) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("bubble-crash-save".into())
            .spawn(move || {
                let report = |saved: &str| {
                    format!(
                        "BubbleWorks {} ({}) crashed at {}\n\
                         OS: {} {}\n\
                         Thread: main\n\
                         {what}\n\
                         Unsaved work: {saved}\n\n\
                         Backtrace:\n{backtrace}\n",
                        env!("CARGO_PKG_VERSION"),
                        crate::log::build(),
                        jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S %Z"),
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                    )
                };
                // On the interface thread the report is also marked for the next launch
                // to mention. Written first without the unsaved work, in case saving hangs.
                let file = report_file("interface");
                write_report(&file, &report("not reached"));
                let saved = autosave_now(&ctrl, session_id);
                write_report(&file, &report(&saved));
                let _ = done.send(());
            });
        if spawned.is_ok() {
            let _ = wait.recv_timeout(CRASH_WAIT);
        }
        // Another thread's report, often what led to this one, within the same time.
        finish_reports(CRASH_WAIT.saturating_sub(began.elapsed()));
        previous(info);
        // A panic on the interface thread leaves nothing to run the window: it could stay
        // on screen, frozen. End it, for the next launch to offer recovery. The waits add
        // up: the report and autosave (`CRASH_WAIT`), the log line in the earlier hook
        // (at most 1.5 s) and this flush (the same): 6 s at most.
        crate::log::flush();
        std::process::exit(101);
    }));
}

/// How long a crash on the interface thread waits for its report and autosave: 3 s, so
/// that, with the two 1.5 s log flushes either side, a crash ends within 6 s.
const CRASH_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Where a crash's report goes: the time first, which sorts them, then `whose` it is, so
/// that two in the same second do not replace each other (B-165).
fn report_file(whose: &str) -> Option<PathBuf> {
    let dir = crash_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!(
        "Crash {} {whose}.txt",
        jiff::Zoned::now().strftime("%Y-%m-%d %H-%M-%S")
    )))
}

/// Writes a report so that its file is there only once all of it is: Bubble can end at
/// any moment, and an empty report says nothing.
fn write_whole(file: &Path, report: &str) -> std::io::Result<()> {
    let part = file.with_extension("part");
    let mut f = std::fs::File::create(&part)?;
    #[cfg(test)]
    tests::slow_disk();
    f.write_all(report.as_bytes())?;
    drop(f);
    std::fs::rename(&part, file).or_else(|_| {
        // Windows: the earlier one may be held for a moment (antivirus, the indexer).
        let written = std::fs::write(file, report);
        let _ = std::fs::remove_file(&part);
        written
    })
}

/// Writes a report, for the next launch to mention.
fn write_report(file: &Option<PathBuf>, report: &str) {
    if let (Some(file), Some(dir)) = (file, crash_dir())
        && write_whole(file, report).is_ok()
    {
        let _ = std::fs::write(dir.join(PENDING), file.to_string_lossy().as_bytes());
    }
}

/// Crashes a Rust panic does not cover: an access violation, say in a graphics driver,
/// or a stack overflow. The crashed thread may have no stack or locks to spare, so it
/// only wakes a thread waiting for this, which writes a dump for debugging and a report,
/// then tries for the unsaved work. The process ends after that, or after a time limit
/// if the crash left something held.
#[cfg(windows)]
pub fn install_native(ctrl: Arc<Mutex<Controller>>, session_id: u64) {
    use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        EXCEPTION_POINTERS, MINIDUMP_EXCEPTION_INFORMATION, MiniDumpNormal, MiniDumpWithThreadInfo,
        MiniDumpWriteDump, SetUnhandledExceptionFilter,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, INFINITE,
        SetEvent, WaitForSingleObject,
    };

    /// How long a crash waits for its report and autosave.
    const LIMIT_MS: u32 = 15_000;
    /// Earlier dumps kept (each a few megabytes at most).
    const DUMPS_KEPT: usize = 5;
    /// EXCEPTION_EXECUTE_HANDLER: end the process, without Windows' own dialog.
    const END: i32 = 1;

    static CRASHED: AtomicIsize = AtomicIsize::new(0);
    static FINISHED: AtomicIsize = AtomicIsize::new(0);
    static POINTERS: AtomicUsize = AtomicUsize::new(0);
    static THREAD: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // Only the first crash reports; another thread's waits for the end.
        let first = POINTERS
            .compare_exchange(0, info as usize, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        // SAFETY: plain calls with the events made at install.
        unsafe {
            if first {
                THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
                SetEvent(CRASHED.load(Ordering::SeqCst) as HANDLE);
            }
            WaitForSingleObject(FINISHED.load(Ordering::SeqCst) as HANDLE, LIMIT_MS);
        }
        END
    }

    // SAFETY: unnamed auto-reset and manual-reset events, kept for the whole run.
    let (crashed, finished) = unsafe {
        (
            CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
            CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
        )
    };
    if crashed.is_null() || crashed == INVALID_HANDLE_VALUE || finished.is_null() {
        return;
    }
    CRASHED.store(crashed as isize, Ordering::SeqCst);
    FINISHED.store(finished as isize, Ordering::SeqCst);
    prune_dumps(DUMPS_KEPT);
    let spawned = std::thread::Builder::new()
        .name("bubble-crash-guard".into())
        .spawn(move || {
            // SAFETY: waits on the event made above.
            unsafe { WaitForSingleObject(CRASHED.load(Ordering::SeqCst) as HANDLE, INFINITE) };
            let info = POINTERS.load(Ordering::SeqCst) as *const EXCEPTION_POINTERS;
            let report_to = report_file("native");
            let dump_to = report_to.as_ref().map(|r| r.with_extension("dmp"));
            let mut dumped = "no";
            if let Some(file) = dump_to.as_ref().and_then(|d| std::fs::File::create(d).ok()) {
                use std::os::windows::io::AsRawHandle;
                let exception = MINIDUMP_EXCEPTION_INFORMATION {
                    ThreadId: THREAD.load(Ordering::SeqCst),
                    ExceptionPointers: info as *mut EXCEPTION_POINTERS,
                    ClientPointers: 0,
                };
                // SAFETY: this process, a file open for writing, and the crash's details
                // while the crashed thread waits.
                let ok = unsafe {
                    MiniDumpWriteDump(
                        GetCurrentProcess(),
                        GetCurrentProcessId(),
                        file.as_raw_handle() as HANDLE,
                        MiniDumpNormal | MiniDumpWithThreadInfo,
                        &exception,
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                };
                if ok != 0 {
                    dumped = "yes";
                }
            }
            // SAFETY: the pointers Windows gave the filter, valid while it waits.
            let (code, address) = unsafe {
                let record = (*info).ExceptionRecord;
                (
                    (*record).ExceptionCode as u32,
                    (*record).ExceptionAddress as usize,
                )
            };
            let report = |saved: &str| {
                format!(
                    "BubbleWorks {} ({}) crashed (native) at {}\n\
                     OS: windows {}\n\
                     Exception: {code:#010x} at {address:#x}, thread {}\n\
                     Dump: {dumped}, beside this file\n\
                     Unsaved work: {saved}\n",
                    env!("CARGO_PKG_VERSION"),
                    crate::log::build(),
                    jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S %Z"),
                    std::env::consts::ARCH,
                    THREAD.load(Ordering::SeqCst),
                )
            };
            // The report first: the session or the heap may be what is broken.
            write_report(&report_to, &report("not reached"));
            let saved = autosave_now(&ctrl, session_id);
            write_report(&report_to, &report(&saved));
            crate::log::info_now(&format!(
                "NATIVE CRASH {code:#010x} at {address:#x}; unsaved work: {saved}"
            ));
            // SAFETY: the event made above.
            unsafe { SetEvent(FINISHED.load(Ordering::SeqCst) as HANDLE) };
        });
    if spawned.is_ok() {
        // SAFETY: a function that stays valid for the whole run.
        unsafe { SetUnhandledExceptionFilter(Some(filter)) };
    }
}

/// macOS: crashes a Rust panic does not cover (a bad memory access, say in a graphics
/// driver, an illegal instruction, or an abort). As on Windows, the crashed thread only
/// wakes a thread waiting for this (a byte down a pipe, which a signal handler may do),
/// which writes a report and then tries for the unsaved work; the crashed thread waits for
/// that, at most `LIMIT_MS` (5 s). It then hands the signal to the handler that was there
/// before (Rust's own, for a stack overflow) or the system's, so the process ends and
/// macOS writes its own crash report as well.
#[cfg(target_os = "macos")]
pub fn install_native(ctrl: Arc<Mutex<Controller>>, session_id: u64) {
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    /// No dump to write here (macOS writes its own report), so a short limit: a crash
    /// inside the memory allocator can leave the guard thread unable to write anything,
    /// and the window must not stay frozen for long.
    const LIMIT_MS: i32 = 5_000;
    const SIGNALS: [i32; 5] = [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT];

    /// The pipe the crashed thread writes to, and the one it waits on.
    static WAKE: AtomicI32 = AtomicI32::new(-1);
    static DONE: AtomicI32 = AtomicI32::new(-1);
    /// The first crash's signal (0: none yet), fault address and whether it was the
    /// interface thread.
    static SIGNAL: AtomicI32 = AtomicI32::new(0);
    static ADDRESS: AtomicUsize = AtomicUsize::new(0);
    static ON_MAIN: AtomicI32 = AtomicI32::new(0);
    /// The handlers there before, one per signal in `SIGNALS`; written before Bubble's
    /// are installed and only read after.
    static mut OLD: [std::mem::MaybeUninit<libc::sigaction>; 5] =
        [std::mem::MaybeUninit::uninit(); 5];

    extern "C" fn handler(sig: i32, info: *mut libc::siginfo_t, _ctx: *mut std::ffi::c_void) {
        // SAFETY: only async-signal-safe calls (write, poll, sigaction, raise) and atomics;
        // `info` is the kernel's, valid during the handler; `OLD` is no longer written.
        unsafe {
            if SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                if !info.is_null() {
                    ADDRESS.store((*info).si_addr() as usize, Ordering::SeqCst);
                }
                ON_MAIN.store(libc::pthread_main_np(), Ordering::SeqCst);
                let byte = 1u8;
                libc::write(WAKE.load(Ordering::SeqCst), (&byte as *const u8).cast(), 1);
            }
            // The first crash waits for its report; another thread's waits for the end.
            let mut done = libc::pollfd { fd: DONE.load(Ordering::SeqCst), events: libc::POLLIN, revents: 0 };
            libc::poll(&mut done, 1, LIMIT_MS);
            if let Some(i) = SIGNALS.iter().position(|s| *s == sig) {
                let old = std::ptr::addr_of!(OLD) as *const libc::sigaction;
                libc::sigaction(sig, old.add(i), std::ptr::null_mut());
            }
            // Pending until this handler returns, then handled the old way (a fault
            // would also simply happen again).
            libc::raise(sig);
        }
    }

    // Once only: a second install would take Bubble's own handler for the old one and
    // hand a crash back to itself for ever.
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    let mut first = false;
    INSTALLED.call_once(|| first = true);
    if !first {
        return;
    }
    let mut wake = [0i32; 2];
    let mut done = [0i32; 2];
    // SAFETY: two pipes, kept for the whole run, not passed on to programs Bubble starts.
    unsafe {
        if libc::pipe(wake.as_mut_ptr()) != 0 || libc::pipe(done.as_mut_ptr()) != 0 {
            return;
        }
        for fd in wake.iter().chain(&done) {
            libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    WAKE.store(wake[1], Ordering::SeqCst);
    DONE.store(done[0], Ordering::SeqCst);
    let done_write = done[1];
    let wake_read = wake[0];
    let spawned = std::thread::Builder::new()
        .name("bubble-crash-guard".into())
        .spawn(move || {
            let mut byte = 0u8;
            // SAFETY: blocks reading the pipe made above.
            if unsafe { libc::read(wake_read, (&mut byte as *mut u8).cast(), 1) } != 1 {
                return;
            }
            let sig = SIGNAL.load(Ordering::SeqCst);
            let name = match sig {
                libc::SIGSEGV => "SIGSEGV (bad memory access)",
                libc::SIGBUS => "SIGBUS (bad memory access)",
                libc::SIGILL => "SIGILL (illegal instruction)",
                libc::SIGFPE => "SIGFPE (arithmetic error)",
                libc::SIGABRT => "SIGABRT (abort)",
                _ => "a signal",
            };
            let address = ADDRESS.load(Ordering::SeqCst);
            let thread = if ON_MAIN.load(Ordering::SeqCst) != 0 { "main" } else { "another thread" };
            let report_to = report_file("native");
            let report = |saved: &str| {
                format!(
                    "BubbleWorks {} ({}) crashed (native) at {}\n\
                     OS: macos {}\n\
                     Signal: {sig} {name}, address {address:#x}, thread: {thread}\n\
                     macOS's own report: Console > Crash Reports\n\
                     Unsaved work: {saved}\n",
                    env!("CARGO_PKG_VERSION"),
                    crate::log::build(),
                    jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S %Z"),
                    std::env::consts::ARCH,
                )
            };
            // The report first: the session or the heap may be what is broken.
            write_report(&report_to, &report("not reached"));
            let saved = autosave_now(&ctrl, session_id);
            write_report(&report_to, &report(&saved));
            crate::log::info_now(&format!(
                "NATIVE CRASH {name} at {address:#x}; unsaved work: {saved}"
            ));
            // SAFETY: wakes the crashed thread through the pipe made above.
            unsafe { libc::write(done_write, (&byte as *const u8).cast(), 1) };
        });
    if spawned.is_err() {
        return;
    }
    for (i, sig) in SIGNALS.iter().enumerate() {
        // SAFETY: a handler that stays valid for the whole run, on the thread's alternate
        // stack where it has one (Rust gives its threads one, for a stack overflow); the
        // old handler is kept for the handler to hand the signal back to.
        unsafe {
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = handler as extern "C" fn(i32, *mut libc::siginfo_t, *mut std::ffi::c_void) as usize;
            new.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut new.sa_mask);
            let old = (std::ptr::addr_of_mut!(OLD) as *mut libc::sigaction).add(i);
            libc::sigaction(*sig, &new, old);
        }
    }
}

/// Removes all but the newest dumps (the time in the name sorts them).
#[cfg(windows)]
fn prune_dumps(keep: usize) {
    let Some(entries) = crash_dir().and_then(|d| std::fs::read_dir(d).ok()) else {
        return;
    };
    let mut dumps: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "dmp"))
        .collect();
    dumps.sort();
    let extra = dumps.len().saturating_sub(keep);
    for d in &dumps[..extra] {
        let _ = std::fs::remove_file(d);
    }
}

/// Writes the session's unsaved changes where the next launch looks for them.
pub fn autosave_now(ctrl: &Mutex<Controller>, session_id: u64) -> String {
    let c = match ctrl.try_lock() {
        Ok(c) => c,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => {
            return format!("{BUSY}; the last regular autosave is offered for recovery");
        }
    };
    if !c.is_dirty() {
        return "none".into();
    }
    let target = crate::autosave::target(&c, session_id);
    if target.is_none() && c.path().is_some() {
        return "none but BubbleWorks' own changes".into();
    }
    let json = bubble_project::io::to_json_string(c.project());
    drop(c);
    match target {
        Some(t) => match bubble_project::io::write_atomic(&t, json.as_bytes(), false) {
            Ok(()) => format!("autosaved to {}", t.display()),
            Err(e) => format!("autosave failed: {e}"),
        },
        None => "no place to autosave".into(),
    }
}

/// Removes reports the last run ended in the middle of.
fn tidy_parts(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "part") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The report of a crash the user has not been told about yet (told once).
pub fn take_unreported() -> Option<PathBuf> {
    let dir = crash_dir()?;
    tidy_parts(&dir);
    let pending = dir.join(PENDING);
    let path = std::fs::read_to_string(&pending).ok()?;
    let _ = std::fs::remove_file(&pending);
    let path = PathBuf::from(path.trim());
    path.exists().then_some(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_quiet_thread_writes_no_report_for_a_while() {
        std::thread::spawn(|| {
            assert!(super::report_wanted());
            super::quiet_reports_for(std::time::Duration::from_secs(60));
            assert!(!super::report_wanted());
            // Other threads are not quietened.
            assert!(std::thread::spawn(super::report_wanted).join().unwrap());
            super::quiet_reports_for(std::time::Duration::ZERO);
            assert!(super::report_wanted());
        })
        .join()
        .unwrap();
    }

    use super::*;
    use crate::autosave::autosave_path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Names the scenario a re-run of this test executable plays (see `child_entry`).
    const SCENARIO: &str = "BUBBLE_CRASH_TEST_SCENARIO";
    const SESSION: u64 = 4242;
    /// How long a disk busy with something else keeps a background thread's report waiting
    /// (ms), in the child: what made the background test fail now and then (B-152).
    const SLOW: &str = "BUBBLE_CRASH_TEST_SLOW_MS";

    pub(super) fn slow_disk() {
        if std::thread::current().name() == Some("bubble-crash-report")
            && let Some(ms) = std::env::var(SLOW).ok().and_then(|v| v.parse().ok()) {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    fn controller(path: Option<PathBuf>, dirty: bool) -> Arc<Mutex<Controller>> {
        let mut c = Controller::new(Controller::new_project("T"), path);
        if dirty {
            c.set_dirty();
        }
        Arc::new(Mutex::new(c))
    }

    // The panic hook replaces the process-wide hook, so it is only ever installed in a
    // child process: a re-run of this executable that plays one scenario.

    /// The child's side. Does nothing in a normal test run (no scenario named).
    #[test]
    fn child_entry() {
        let Ok(scenario) = std::env::var(SCENARIO) else {
            return;
        };
        let home = PathBuf::from(std::env::var_os("BUBBLE_HOME").expect("BUBBLE_HOME"));
        match scenario.as_str() {
            // A panic on a thread named "main", the interface thread's name. On Windows
            // the hook then ends the process (101); elsewhere the thread's join returns.
            "main" | "main-dirty" | "main-busy" => {
                let ctrl = controller(None, scenario != "main");
                install(ctrl.clone(), SESSION);
                let busy = scenario == "main-busy";
                let t = std::thread::Builder::new()
                    .name("main".into())
                    .spawn(move || {
                        // Held while the hook runs: the hook runs before unwinding.
                        let _held = busy.then(|| ctrl.lock().unwrap());
                        panic!("boom-on-main-thread");
                    })
                    .unwrap();
                let _ = t.join();
            }
            // A panic on a background thread: contained, the caller carries on.
            "background" => {
                let ctrl = controller(None, true);
                install(ctrl.clone(), SESSION);
                let t = std::thread::Builder::new()
                    .name("worker".into())
                    .spawn(|| panic!("boom-on-worker-thread"))
                    .unwrap();
                assert!(t.join().is_err());
                std::fs::write(home.join("caller-continued"), b"yes").unwrap();
                // The report comes from a helper thread: wait (bounded) for it.
                let deadline = Instant::now() + Duration::from_secs(10);
                while reports(&home).is_empty() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            // As "background", and Bubble quits before the report is written.
            "background-quit" => {
                install(controller(None, true), SESSION);
                let t = std::thread::Builder::new()
                    .name("worker".into())
                    .spawn(|| panic!("boom-on-worker-thread"))
                    .unwrap();
                assert!(t.join().is_err());
                crate::Core::new(Arc::new(|| {})).finish_writes();
                std::process::exit(0);
            }
            // As "background", and the interface thread panics too, in the same second.
            "background-main" => {
                install(controller(None, false), SESSION);
                for name in ["worker", "main"] {
                    let t = std::thread::Builder::new()
                        .name(name.into())
                        .spawn(move || {
                            panic!("boom-on-{name}-thread")
                        })
                        .unwrap();
                    let _ = t.join();
                }
            }
            // A bad memory access, as a driver's crash would be (macOS).
            #[cfg(target_os = "macos")]
            "native" => {
                let ctrl = controller(None, true);
                install_native(ctrl, SESSION);
                // SAFETY: deliberately not: a write to address 16, to crash.
                unsafe { std::ptr::write_volatile(16 as *mut u64, 1) };
            }
            other => panic!("unknown scenario {other}"),
        }
    }

    /// The crash reports under a BUBBLE_HOME.
    fn reports(home: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(home.join("data").join("Crashes"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "txt"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Re-runs this executable as the named scenario with `home` as BUBBLE_HOME. A
    /// watchdog kills it if it has not ended in 20 s, which fails the test.
    fn run_child(scenario: &str, home: &Path) -> (std::process::ExitStatus, Duration) {
        run_child_slow(scenario, home, 0)
    }

    /// As [`run_child`], a background thread's report `slow_ms` late.
    fn run_child_slow(
        scenario: &str,
        home: &Path,
        slow_ms: u64,
    ) -> (std::process::ExitStatus, Duration) {
        let started = Instant::now();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash::tests::child_entry", "--nocapture", "--test-threads=1"])
            .env(SCENARIO, scenario)
            .env("BUBBLE_HOME", home)
            .env(SLOW, slow_ms.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the test executable again");
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return (status, started.elapsed());
            }
            if started.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the {scenario} scenario did not end within 20 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn one_report(home: &Path) -> String {
        let all = reports(home);
        assert_eq!(all.len(), 1, "reports: {all:?}");
        std::fs::read_to_string(&all[0]).unwrap()
    }

    fn pending(home: &Path) -> Option<String> {
        std::fs::read_to_string(home.join("data").join("Crashes").join(PENDING)).ok()
    }

    #[test]
    fn a_main_thread_panic_writes_a_report_and_saves_unsaved_work() {
        let home = tempfile::tempdir().unwrap();
        let (status, took) = run_child("main-dirty", home.path());
        // The hook ends the process, for the next launch to offer recovery.
        assert_eq!(status.code(), Some(101), "took {took:?}");
        let report = one_report(home.path());
        assert!(report.contains("boom-on-main-thread"), "{report}");
        assert!(report.contains("Thread: main"), "{report}");
        assert!(report.contains("Backtrace:"), "{report}");
        let saved = home.path().join("data").join("Recovered").join(format!("Untitled-{SESSION}.bubble"));
        assert!(report.contains("autosaved to"), "{report}");
        assert!(saved.exists(), "{report}");
        // The next launch is pointed at the report.
        let pointed = pending(home.path()).expect("pending file");
        assert_eq!(PathBuf::from(pointed), reports(home.path())[0]);
        // Both the exit and the report happen well inside the bounded waits.
        assert!(took < CRASH_WAIT + Duration::from_secs(12), "took {took:?}");
    }

    #[test]
    fn a_main_thread_panic_with_nothing_unsaved_says_so() {
        let home = tempfile::tempdir().unwrap();
        let (status, _) = run_child("main", home.path());
        assert_eq!(status.code(), Some(101));
        let report = one_report(home.path());
        assert!(report.contains("boom-on-main-thread"), "{report}");
        assert!(report.contains("Unsaved work: none"), "{report}");
        assert!(!home.path().join("data").join("Recovered").exists());
    }

    #[test]
    fn a_main_thread_panic_with_the_session_locked_skips_the_autosave() {
        let home = tempfile::tempdir().unwrap();
        let (status, took) = run_child("main-busy", home.path());
        assert_eq!(status.code(), Some(101));
        let report = one_report(home.path());
        assert!(report.contains("boom-on-main-thread"), "{report}");
        assert!(report.contains(&format!("Unsaved work: {BUSY}")), "{report}");
        assert!(!home.path().join("data").join("Recovered").exists());
        // try_lock: the hook did not wait for the lock held by the panicking thread.
        assert!(took < CRASH_WAIT + Duration::from_secs(12), "took {took:?}");
    }

    #[test]
    fn a_background_panic_is_contained_and_reported_from_a_helper_thread() {
        let home = tempfile::tempdir().unwrap();
        let (status, _) = run_child("background", home.path());
        // No exit (not 101, not a crash), and the thread's caller carried on.
        assert_eq!(status.code(), Some(0));
        assert!(home.path().join("caller-continued").exists());
        let report = one_report(home.path());
        assert!(report.contains("boom-on-worker-thread"), "{report}");
        assert!(report.contains("Thread: worker"), "{report}");
        assert!(report.contains("not needed"), "{report}");
        // Not marked for the next launch, and no autosave although the work is unsaved.
        assert_eq!(pending(home.path()), None);
        assert!(!home.path().join("data").join("Recovered").exists());
    }

    #[test]
    fn a_report_is_there_only_once_it_is_whole() {
        let home = tempfile::tempdir().unwrap();
        // The child ends as soon as it sees the file.
        let (status, _) = run_child_slow("background", home.path(), 300);
        assert_eq!(status.code(), Some(0));
        let report = one_report(home.path());
        assert!(report.contains("boom-on-worker-thread"), "cut short: {report:?}");
        assert!(report.contains("Backtrace:"), "{report}");
    }

    #[test]
    fn quitting_waits_for_a_report_still_being_written() {
        let home = tempfile::tempdir().unwrap();
        let (status, _) = run_child_slow("background-quit", home.path(), 300);
        assert_eq!(status.code(), Some(0));
        assert!(one_report(home.path()).contains("boom-on-worker-thread"));
    }

    #[test]
    fn quitting_does_not_wait_for_ever_for_a_report_that_never_finishes() {
        let home = tempfile::tempdir().unwrap();
        let (status, took) = run_child_slow("background-quit", home.path(), 60_000);
        assert_eq!(status.code(), Some(0));
        assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(15), "{took:?}");
        // What it had begun is tidied at the next launch, and nothing else.
        let dir = home.path().join("data").join("Crashes");
        std::fs::write(dir.join("Crash 2026-12-01 10-00-00.txt"), b"old").unwrap();
        let count = || std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(count(), 2);
        tidy_parts(&dir);
        assert_eq!((count(), reports(home.path()).len()), (1, 1));
    }

    #[test]
    fn a_main_thread_panic_waits_for_the_report_of_the_thread_before() {
        let home = tempfile::tempdir().unwrap();
        let (status, took) = run_child_slow("background-main", home.path(), 1000);
        assert_eq!(status.code(), Some(101));
        let all: Vec<_> = reports(home.path())
            .iter()
            .map(|r| std::fs::read_to_string(r).unwrap())
            .collect();
        for what in ["boom-on-worker-thread", "boom-on-main-thread"] {
            assert!(all.iter().any(|r| r.contains(what)), "{what}: {all:?}");
        }
        // The next launch is pointed at the interface thread's, though the other came last.
        let pointed = std::fs::read_to_string(pending(home.path()).expect("pending")).unwrap();
        assert!(pointed.contains("boom-on-main-thread"), "{pointed}");
        assert!(took < CRASH_WAIT + Duration::from_secs(12), "took {took:?}");
    }

    #[test]
    fn the_crash_waits_fit_the_time_a_crashed_bubble_may_stay_on_screen() {
        // The report and autosave wait, and the two 1.5 s log flushes either side.
        let flushes = Duration::from_millis(1500) * 2;
        assert_eq!(CRASH_WAIT, Duration::from_secs(3));
        assert!(CRASH_WAIT + flushes <= Duration::from_secs(6));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_native_crash_writes_a_report_saves_unsaved_work_and_ends() {
        let home = tempfile::tempdir().unwrap();
        let (status, took) = run_child("native", home.path());
        // Ended by the signal, handed back to the system's handler.
        assert!(!status.success() && status.code().is_none(), "{status:?}");
        let report = one_report(home.path());
        assert!(report.contains("crashed (native)"), "{report}");
        assert!(report.contains("SIGSEGV"), "{report}");
        assert!(report.contains("autosaved to"), "{report}");
        assert!(pending(home.path()).is_some());
        assert!(took < Duration::from_secs(10), "took {took:?}");
    }

    #[test]
    fn autosave_now_skips_a_locked_session_without_waiting() {
        let ctrl = controller(None, true);
        let guard = ctrl.lock().unwrap();
        let started = Instant::now();
        let said = autosave_now(&ctrl, SESSION);
        assert!(said.starts_with(BUSY), "{said}");
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(guard);
    }

    #[test]
    fn autosave_now_reads_past_a_poisoned_lock() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("show.bubble");
        let ctrl = controller(Some(project.clone()), true);
        let c2 = ctrl.clone();
        let _ = std::thread::spawn(move || {
            let _g = c2.lock().unwrap();
            panic!("poisoning the lock (on purpose, in a test)");
        })
        .join();
        assert!(ctrl.is_poisoned());
        let said = autosave_now(&ctrl, SESSION);
        assert!(said.starts_with("autosaved to"), "{said}");
        assert!(autosave_path(&project).exists());
    }

    #[test]
    fn autosave_now_writes_beside_a_saved_project_only_when_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("show.bubble");
        let clean = controller(Some(project.clone()), false);
        assert_eq!(autosave_now(&clean, SESSION), "none");
        assert!(!autosave_path(&project).exists());
        let dirty = controller(Some(project.clone()), true);
        let said = autosave_now(&dirty, SESSION);
        assert!(said.starts_with("autosaved to"), "{said}");
        assert!(autosave_path(&project).exists());
    }
}
