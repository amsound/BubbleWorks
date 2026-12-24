//! Keeps the computer and its screen awake for as long as Bubble runs (D-85). A playout
//! laptop must not turn its screen off or sleep in the middle of a show because nobody
//! touched it, and nobody should have to remember to change its power settings first.
//!
//! What the user does themselves still wins: closing the lid, the power button or Sleep.
//! So does Windows on a newer laptop (Modern Standby) running on battery: it may end the
//! request 5 minutes after its own sleep time has passed.

/// Asked at start-up, on the main thread.
#[cfg(windows)]
pub fn keep() {
    use bubble_core::log;
    if ask() {
        return log::info("the computer and screen stay awake while Bubble runs");
    }
    log::info(if ask_older() {
        "the computer and screen stay awake while Bubble runs (older request)"
    } else {
        "could not keep the computer and screen awake"
    });
}

#[cfg(windows)]
fn ask_older() -> bool {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    // The older call for the same thing; it belongs to this thread, which lives as long
    // as Bubble does.
    // SAFETY: a plain call with documented flags.
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) != 0
    }
}

/// Asked again, on the main thread, when the user wakes the computer or its screen comes
/// back: Windows ends the request when the user puts the computer to sleep (closes the
/// lid, say), so without this a laptop opened again for the show would no longer be kept
/// awake.
#[cfg(windows)]
pub fn renew(why: &str) {
    bubble_core::log::info(&if ask() || ask_older() {
        format!("{why}: asked again to stay awake")
    } else {
        format!("{why}: could not ask again to stay awake")
    });
}

/// The request in force (its handle; null for none): it lasts as long as that is open.
#[cfg(windows)]
static HELD: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Makes a power request for the computer and the screen, in place of the last one.
#[cfg(windows)]
fn ask() -> bool {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
        PowerSetRequest,
    };
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };
    // Shown by `powercfg /requests`, for whoever wonders what keeps the PC awake.
    let mut reason: Vec<u16> = "BubbleWorks is open for live playout\0".encode_utf16().collect();
    let context = REASON_CONTEXT {
        Version: 0, // POWER_REQUEST_CONTEXT_VERSION
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: reason.as_mut_ptr() },
    };
    // SAFETY: a correctly filled context whose string outlives the call; each handle is
    // used only while valid and closed once, when it fails or a newer one replaces it.
    unsafe {
        let request = PowerCreateRequest(&context);
        if request.is_null() || request == INVALID_HANDLE_VALUE {
            return false;
        }
        // The screen request needs the system one beside it (Microsoft's advice).
        if PowerSetRequest(request, PowerRequestSystemRequired) == 0
            || PowerSetRequest(request, PowerRequestDisplayRequired) == 0
        {
            CloseHandle(request);
            return false;
        }
        let last = HELD.swap(request, Ordering::AcqRel);
        if !last.is_null() {
            CloseHandle(last);
        }
    }
    true
}

/// Has Windows tell the main window when the screen goes off or on. A Modern Standby
/// computer's sleep may show only as that.
#[cfg(windows)]
pub fn watch_screen(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::System::Power::RegisterPowerSettingNotification;
    use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_WINDOW_HANDLE;
    // SAFETY: the main window and a valid GUID; it lasts until the window goes.
    let h = unsafe {
        RegisterPowerSettingNotification(hwnd.cast(), &DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE)
    };
    if h == 0 {
        bubble_core::log::info("Windows will not say when the screen goes off or on");
    }
}

/// GUID_CONSOLE_DISPLAY_STATE: 0 off, 1 on, 2 dimmed.
#[cfg(windows)]
const DISPLAY_STATE: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

/// The main window was told about power (`WM_POWERBROADCAST`).
#[cfg(windows)]
pub fn power_message(wparam: usize, lparam: isize) {
    use std::sync::atomic::AtomicBool;
    use windows_sys::Win32::System::Power::POWERBROADCAST_SETTING;
    static OFF: AtomicBool = AtomicBool::new(false);
    let mut screen = None;
    if wparam == SETTING && lparam != 0 {
        // SAFETY: for this event lparam points to the setting, valid during the message.
        let (guid, state) = unsafe {
            let s = &*(lparam as *const POWERBROADCAST_SETTING);
            (s.PowerSetting, s.Data[0])
        };
        if guid.data1 == DISPLAY_STATE.data1 && guid.data4 == DISPLAY_STATE.data4 {
            screen = Some(state);
        }
    }
    power_event(wparam, screen, &OFF);
}

