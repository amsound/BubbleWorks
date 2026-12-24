//! For tests of what a whole process has one of (the running copy, the Mac's menu bar, whether
//! a menu is open, the folder Bubble keeps its things in): such a test runs again in a process
//! of its own. What that leaves in the temporary folder goes with it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TEST: &str = "BUBBLE_TEST_OWN_PROCESS";

/// What a test says with `note` comes after this.
const NOTE: &str = "NOTE: ";

/// Whether this is that process already. If not, the test this is called from is run in one,
/// and has passed when this returns.
pub fn is_here() -> bool {
    here_or_run(|program| Command::new(program))
}

/// The same, from a copy of the test program with a name no other process has: for a test
/// that finds itself by that name in a list Windows keeps, where the tests running beside it
/// would otherwise look the same.
#[cfg(windows)]
pub fn is_here_by_own_name() -> bool {
    let folder = tempfile::tempdir().unwrap();
    here_or_run(|program| {
        let copy = folder.path().join(format!("BubbleWorks-own-{}.exe", std::process::id()));
        std::fs::copy(program, &copy).unwrap();
        Command::new(copy)
    })
}

fn here_or_run(command: impl FnOnce(&std::path::Path) -> Command) -> bool {
    // The test program names each test's thread after it.
    let thread = std::thread::current();
    let test = thread.name().expect("not called from a test");
    if std::env::var(TEST).is_ok_and(|t| t == test) {
        return true;
    }
    let mut own = command(&std::env::current_exe().unwrap());
    own.args(["--exact", test, "--nocapture", "--test-threads=1"]).env(TEST, test);
    let said = run(test, own);
    // A name that fits no test would pass with none run.
    assert!(said.contains("1 passed"), "{test}:\n{said}");
    // After the test's name on the same line, perhaps.
    said.lines().filter_map(|l| l.split_once(NOTE)).for_each(|(_, what)| note(what));
    false
}

/// Says something even though the test passes (what it could not check, say).
pub fn note(what: &str) {
    use std::io::Write;
    // Not `eprintln!`, which the test program keeps to itself unless the test fails.
    let _ = writeln!(std::io::stderr(), "{NOTE}{what}");
}

/// A test cannot check something on this computer: it says so and passes, but a CI machine
/// must be able to, and there it fails.
pub fn leave_out(what: &str) {
    assert!(std::env::var_os("CI").is_none(), "on a CI machine: {what}");
    note(what);
}

#[test]
fn what_is_left_out_fails_on_a_ci_machine() {
    if !is_here() {
        return;
    }
    // SAFETY: this process runs one test.
    unsafe { std::env::remove_var("CI") };
    leave_out("left out by this test on purpose, which is fine");
    // SAFETY: as above.
    unsafe { std::env::set_var("CI", "true") };
    assert!(std::panic::catch_unwind(|| leave_out("not on CI")).is_err());
}

/// Panics in a process that others share.
pub fn must_be_own() {
    let own = std::env::var_os(TEST).is_some();
    #[cfg(target_os = "macos")]
    let own = own || std::env::var_os(main_thread::TEST).is_some();
    assert!(own, "this test needs a process of its own (own_process::is_here)");
}

/// Runs it to its end and returns what it said. It must succeed.
fn run(test: &str, mut own: Command) -> String {
    let out = tempfile::NamedTempFile::new().unwrap();
    // The same place in the file for both, or one would write over the other.
    let to = || Stdio::from(out.as_file().try_clone().unwrap());
    // Its temporary folder is in here, and is removed with all that is in it.
    let temp = tempfile::tempdir().unwrap();
    for name in ["TMPDIR", "TMP", "TEMP"] {
        own.env(name, temp.path());
    }
    let mut child = own.stdin(Stdio::null()).stdout(to()).stderr(to()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(120);
    let ended = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{test} did not end:\n{}", std::fs::read_to_string(out.path()).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let said = String::from_utf8_lossy(&std::fs::read(out.path()).unwrap()).into_owned();
    assert!(ended.success(), "{test}:\n{said}");
    said
}

/// The Mac's menus may only be touched on the main thread, where the test program never runs
/// a test: these run there, before the test program's own `main`.
#[cfg(target_os = "macos")]
pub mod main_thread {
    use std::process::Command;

    pub(super) const TEST: &str = "BUBBLE_TEST_MAIN_THREAD";
    const DONE: &str = "done on the main thread";

    /// The tests that may run so.
    const TESTS: &[(&str, fn())] = &[
        ("the app menu stays", crate::app::menu_bar_tests::app_menu_stays),
        ("a menu held open", crate::app::menu_bar_tests::held_open),
        ("the bar without its window", crate::app::menu_bar_tests::without_its_window),
        ("the bar under Settings", crate::app::menu_bar_tests::under_settings),
        ("keys and buttons", crate::app::menu_bar_tests::keys_and_buttons),
        ("a question's Cancel", crate::app::menu_bar_tests::question_cancel),
    ];

    /// Whether somebody is logged in on this Mac's screen and this process is theirs (not so
    /// over SSH to a Mac nobody uses): without that there is no menu bar to ask for.
    fn has_login_session() -> bool {
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGSessionCopyCurrentDictionary() -> *mut AnyObject;
        }
        // SAFETY: gives a dictionary to release, or null outside such a session.
        unsafe { Retained::from_raw(CGSessionCopyCurrentDictionary()) }.is_some()
    }

    /// Runs one in a process of its own, and has passed when this returns. Without a login
    /// session it is left out, and says so; the CI machines must have one.
    pub fn run(test: &str) {
        if !has_login_session() {
            return super::leave_out(&format!("not tested without a login session: {test}"));
        }
        let mut own = Command::new(std::env::current_exe().unwrap());
        own.env(TEST, test);
        let said = super::run(test, own);
        assert!(said.contains(DONE), "{test}:\n{said}");
    }

    extern "C" fn at_load() {
        let Ok(test) = std::env::var(TEST) else { return };
        let ok = std::panic::catch_unwind(|| {
            let (_, f) = TESTS.iter().find(|(name, _)| *name == test).expect("no such test");
            objc2::rc::autoreleasepool(|_| f());
        });
        if ok.is_ok() {
            println!("{DONE}");
        }
        std::process::exit(i32::from(ok.is_err()));
    }

    // SAFETY: the system calls what this section holds as the program loads, on the main
    // thread; without the mark in the environment it does nothing.
    #[used]
    #[unsafe(link_section = "__DATA,__mod_init_func")]
    static AT_LOAD: extern "C" fn() = at_load;
}
