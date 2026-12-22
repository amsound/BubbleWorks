//! Bubble — cart player, Slint interface (main window; D-39).
//!
//! `BubbleWorks [session.bubble | file.dta | file.pkg]`
//!
//! Renderer: femtovg (OpenGL) by default, the software renderer as a fallback.
//! `BUBBLE_RENDERER=software` (or `femtovg`) chooses one; if the window cannot be
//! opened, Bubble relaunches itself once with the other. `BUBBLE_RENDERER=wgpu` is
//! femtovg on Direct3D 12 or Metal, under trial.

// No console window behind the app on Windows (crash reports go to a file).
#![cfg_attr(windows, windows_subsystem = "windows")]

use bubble_core::{instance, log};

mod alerts;
mod app;
mod audit;
mod cartsetup;
mod colour;
mod fonts;
mod hotkeys;
mod published;
mod keys;
mod menu;
mod model;
mod playoutlog;
mod savepanel;
mod settings;
mod speedbar;
mod stall;
mod window;

slint::include_modules!();

/// Set on a relaunch with the other renderer, so a second failure is reported
/// instead of relaunching again.
// Debug builds stop if the audio thread allocates (bubble-engine's device.rs).
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

const FALLBACK_ENV: &str = "BUBBLE_RENDERER_FALLBACK";

fn main() {
    // The graphics audit (a test aid) runs from a clean home on its own test session.
    let audit_session = audit::prepare();
    log::init(bubble_build::BUILD);
    // Any panic, even before the window exists, is logged (the full crash report
    // hook is installed once the app is up and chains to this one).
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // On the main thread the line is on the disk before the panic goes on (it may end
        // the process). Another thread's panic is contained and must not wait: it may
        // hold the session's lock.
        let text = format!("PANIC: {info}");
        if std::thread::current().name() == Some("main") {
            log::info_now(&text);
        } else {
            log::info(&text);
        }
        default_hook(info);
    }));

    // One Bubble at a time: a second launch hands its file to the running copy.
    let launch_file = std::env::args_os()
        .skip(1)
        .map(std::path::PathBuf::from)
        .find(|p| p.is_file());
    // A test snapshot or audit runs beside a copy that is open, rather than handing off.
    let snapshot =
        std::env::var_os("BUBBLE_SNAPSHOT").is_some() || audit_session.is_some();
    if !snapshot && let instance::Role::Handed = instance::claim(launch_file.as_deref()) {
        log::info(&format!(
            "another copy is running; asked it to show itself{}",
            launch_file.map_or(String::new(), |p| format!(" and open {}", p.display()))
        ));
        return;
    }

    no_power_throttling();
    above_normal_priority();
    let ui_font = fonts::prepare();
    let renderer = renderer();
    // wgpu on Windows: Direct3D 12, not Vulkan, which it would otherwise prefer (Intel's
    // Vulkan driver crashed drawing the first frame on a ThinkPad). `WGPU_BACKEND`
    // overrides it.
    if cfg!(windows) && renderer == "femtovg-wgpu" && std::env::var_os("WGPU_BACKEND").is_none() {
        // SAFETY: Windows only, where the environment is locked per call; nothing reads
        // it concurrently this early.
        unsafe { std::env::set_var("WGPU_BACKEND", "dx12") };
    }
    log::info(&format!(
        "starting the Slint interface with the {renderer} renderer"
    ));
    let result = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(renderer.into())
        .select()
        .and_then(|()| app::run(renderer, ui_font));
    match result {
        Ok(()) => {
            #[cfg(windows)]
            log::info(&format!(
                "hot keys this run: {} presses taken by the keyboard hook, {} bound keys \
                 played from a window instead",
                hotkeys::HOOK_PRESSES.load(std::sync::atomic::Ordering::Relaxed),
                hotkeys::WINDOW_PRESSES.load(std::sync::atomic::Ordering::Relaxed)
            ));
            log::info("exited normally")
        }
        Err(e) => {
            log::info(&format!("could not start with {renderer}: {e}"));
            failed_to_start(renderer, &e);
        }
    }
    // Everything logged is on the disk before the process ends.
    log::flush();
}

/// What a relaunch is given to open. Once the interface has been running, that is the
/// session open now (its saved file; none if it is untitled, whose autosave is offered
/// for recovery, or was closed), not the file Bubble was started with. If it never got
/// going, nothing was opened or closed, so the launch arguments stand.
fn relaunch_args(
    launch: Vec<std::ffi::OsString>,
    open_now: Option<Option<std::path::PathBuf>>,
) -> Vec<std::ffi::OsString> {
    match open_now {
        None => launch,
        Some(file) => file.into_iter().map(Into::into).collect(),
    }
}