#[cfg(any(windows, test))]
fn power_event(event: usize, screen: Option<u8>, off: &std::sync::atomic::AtomicBool) {
    if let Some(why) = ask_again(event, screen, off) {
        #[cfg(windows)]
        renew(why);
        tell_back(why);
    }
}

#[cfg(any(windows, test))]
type Back = Box<dyn Fn(&'static str)>;

#[cfg(any(windows, test))]
thread_local! {
    static BACK: std::cell::RefCell<Option<Back>> = const { std::cell::RefCell::new(None) };
}

/// What to do on the main thread when the computer or its screen is back (given why).
#[cfg(any(windows, test))]
pub fn on_back(f: impl Fn(&'static str) + 'static) {
    BACK.set(Some(Box::new(f)));
}

/// Not from inside Windows' message: the app may be busy, and must not be waited for.
#[cfg(any(windows, test))]
fn tell_back(why: &'static str) {
    let _ = slint::invoke_from_event_loop(move || {
        BACK.with_borrow(|f| {
            if let Some(f) = f {
                f(why);
            }
        });
    });
}

/// Windows says the screen is off (0), on (1) or dimmed (2), for the app's tests.
#[cfg(test)]
pub fn screen_event(state: u8, off: &std::sync::atomic::AtomicBool) {
    power_event(SETTING, Some(state), off);
}

#[cfg(any(windows, test))]
const SETTING: usize = 0x8013; // PBT_POWERSETTINGCHANGE

/// Why to ask again to stay awake after a power event, if it is a reason to. `screen` is
/// the screen's new state when the event is about that, `off` whether it was off.
#[cfg(any(windows, test))]
fn ask_again(
    event: usize,
    screen: Option<u8>,
    off: &std::sync::atomic::AtomicBool,
) -> Option<&'static str> {
    use std::sync::atomic::Ordering;
    // PBT_APMRESUMESUSPEND: woken by the user. Not PBT_APMRESUMEAUTOMATIC, sent on every
    // wake: a laptop woken in its bag by an update would then never go back to sleep.
    const RESUMED: usize = 0x7;
    if event == RESUMED {
        return Some("the computer woke up");
    }
    if event != SETTING {
        return None;
    }
    match screen? {
        0 => {
            off.store(true, Ordering::Relaxed);
            bubble_core::log::info("the screen went off");
            None
        }
        1 if off.swap(false, Ordering::Relaxed) => Some("the screen came back on"),
        _ => None,
    }
}

/// Asked once at start-up; it holds until Bubble ends. Also opts out of App Nap, which
/// slows the timers and threads of an app it thinks nobody is watching (hidden, or behind
/// other windows) when it is not playing: just when the next trigger must not wait.
#[cfg(target_os = "macos")]
pub fn keep() {
    use bubble_core::log;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    // NSActivityUserInitiated (which includes no idle system sleep) |
    // NSActivityIdleDisplaySleepDisabled | NSActivityLatencyCritical.
    const OPTIONS: u64 = 0x00FF_FFFF | (1 << 40) | 0xFF_0000_0000;
    let reason = NSString::from_str("BubbleWorks is open for live playout");
    let Some(class) = AnyClass::get(c"NSProcessInfo") else {
        return log::info("could not keep the Mac awake or opt out of App Nap (no NSProcessInfo)");
    };
    // SAFETY: documented NSProcessInfo calls with their declared argument types; the
    // activity token is kept (leaked) so the activity lasts as long as the process.
    let token: Option<Retained<AnyObject>> = unsafe {
        let info: *mut AnyObject = objc2::msg_send![class, processInfo];
        objc2::msg_send![info, beginActivityWithOptions: OPTIONS, reason: &*reason]
    };
    match token {
        Some(t) => {
            std::mem::forget(t);
            log::info("App Nap off; the Mac and its screen stay awake while Bubble runs");
        }
        None => log::info("could not keep the Mac awake or opt out of App Nap"),
    }
    wake_screen(&reason);
}

/// Turns the screen on if it is off: the request above only keeps a lit screen lit.
#[cfg(target_os = "macos")]
fn wake_screen(reason: &objc2_foundation::NSString) {
    // A test leaves the screen as it is.
    if cfg!(test) {
        return;
    }
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionDeclareUserActivity(
            name: *const std::ffi::c_void,
            user_type: u32,
            id: *mut u32,
        ) -> i32;
    }
    const LOCAL_USER: u32 = 0; // kIOPMUserActiveLocal
    let mut id = 0u32;
    // SAFETY: an NSString is a CFString (toll-free bridged) and outlives the call; `id` is
    // a valid out-pointer. The assertion runs out by itself after the display's idle time.
    let r = unsafe {
        IOPMAssertionDeclareUserActivity(std::ptr::from_ref(reason).cast(), LOCAL_USER, &mut id)
    };
    if r != 0 {
        bubble_core::log::info(&format!("could not wake the screen ({r:#x})"));
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn keep() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn asked_again_when_the_user_is_back_and_not_for_a_wake_in_the_bag() {
        const RESUMED_BY_ITSELF: usize = 0x12; // PBT_APMRESUMEAUTOMATIC
        const RESUMED: usize = 0x7; // PBT_APMRESUMESUSPEND
        const SUSPEND: usize = 0x4;
        const CHARGER: usize = 0xA; // PBT_APMPOWERSTATUSCHANGE
        let off = AtomicBool::new(false);
        // The lid closed, the PC woken by an update, then by the user.
        assert_eq!(ask_again(SUSPEND, None, &off), None);
        assert_eq!(ask_again(RESUMED_BY_ITSELF, None, &off), None);
        assert!(ask_again(RESUMED, None, &off).is_some());
        // A newer laptop's sleep shows only as its screen going off and on. Windows also
        // says the screen is on when first asked, and dims it before it goes off.
        assert_eq!(ask_again(SETTING, Some(1), &off), None);
        assert_eq!(ask_again(SETTING, Some(2), &off), None);
        assert_eq!(ask_again(SETTING, Some(1), &off), None);
        assert_eq!(ask_again(SETTING, Some(0), &off), None);
        assert_eq!(ask_again(CHARGER, None, &off), None);
        assert_eq!(ask_again(SETTING, None, &off), None, "another setting");
        assert!(ask_again(SETTING, Some(1), &off).is_some());
        assert_eq!(ask_again(SETTING, Some(1), &off), None, "once for each time off");
    }

    /// The request is there only once Windows has granted both the computer's and the
    /// screen's part. Windows' own list says which parts, but only to an administrator.
    #[cfg(windows)]
    #[test]
    fn windows_holds_the_request_and_a_new_one_when_the_user_is_back() {
        use crate::own_process;
        use std::sync::atomic::Ordering;
        // The request and the raised priority last as long as the process. Other tests ask
        // too (the screen coming back on), and Windows lists who asks by program name.
        if !own_process::is_here_by_own_name() {
            return;
        }
        let before = listed_by_windows();
        crate::ready_the_computer();
        let first = HELD.load(Ordering::Acquire);
        assert!(!first.is_null(), "no request");
        let now = listed_by_windows();
        let read = before.is_some() && now.is_some();
        if read {
            assert_eq!(before, Some([false, false]));
            assert_eq!(now, Some([true, true]), "the screen, the computer");
        } else {
            own_process::leave_out(
                "Windows' list of power requests was not read (it takes an administrator)",
            );
        }
        power_message(0x12, 0);
        assert_eq!(HELD.load(Ordering::Acquire), first);
        power_message(0x7, 0);
        let second = HELD.load(Ordering::Acquire);
        assert!(!second.is_null() && second != first, "not asked again");
        if read {
            let now = listed_by_windows();
            assert_eq!(now, Some([true, true]), "the screen, the computer, asked again");
        }
    }

    /// Whether `powercfg /requests` lists this program for the screen and for the computer;
    /// None if it cannot be read.
    #[cfg(windows)]
    fn listed_by_windows() -> Option<[bool; 2]> {
        let out = std::process::Command::new("powercfg").arg("/requests").output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.file_name().unwrap().to_string_lossy().into_owned();
        // A heading for each kind (`DISPLAY:`), then who asks for it, by its path.
        let (mut kind, mut kinds, mut found) = ("", 0, [false, false]);
        for line in text.lines().map(str::trim) {
            match line {
                "DISPLAY:" | "SYSTEM:" => {
                    kind = line;
                    kinds += 1;
                }
                _ if line.ends_with(':') && !line.contains(' ') => kind = "",
                _ if line.contains(&exe) && kind == "DISPLAY:" => found[0] = true,
                _ if line.contains(&exe) && kind == "SYSTEM:" => found[1] = true,
                _ => {}
            }
        }
        (out.status.success() && kinds == 2).then_some(found)
    }

    /// The Mac's own list of who keeps it awake, for a copy of this test program that gets
    /// ready as Bubble does at start-up, waits, and ends.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_lists_bubble_as_keeping_it_and_its_screen_awake_until_it_ends() {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};
        const LIMIT: Duration = Duration::from_secs(30);
        /// Ended with the test, however that ends.
        struct Ended(Child);
        impl Drop for Ended {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "awake::tests::stands_in_for_bubble", "--nocapture"])
            .env(STAND_IN, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = Ended(child);
        let pid = child.0.id();
        // Read on a thread of its own, so that waiting for a line has an end.
        let (said, hears) = std::sync::mpsc::channel();
        let from = BufReader::new(child.0.stdout.take().unwrap());
        std::thread::spawn(move || {
            from.lines().map_while(Result::ok).try_for_each(|l| said.send(l))
        });
        let wait_for = |word: &str| {
            let until = Instant::now() + LIMIT;
            loop {
                let left = until.saturating_duration_since(Instant::now());
                match hears.recv_timeout(left) {
                    Ok(l) if l.contains(word) => return,
                    Ok(_) => {}
                    Err(e) => panic!("the other process never said {word}: {e}"),
                }
            }
        };
        wait_for("BEFORE");
        assert_eq!(asked_by(pid), Vec::<String>::new());
        // It goes on once it hears from here, and ends when this end is closed.
        let mut to = child.0.stdin.take().unwrap();
        std::io::Write::write_all(&mut to, b"go\n").unwrap();
        wait_for("READY");
        for _ in 0..5 {
            let held = asked_by(pid);
            for kind in ["PreventUserIdleSystemSleep", "PreventUserIdleDisplaySleep"] {
                assert!(held.iter().any(|h| h == kind), "{kind} is not held: {held:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(to);
        let until = Instant::now() + LIMIT;
        let ended = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "the other process did not end");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(ended.success());
        let until = Instant::now() + LIMIT;
        while !asked_by(pid).is_empty() {
            assert!(Instant::now() < until, "still held: {:?}", asked_by(pid));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "macos")]
    const STAND_IN: &str = "BUBBLE_TEST_STAND_IN";

    /// Does nothing by itself: the other process of the test above.
    #[cfg(target_os = "macos")]
    #[test]
    fn stands_in_for_bubble() {
        if std::env::var_os(STAND_IN).is_none() {
            return;
        }
        let mut line = String::new();
        println!("BEFORE");
        std::io::stdin().read_line(&mut line).unwrap();
        // What the system hands out for a moment only is gone after a turn of the event loop.
        objc2::rc::autoreleasepool(|_| crate::ready_the_computer());
        println!("READY");
        std::io::stdin().read_line(&mut line).unwrap();
    }

    /// What a process asks of the Mac's power management, from the system's list.
    #[cfg(target_os = "macos")]
    fn asked_by(pid: u32) -> Vec<String> {
        use objc2::msg_send;
        use objc2::rc::{Retained, autoreleasepool};
        use objc2::runtime::{AnyClass, AnyObject};
        use objc2_foundation::NSString;
        #[link(name = "IOKit", kind = "framework")]
        unsafe extern "C" {
            fn IOPMCopyAssertionsByProcess(list: *mut *mut AnyObject) -> i32;
        }
        autoreleasepool(|_| {
            let mut list = std::ptr::null_mut();
            // SAFETY: gives a dictionary to release (process number to a list of
            // dictionaries), whose Core Foundation types are their Foundation ones.
            unsafe {
                assert_eq!(IOPMCopyAssertionsByProcess(&mut list), 0);
                // Perhaps none when nothing at all keeps the Mac awake.
                let Some(list) = Retained::from_raw(list) else { return Vec::new() };
                let number = AnyClass::get(c"NSNumber").unwrap();
                let pid: Retained<AnyObject> = msg_send![number, numberWithInt: pid as i32];
                let of: Option<Retained<AnyObject>> = msg_send![&*list, objectForKey: &*pid];
                let Some(of) = of else { return Vec::new() };
                let n: usize = msg_send![&*of, count];
                (0..n)
                    .filter_map(|i| {
                        let one: Retained<AnyObject> = msg_send![&*of, objectAtIndex: i];
                        let key = NSString::from_str("AssertType");
                        let kind: Option<Retained<NSString>> = msg_send![&*one, objectForKey: &*key];
                        kind.map(|k| k.to_string())
                    })
                    .collect()
            }
        })
    }
}