/// Windows 10 and 11 slow down the threads of a program they think is in the
/// background to save power (EcoQoS), and may stop honouring its timer requests. During
/// a show Bubble often sits behind another window while it plays, and its disk reader
/// and refresh must keep their pace: opt out for the whole process.
#[cfg(windows)]
fn no_power_throttling() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // Control both, and turn both off (state 0).
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: the current process's pseudo-handle and a correctly sized struct.
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    log::info(if ok != 0 {
        "power throttling off for Bubble"
    } else {
        "could not turn power throttling off (Windows older than 10 1709?)"
    });
}

/// macOS: App Nap slows the timers and threads of an app it thinks nobody is watching
/// (hidden, or behind other windows) when it is not playing, which is just when the next
/// trigger must not wait. Bubble tells the system its work is user-initiated and
/// latency-critical for as long as it runs, and so is never napped. Idle sleep of the
/// whole system is still allowed, as on Windows.
#[cfg(target_os = "macos")]
fn no_power_throttling() {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    // NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical.
    const OPTIONS: u64 = (0x00FF_FFFF & !(1 << 20)) | 0xFF_0000_0000;
    let Some(class) = AnyClass::get(c"NSProcessInfo") else {
        return log::info("could not opt out of App Nap (no NSProcessInfo)");
    };
    let reason = NSString::from_str("BubbleWorks plays live audio on cue");
    // SAFETY: documented NSProcessInfo calls with their declared argument types; the
    // activity token is kept (leaked) so the activity lasts as long as the process.
    let token: Option<Retained<AnyObject>> = unsafe {
        let info: *mut AnyObject = objc2::msg_send![class, processInfo];
        objc2::msg_send![info, beginActivityWithOptions: OPTIONS, reason: &*reason]
    };
    match token {
        Some(t) => {
            std::mem::forget(t);
            log::info("App Nap off for Bubble");
        }
        None => log::info("could not opt out of App Nap"),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn no_power_throttling() {}

/// Windows: the process runs above normal priority, so a busy browser, a virus scan or an
/// update on the same PC waits for Bubble's interface and disk reader rather than the
/// other way round. Not High: that would let Bubble's drawing hold up the rest of the
/// system. The audio itself already runs in real time (MMCSS) whatever the class.
#[cfg(windows)]
fn above_normal_priority() {
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
    };
    // SAFETY: the current process's pseudo-handle.
    let ok = unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) };
    log::info(if ok != 0 {
        "process priority above normal"
    } else {
        "could not set the process priority above normal"
    });
}

/// macOS gives the app in front a higher priority itself; the threads that matter raise
/// their own (the audio callbacks, the disk reader).
#[cfg(not(windows))]
fn above_normal_priority() {}

/// femtovg (OpenGL) unless `BUBBLE_RENDERER=software`. On a Windows Surface femtovg
/// performed best; the software renderer needs no GPU at all.
fn renderer() -> &'static str {
    match std::env::var("BUBBLE_RENDERER").as_deref() {
        Ok("software" | "sw") => "software",
        Ok("wgpu" | "femtovg-wgpu") => "femtovg-wgpu",
        Ok("skia") if cfg!(target_os = "macos") => "skia",
        _ => "femtovg",
    }
}

/// The window could not be created (e.g. no usable OpenGL driver). The event loop
/// cannot be started twice in one process, so Bubble relaunches itself once with the
/// other renderer; if that fails too, it says so instead of vanishing.
fn failed_to_start(tried: &str, e: &slint::PlatformError) {
    if std::env::var_os(FALLBACK_ENV).is_none()
        && let Ok(exe) = std::env::current_exe()
    {
        let other = if tried == "software" {
            "femtovg"
        } else {
            "software"
        };
        log::info(&format!("relaunching with the {other} renderer"));
        instance::release();
        if std::process::Command::new(exe)
            .args(relaunch_args(
                std::env::args_os().skip(1).collect(),
                bubble_core::app::open_session_file(),
            ))
            .env("BUBBLE_RENDERER", other)
            .env(FALLBACK_ENV, "1")
            .spawn()
            .is_ok()
        {
            return;
        }
    }
    let log = log::dir()
        .map(|d| d.join("bubble.log").display().to_string())
        .unwrap_or_default();
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("BubbleWorks could not start")
        .set_description(format!(
            "BubbleWorks could not open its window ({e}).\n\n\
             This usually means the graphics driver is missing or too old.\n\n\
             Details are in:\n{log}"
        ))
        .show();
}

#[cfg(test)]
mod relaunch_tests {
    use super::relaunch_args;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn a_relaunch_opens_the_session_open_now() {
        let launch = vec![OsString::from("launched.bubble")];
        assert_eq!(relaunch_args(launch.clone(), None), launch);
        let now = Some(Some(PathBuf::from("now.bubble")));
        assert_eq!(relaunch_args(launch.clone(), now), [OsString::from("now.bubble")]);
        // Untitled or closed: the launch file is not reopened.
        assert!(relaunch_args(launch, Some(None)).is_empty());
    }
}
