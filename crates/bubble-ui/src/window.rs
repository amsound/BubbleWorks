//! The main window and the operating system, through Slint's winit accessor
//! (`unstable-winit-030`): its place on screen, the title bar's light/dark theme,
//! bringing it to the front, and where the pointer is during an OS
//! file drag.

use bubble_core::prefs::{Appearance, WindowPlace};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit;

use crate::MainWindow;

/// The window's current place in logical points,
/// or `None` while it is minimised or full screen.
pub fn place(ui: &MainWindow) -> Option<WindowPlace> {
    ui.window()
        .with_winit_window(|w| {
            if w.is_minimized() == Some(true) || w.fullscreen().is_some() {
                return None;
            }
            let s = w.scale_factor();
            let pos = w.outer_position().ok()?.to_logical::<f32>(s);
            let size = w.inner_size().to_logical::<f32>(s);
            Some(WindowPlace {
                x: pos.x,
                y: pos.y,
                w: size.width,
                h: size.height,
                maximized: w.is_maximized(),
            })
        })
        .flatten()
}

/// Opens the window where it was last closed (call before showing it).
///
/// Windows: a window to open maximised is shown once, already maximised: it waits
/// hidden at the size of the screen's work area, and `show_maximised` shows it with
/// Windows' own placement call just before Slint first shows it (winit's own way shows
/// the window, then maximises it, which flashed and could leave a maximised window
/// drawn with a restored window's frame, B-065). It opens maximised even when the size
/// to return to is unusable; that gets a default.
pub fn restore_place(ui: &MainWindow, place: Option<WindowPlace>) {
    let w = ui.window();
    #[cfg(windows)]
    if let Some(p) = place.filter(|p| p.maximized) {
        let probe = if p.usable() {
            p
        } else {
            WindowPlace {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
                maximized: true,
            }
        };
        if let Some((x, y, width, height)) = work_area_at(&probe) {
            w.set_position(slint::PhysicalPosition::new(x, y));
            w.set_size(slint::PhysicalSize::new(width, height));
            MAXIMISE_LATER.with(|m| m.set(Some(p)));
            let _ = i_slint_backend_winit::FIRST_SHOW_HOOK.set(show_maximised);
            return;
        }
    }
    let Some(p) = place.filter(WindowPlace::usable) else {
        first_place(ui);
        return;
    };
    w.set_size(slint::LogicalSize::new(p.w, p.h));
    w.set_position(slint::LogicalPosition::new(p.x, p.y));
    #[cfg(windows)]
    RESIZE_LATER.with(|r| r.set(Some((p.w, p.h))));
    if p.maximized {
        w.set_maximized(true);
    }
}

/// Windows: called just before each window is first shown. Acts once, for the main
/// window: it is the first window made (shown before the event loop starts), and it
/// takes the waiting place; later windows find none and are left to winit. Shows it
/// maximised in one step, with the place un-maximising returns to.
#[cfg(windows)]
fn show_maximised(ww: &winit::window::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Some(p) = MAXIMISE_LATER.with(|m| m.take()) else {
        return;
    };
    // The frame (title bar, menu bar and borders) as it is now, unmaximised.
    let (o, i) = (ww.outer_size(), ww.inner_size());
    let frame = (
        o.width.saturating_sub(i.width) as i32,
        o.height.saturating_sub(i.height) as i32,
    );
    let placed = match ww.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => {
            place_maximised(h.hwnd.get(), &p, frame, ww.scale_factor() as f32)
        }
        _ => false,
    };
    if placed {
        bubble_core::log::info("window opened maximised");
    } else {
        // Winit's own way: it shows the window, then maximises it.
        ww.set_maximized(true);
    }
}

/// Windows: maximises the window (showing it if hidden) with the place un-maximising
/// returns to: the saved place, or 85 % of the work area, centred, when the saved place
/// is unusable or fills the screen (a size saved while Windows had stretched the window
/// over the screen, with the keyboard cover off, B-065). Returns false if Windows
/// refused.
#[cfg(windows)]
fn place_maximised(hwnd: isize, p: &WindowPlace, frame: (i32, i32), s: f32) -> bool {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, SW_SHOWMAXIMIZED, SetWindowPlacement, WINDOWPLACEMENT,
    };
    let hwnd = hwnd as _;
    // SAFETY: the window's own handle; the structures are sized before use.
    unsafe {
        let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(hwnd, &mut wp) == 0 {
            return false;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let area = (GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info)
            != 0)
            .then_some(info.rcWork);
        let fills = |r: &windows_sys::Win32::Foundation::RECT| {
            p.w * s >= (r.right - r.left) as f32 * 0.97
                && p.h * s >= (r.bottom - r.top) as f32 * 0.85
        };
        // The restore rectangle is in workspace coordinates; with the taskbar at the
        // bottom or right they are screen coordinates, and Windows moves a window that
        // would sit under a taskbar on the top or left itself.
        match area {
            Some(r) if !p.usable() || fills(&r) => {
                let (w, h) = ((r.right - r.left) * 85 / 100, (r.bottom - r.top) * 85 / 100);
                let (x, y) = (r.left + (r.right - r.left - w) / 2, r.top + (r.bottom - r.top - h) / 2);
                wp.rcNormalPosition.left = x;
                wp.rcNormalPosition.top = y;
                wp.rcNormalPosition.right = x + w;
                wp.rcNormalPosition.bottom = y + h;
            }
            _ => {
                // The saved size is the inside of the window; the restore rectangle is
                // its outside, so the frame is added.
                wp.rcNormalPosition.left = (p.x * s) as i32;
                wp.rcNormalPosition.top = (p.y * s) as i32;
                wp.rcNormalPosition.right = (p.x * s) as i32 + (p.w * s) as i32 + frame.0;
                wp.rcNormalPosition.bottom = (p.y * s) as i32 + (p.h * s) as i32 + frame.1;
            }
        }
        wp.showCmd = SW_SHOWMAXIMIZED as u32;
        SetWindowPlacement(hwnd, &wp) != 0
    }
}

/// No saved place (a first run): Windows: 85 % of the primary screen's work area,
/// centred. Left to itself Windows puts a new window at a default spot, and at a high
/// display scale a window of the default size then hung off the bottom of the screen.
fn first_place(ui: &MainWindow) {
    #[cfg(windows)]
    {
        let probe = WindowPlace {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            maximized: false,
        };
        if let Some((x, y, width, height)) = work_area_at(&probe) {
            let (w, h) = (width * 85 / 100, height * 85 / 100);
            let w_ = ui.window();
            w_.set_size(slint::PhysicalSize::new(w, h));
            // As for a saved place: asked again after the first frame, once the menu
            // bar has taken its height, or the drawing kept the taller size and a black
            // band showed under the menu bar (seen on the ThinkPad in audit runs, which
            // always start as a first run).
            FIRST_SIZE_LATER.with(|r| r.set(Some((w, h))));
            w_.set_position(slint::PhysicalPosition::new(
                x + (width - w) as i32 / 2,
                y + (height - h) as i32 / 2,
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = ui;
}

#[cfg(windows)]
thread_local! {
    /// The place to maximise into after the first frame (see `restore_place`).
    static MAXIMISE_LATER: std::cell::Cell<Option<WindowPlace>> = const { std::cell::Cell::new(None) };
    /// The saved size of the drawing area, applied again after the first frame (see
    /// `finish_restore`).
    static RESIZE_LATER: std::cell::Cell<Option<(f32, f32)>> = const { std::cell::Cell::new(None) };
    /// A first run's size in pixels, applied again after the first frame likewise.
    static FIRST_SIZE_LATER: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

/// Windows: the window still has to be maximised (its place is not worth saving yet).
pub fn restore_pending() -> bool {
    #[cfg(windows)]
    return MAXIMISE_LATER.with(|m| m.get().is_some());
    #[cfg(not(windows))]
    false
}

/// Windows: the work area (screen without the taskbar), in pixels, of the monitor
/// holding the middle of the saved place: (x, y, width, height).
#[cfg(windows)]
fn work_area_at(p: &WindowPlace) -> Option<(i32, i32, u32, u32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    // The saved place is in logical points; the monitor's scale is not known yet, but
    // any point inside the window picks the right monitor at scale 1 to 2.
    let centre = POINT {
        x: (p.x + p.w / 4.0) as i32,
        y: (p.y + p.h / 4.0) as i32,
    };
    // SAFETY: plain queries; MONITORINFO is sized before the call.
    unsafe {
        let mon = MonitorFromPoint(centre, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut info) == 0 {
            return None;
        }
        let r = info.rcWork;
        Some((
            r.left,
            r.top,
            (r.right - r.left).max(1) as u32,
            (r.bottom - r.top).max(1) as u32,
        ))
    }
}

/// Windows: maximises a window `restore_place` opened filling the screen (call once it
/// has drawn), and sets the place un-maximising returns to.
pub fn finish_restore(ui: &MainWindow) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        // The menu bar is added once the window exists, and takes its height from the
        // drawing area: the window opened a menu bar's height short of its saved size,
        // and on some graphics drivers its surface kept the old height (a black band
        // at the top until the window was resized). Asking for the saved size again,
        // now that the menu bar is there, is a real resize that puts both right.
        if let Some((width, height)) = RESIZE_LATER.with(|r| r.take()) {
            ui.window().set_size(slint::LogicalSize::new(width, height));
        }
        if let Some((width, height)) = FIRST_SIZE_LATER.with(|r| r.take()) {
            ui.window().set_size(slint::PhysicalSize::new(width, height));
        }
        // Only if the window was shown some other way than `show_maximised` (it takes
        // the place when it runs): maximised now, after the first frame.
        let Some(p) = MAXIMISE_LATER.with(|m| m.take()) else {
            return;
        };
        let w = ui.window();
        let Ok(RawWindowHandle::Win32(h)) = w.window_handle().window_handle().map(|h| h.as_raw())
        else {
            w.set_maximized(true);
            return;
        };
        let hwnd = h.hwnd.get();
        let frame = w
            .with_winit_window(|ww| {
                let (o, i) = (ww.outer_size(), ww.inner_size());
                (
                    o.width.saturating_sub(i.width) as i32,
                    o.height.saturating_sub(i.height) as i32,
                )
            })
            .unwrap_or((0, 0));
        // Without Windows' maximise animation (a half blink as the frame and the
        // rounded corners change), on for this moment only.
        set_transitions(hwnd, false);
        if !place_maximised(hwnd, &p, frame, w.scale_factor()) {
            w.set_maximized(true);
        }
        slint::Timer::single_shot(std::time::Duration::from_millis(500), move || {
            set_transitions(hwnd, true)
        });
    }
    #[cfg(not(windows))]
    let _ = ui;
}

/// After a second monitor is unplugged, a restored place can be off every screen:
/// then the window is centred on the primary screen.
pub fn keep_on_screen(ui: &MainWindow) {
    ui.window().with_winit_window(|w| {
        let Ok(pos) = w.outer_position() else { return };
        // A point on the title bar must be on some monitor.
        let s = w.scale_factor();
        let probe = (pos.x + (60.0 * s) as i32, pos.y + (12.0 * s) as i32);
        let on_screen = w.available_monitors().any(|m| {
            let (p, z) = (m.position(), m.size());
            probe.0 >= p.x
                && probe.1 >= p.y
                && probe.0 < p.x + z.width as i32
                && probe.1 < p.y + z.height as i32
        });
        if on_screen {
            return;
        }
        let Some(m) = w
            .primary_monitor()
            .or_else(|| w.available_monitors().next())
        else {
            return;
        };
        let (mp, ms, ws) = (m.position(), m.size(), w.outer_size());
        let x = mp.x + (ms.width as i32 - ws.width as i32).max(0) / 2;
        let y = mp.y + (ms.height as i32 - ws.height as i32).max(0) / 2;
        bubble_core::log::info("saved window place is off every screen; centring it");
        w.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
    });
}

/// Whether the system uses a dark appearance (`None` before the window exists).
pub fn system_dark(ui: &MainWindow) -> Option<bool> {
    // macOS: the system setting itself, readable before the window exists and not
    // affected by Bubble's own Light/Dark choice.
    #[cfg(target_os = "macos")]
    {
        let _ = ui;
        use objc2_foundation::{NSString, NSUserDefaults};
        let style = NSUserDefaults::standardUserDefaults()
            .stringForKey(&NSString::from_str("AppleInterfaceStyle"));
        Some(style.is_some_and(|s| s.to_string() == "Dark"))
    }
    // Windows: the setting itself too. The window's own idea of it is not available
    // until the window exists, which can be after the first update, and then the
    // interface kept its dark default while the menu bar followed the system.
    #[cfg(windows)]
    {
        let _ = ui;
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW,
        };
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value = wide("AppsUseLightTheme");
        let mut light = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: NUL-terminated names and a 4-byte buffer, as a DWORD takes.
        let r = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut light as *mut u32).cast(),
                &mut len,
            )
        };
        // No value at all: Windows' own default, light.
        Some(r == 0 && light == 0)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    ui.window()
        .with_winit_window(|w| w.theme())
        .flatten()
        .map(|t| t == winit::window::Theme::Dark)
}

/// The title bar (and on a Mac the app's menus, which macOS draws in the app's
/// appearance) follow Bubble's appearance, not only the system's (W4).
pub fn set_title_bar_theme(ui: &MainWindow, a: Appearance) {
    ui.window().with_winit_window(|w| {
        w.set_theme(match a {
            Appearance::System => None,
            Appearance::Light => Some(winit::window::Theme::Light),
            Appearance::Dark => Some(winit::window::Theme::Dark),
        })
    });
    #[cfg(windows)]
    set_menu_theme(a);
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{
            NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
        };
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        // SAFETY: AppKit's constant appearance names.
        let name = unsafe {
            match a {
                Appearance::System => None,
                Appearance::Light => Some(NSAppearanceNameAqua),
                Appearance::Dark => Some(NSAppearanceNameDarkAqua),
            }
        };
        let appearance = name.and_then(NSAppearance::appearanceNamed);
        NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
    }
}

/// Windows: the drop-down and right-click menus follow Bubble's appearance (Windows
/// otherwise draws every menu of a desktop program light). Windows has no documented
/// way to ask for this; Explorer, Notepad++ and Chromium use these uxtheme.dll calls by
/// number, which have stayed the same since Windows 10 1903. On older Windows, or if
/// the calls are missing, the menus simply stay light.
#[cfg(windows)]
pub fn set_menu_theme(a: Appearance) {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    /// SetPreferredAppMode: 1 follow the system, 2 always dark, 3 always light.
    type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
    /// FlushMenuThemes: menus drawn from now on use the new mode.
    type FlushMenuThemes = unsafe extern "system" fn();
    // Before 1903 the same number is another call with another meaning.
    if windows_build() < 18362 {
        return;
    }
    let mode = match a {
        Appearance::System => 1,
        Appearance::Dark => 2,
        Appearance::Light => 3,
    };
    let name: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
    // SAFETY: uxtheme.dll from the Windows folder only (never a copy beside the
    // program); it stays loaded. The calls are looked up by their numbers and called
    // with the arguments they take since 1903.
    unsafe {
        let lib = LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if lib.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(lib, 135 as *const u8) {
            let f =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, SetPreferredAppMode>(f);
            f(mode);
        }
        if let Some(f) = GetProcAddress(lib, 136 as *const u8) {
            let f = std::mem::transmute::<unsafe extern "system" fn() -> isize, FlushMenuThemes>(f);
            f();
        }
    }
}

/// Windows' build number (19045, 22631 ...), or 0 if it cannot be read.
#[cfg(windows)]
fn windows_build() -> u32 {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    // RtlGetVersion tells the truth whatever the program's manifest says.
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    type RtlGetVersion = unsafe extern "system" fn(*mut OsVersionInfo) -> i32;
    let name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: ntdll.dll is always loaded; the structure is sized before the call.
    unsafe {
        let lib = GetModuleHandleW(name.as_ptr());
        if lib.is_null() {
            return 0;
        }
        let Some(f) = GetProcAddress(lib, c"RtlGetVersion".as_ptr().cast()) else {
            return 0;
        };
        let f = std::mem::transmute::<unsafe extern "system" fn() -> isize, RtlGetVersion>(f);
        let mut v: OsVersionInfo = std::mem::zeroed();
        v.size = std::mem::size_of::<OsVersionInfo>() as u32;
        if f(&mut v) != 0 {
            return 0;
        }
        v.build
    }
}

thread_local! {
    /// The last pop-up menu: where it opened and when it closed.
    static LAST_MENU: std::cell::Cell<Option<(f32, f32, std::time::Instant)>> =
        const { std::cell::Cell::new(None) };
}

/// Opens a system menu at (x, y); `open` returns when the menu has closed. A mouse
/// click on the button that opened it closes the menu and then reaches the button,
/// which would open it again (a tap does not): so a request from the same place just
/// after it closed is that click, and the menu stays closed.
pub fn run_menu(x: f32, y: f32, open: impl FnOnce()) {
    let same_click = LAST_MENU.get().is_some_and(|(lx, ly, closed)| {
        (lx - x).abs() < 1.0
            && (ly - y).abs() < 1.0
            && closed.elapsed() < std::time::Duration::from_millis(500)
    });
    LAST_MENU.set(None);
    if same_click {
        return;
    }
    open();
    LAST_MENU.set(Some((x, y, std::time::Instant::now())));
}

/// Windows: `hold` is asked when Windows wants to end the session (restart, shut down,
/// log off); if true Windows is held back, showing the reason, until
/// [`release_shutdown`] or until the user makes it go on. `save` runs when it really
/// ends: Windows then ends Bubble without the usual closing of its windows. winit
/// reports neither, so this listens to the window's messages itself.
pub fn on_session_end(
    ui: &MainWindow,
    save: impl Fn() + Send + Sync + 'static,
    hold: impl Fn() -> bool + Send + Sync + 'static,
) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use std::sync::OnceLock;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonCreate;
        use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SC_CLOSE, WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION, WM_SYSCOMMAND,
        };

        /// ENDSESSION_CRITICAL: Windows will not wait, whatever is answered.
        const CRITICAL: isize = 0x4000_0000;
        /// ENDSESSION_CLOSEAPP: not the end of the session, but an installer or an update
        /// (Windows' Restart Manager) asking Bubble to close so it can replace files.
        const CLOSEAPP: isize = 0x0000_0001;
        /// ENDSESSION_LOGOFF.
        const LOGOFF: isize = 0x8000_0000_u32 as i32 as isize;

        fn kind(lparam: LPARAM) -> &'static str {
            if lparam & CLOSEAPP != 0 {
                "an installer or update asking Bubble to close"
            } else if lparam & LOGOFF != 0 {
                "signing out"
            } else {
                "shutting down or restarting"
            }
        }

        static SAVE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
        static HOLD: OnceLock<Box<dyn Fn() -> bool + Send + Sync>> = OnceLock::new();

        unsafe extern "system" fn proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _id: usize,
            _data: usize,
        ) -> LRESULT {
            // Who asked the main window to close: the operator (the × button, Alt+F4,
            // the taskbar: these come as the Close command first) or something else in
            // Windows. Logged, to find what closed Bubble when a Surface's charger was
            // pulled (2026-11-28).
            thread_local!(static USER_CLOSE: std::cell::Cell<Option<std::time::Instant>> =
                const { std::cell::Cell::new(None) });
            if msg == WM_SYSCOMMAND && (wparam & 0xFFF0) as u32 == SC_CLOSE {
                USER_CLOSE.set(Some(std::time::Instant::now()));
            }
            if msg == WM_CLOSE {
                let user = USER_CLOSE
                    .take()
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2));
                bubble_core::log::info(if user {
                    "close requested by the operator (the × button, Alt+F4 or the taskbar)"
                } else {
                    "close requested by Windows or another program (not the × button, Alt+F4 or the taskbar)"
                });
            }
            if msg == WM_QUERYENDSESSION {
                bubble_core::log::info(&format!(
                    "Windows asked Bubble to end ({}{}, lparam {lparam:#x})",
                    kind(lparam),
                    if lparam & CRITICAL != 0 { ", critical" } else { "" }
                ));
            }
            // An installer or update is never a reason to stop a show (pulling a Surface's
            // charger set one off, 2026-11-28, and Bubble asked to quit): refused, with no
            // question. Windows may still end Bubble if it insists (critical).
            if msg == WM_QUERYENDSESSION && lparam & CLOSEAPP != 0 && lparam & CRITICAL == 0 {
                bubble_core::log::info("refused: Bubble stays open (close it yourself to let the update go on)");
                return 0;
            }
            if msg == WM_ENDSESSION {
                bubble_core::log::info(&format!(
                    "Windows {} the end ({}, lparam {lparam:#x})",
                    if wparam != 0 { "goes ahead with" } else { "called off" },
                    kind(lparam)
                ));
            }
            if msg == WM_QUERYENDSESSION
                && lparam & CRITICAL == 0
                && HOLD.get().is_some_and(|hold| hold())
            {
                let reason: Vec<u16> = "BubbleWorks is open: answer it to continue"
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                // SAFETY: this window, and text valid for the call.
                unsafe { ShutdownBlockReasonCreate(hwnd, reason.as_ptr()) };
                return 0;
            }
            if msg == WM_ENDSESSION
                && wparam != 0
                && let Some(save) = SAVE.get()
            {
                save();
            }
            // SAFETY: passes the message on, as a subclass must.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        let _ = SAVE.set(Box::new(save));
        let _ = HOLD.set(Box::new(hold));
        if let Ok(RawWindowHandle::Win32(h)) = ui
            .window()
            .window_handle()
            .window_handle()
            .map(|h| h.as_raw())
        {
            // SAFETY: the main window, and a function valid for the whole run.
            unsafe { SetWindowSubclass(h.hwnd.get() as HWND, Some(proc), 1, 0) };
        }
    }
    // macOS: Quit from the Dock, a script, or logging out sends the app `terminate:`,
    // which ended Bubble at once, show or no show. The app now answers Cancel after the
    // same hold as on Windows (unsaved work autosaved, and the quit question shown);
    // Bubble quits itself if the operator says so. Logging out is called off meanwhile,
    // as macOS says, and goes ahead when tried again. (While one of Bubble's own alerts
    // is open, such as the start-up card with no session, macOS refuses the quit itself.)
    #[cfg(target_os = "macos")]
    {
        let _ = (ui, save);
        let _ = MAC_HOLD.set(Box::new(hold));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (ui, save, hold);
}

#[cfg(target_os = "macos")]
static MAC_HOLD: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>> =
    std::sync::OnceLock::new();

/// macOS: teaches the app delegate (winit's) two answers it lacks, before the app has
/// finished launching: `applicationShouldTerminate:` (see [`on_session_end`]), and
/// `application:openURLs:`, which macOS sends for a session
/// double-clicked in the Finder, opened with Open With, or dropped on the Dock icon, at
/// launch or later. A file that comes while Bubble is starting opens instead of the last
/// session; later ones go to the running copy as requests, as a second launch's do on
/// Windows.
#[cfg(target_os = "macos")]
pub fn install_app_hooks() {
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::sel;

    /// NSTerminateCancel and NSTerminateNow.
    const CANCEL: usize = 0;
    const NOW: usize = 1;

    unsafe extern "C-unwind" fn should_terminate(
        _this: *mut AnyObject,
        _cmd: Sel,
        _sender: *mut AnyObject,
    ) -> usize {
        match MAC_HOLD.get() {
            Some(hold) => {
                bubble_core::log::info(
                    "macOS asked Bubble to quit (the Dock, a script or logging out)",
                );
                if hold() { CANCEL } else { NOW }
            }
            // Still starting: nothing to lose yet.
            None => NOW,
        }
    }

    unsafe extern "C-unwind" fn open_urls(
        _this: *mut AnyObject,
        _cmd: Sel,
        _app: *mut AnyObject,
        urls: *mut AnyObject,
    ) {
        if urls.is_null() {
            return;
        }
        // SAFETY: `urls` is the NSArray<NSURL *> macOS passes; count, objectAtIndex: and
        // a file URL's path are plain NSArray/NSURL calls.
        let n: usize = unsafe { objc2::msg_send![urls, count] };
        for i in 0..n {
            let url: *mut AnyObject = unsafe { objc2::msg_send![urls, objectAtIndex: i] };
            if url.is_null() {
                continue;
            }
            let path: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
                unsafe { objc2::msg_send![url, path] };
            let Some(path) = path else { continue };
            let path = std::path::PathBuf::from(path.to_string());
            bubble_core::log::info(&format!("macOS asked Bubble to open {}", path.display()));
            if !bubble_core::instance::open_at_launch(&path)
                && !bubble_core::instance::request_open(&path)
            {
                bubble_core::log::info("could not pass the file on to the running copy");
            }
        }
    }

    let Some(class) = AnyClass::get(c"WinitApplicationDelegate") else {
        bubble_core::log::info("no app delegate to add Quit and Open to");
        return;
    };
    let add = |sel: Sel, imp: Imp, types: &std::ffi::CStr| {
        // SAFETY: adds a method to the delegate's class (only if it has none of that
        // name); the function's signature matches the type encoding given.
        let added = unsafe {
            objc2::ffi::class_addMethod(
                class as *const AnyClass as *mut AnyClass,
                sel,
                imp,
                types.as_ptr(),
            )
        };
        if !added.as_bool() {
            bubble_core::log::info(&format!("app delegate: could not add {}", sel.name().to_string_lossy()));
        }
    };
    // SAFETY: the transmutes only change the function pointers' declared types to the
    // runtime's untyped IMP; the encodings say how they are called.
    unsafe {
        add(
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
                Imp,
            >(should_terminate),
            c"Q@:@",
        );
        add(
            sel!(application:openURLs:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                Imp,
            >(open_urls),
            c"v@:@@",
        );
    }
    // No window tabs: without this macOS adds Show Tab Bar and Show All Tabs to the
    // View menu, which Bubble has no use for.
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSWindow::setAllowsAutomaticWindowTabbing(false, mtm);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install_app_hooks() {}

/// Windows: the question about unsaved work has been answered, so Bubble no longer
/// stands in the way of a shutdown.
pub fn release_shutdown(ui: &MainWindow) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::Win32(h)) = ui
            .window()
            .window_handle()
            .window_handle()
            .map(|h| h.as_raw())
        {
            // SAFETY: the main window.
            unsafe {
                windows_sys::Win32::System::Shutdown::ShutdownBlockReasonDestroy(h.hwnd.get() as _)
            };
        }
    }
    #[cfg(not(windows))]
    let _ = ui;
}

/// Windows: links .bubble files to this Bubble, for the current user only (no admin
/// rights needed), or removes the link. Called at each start, so a moved Bubble follows.
pub fn link_session_files(on: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
            RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
        };
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        const CLASS: &str = r"Software\Classes\Bubble.Session";
        const EXT: &str = r"Software\Classes\.bubble";
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let set = |key: &str, value: &str| {
            let (key, value) = (wide(key), wide(value));
            let mut h: HKEY = std::ptr::null_mut();
            // SAFETY: NUL-terminated strings, valid for each call; the key is closed.
            unsafe {
                if RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    std::ptr::null(),
                    &mut h,
                    std::ptr::null_mut(),
                ) == 0
                {
                    RegSetValueExW(
                        h,
                        std::ptr::null(),
                        0,
                        REG_SZ,
                        value.as_ptr().cast(),
                        (value.len() * 2) as u32,
                    );
                    RegCloseKey(h);
                }
            }
        };
        if on {
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            let exe = exe.display().to_string();
            set(EXT, "Bubble.Session");
            set(CLASS, "BubbleWorks session");
            set(&format!(r"{CLASS}\DefaultIcon"), &format!("{exe},0"));
            set(
                &format!(r"{CLASS}\shell\open\command"),
                &format!("\"{exe}\" \"%1\""),
            );
        } else {
            for key in [EXT, CLASS] {
                let key = wide(key);
                // SAFETY: a NUL-terminated name; only Bubble's own keys.
                unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
            }
        }
        // SAFETY: tells the shell associations changed; no items are passed.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
    }
    #[cfg(not(windows))]
    let _ = on;
}

/// Windows: a tool window has no maximise button, so it stays floating at its own size.
/// In tablet mode (a Surface with its keyboard off) Windows makes every window that can
/// be maximised fill the screen, which hid the carts behind the Playout Log and Cart
/// Setup. Still resizable; a window already maximised that way is restored.
fn no_maximise(w: &slint::Window, minimise: bool) {
    #[cfg(windows)]
    w.with_winit_window(|w| {
        use slint::winit_030::winit::window::WindowButtons;
        w.set_enabled_buttons(if minimise {
            WindowButtons::CLOSE | WindowButtons::MINIMIZE
        } else {
            WindowButtons::CLOSE
        });
        if w.is_maximized() {
            bubble_core::log::info("a tool window opened maximised: restored to its size");
            w.set_maximized(false);
        }
    });
    #[cfg(not(windows))]
    let _ = (w, minimise);
}

/// Logs when a tool window comes to fill its screen or stops filling it, and whether
/// Windows calls it maximised: what tablet posture does to it (B-048). Call on resize.
pub fn note_fill(name: &'static str, w: &slint::Window) {
    #[cfg(windows)]
    {
        thread_local! {
            static FILLED: std::cell::RefCell<Vec<&'static str>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let state = w.with_winit_window(|w| {
            let size = w.outer_size();
            let screen = w.current_monitor().map(|m| m.size())?;
            let fills = size.width + 16 >= screen.width && size.height + 16 >= screen.height;
            Some((fills, w.is_maximized(), size, screen))
        });
        let Some(Some((fills, maximised, size, screen))) = state else {
            return;
        };
        FILLED.with(|f| {
            let mut f = f.borrow_mut();
            if fills == f.contains(&name) {
                return;
            }
            if fills {
                f.push(name);
            } else {
                f.retain(|n| *n != name);
            }
            bubble_core::log::info(&format!(
                "{name} window {} the screen ({}x{} of {}x{}, maximised {maximised})",
                if fills { "fills" } else { "no longer fills" },
                size.width,
                size.height,
                screen.width,
                screen.height
            ));
        });
    }
    #[cfg(not(windows))]
    let _ = (name, w);
}

/// A tool window just shown (Cart Setup, the settings windows): rounded corners, the
/// icon in its title bar, kept in front of the main window. Done again a moment later:
/// on Windows the window may not exist yet straight after `show`, and the icon set
/// then was lost (the main window sets its own after its first frame).
pub fn finish_tool<T: slint::ComponentHandle + 'static>(win: &T, ui: &MainWindow) {
    finish(win, ui, true);
}

/// As `finish_tool`, for a window that is never minimised (Cart Setup, a Speed Bar,
/// Settings, Session Settings: they are not on the taskbar, so a minimised one would be
/// lost behind the main window it belongs to). Only the Playout Log keeps its button.
pub fn finish_fixed_tool<T: slint::ComponentHandle + 'static>(win: &T, ui: &MainWindow) {
    finish(win, ui, false);
}

fn finish<T: slint::ComponentHandle + 'static>(win: &T, ui: &MainWindow, minimise: bool) {
    fn apply(w: &slint::Window, p: &slint::Window, minimise: bool) {
        keep_updating_while_moved(w, true);
        round_corners(w);
        set_icon(w);
        keep_above(w, p);
        no_maximise(w, minimise);
    }
    apply(win.window(), ui.window(), minimise);
    let (w, p) = (win.as_weak(), ui.as_weak());
    slint::Timer::single_shot(std::time::Duration::from_millis(150), move || {
        if let (Some(w), Some(p)) = (w.upgrade(), p.upgrade()) {
            apply(w.window(), p.window(), minimise);
        }
    });
}

/// Another launch asked Bubble to show itself.
pub fn bring_to_front(ui: &MainWindow) {
    ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.set_visible(true);
        w.focus_window();
    });
}

/// Where the pointer is in the window (Slint's logical coordinates), from the
/// system: winit reports dropped files without a position, and macOS sends no mouse
/// moves during a drag.
pub fn pointer_in_window(ui: &MainWindow) -> Option<(f32, f32)> {
    use mouse_position::mouse_position::Mouse;
    let Mouse::Position { x, y } = Mouse::get_mouse_position() else {
        return None;
    };
    let (inner, os) = ui
        .window()
        .with_winit_window(|w| w.inner_position().ok().map(|p| (p, w.scale_factor())))
        .flatten()?;
    // macOS reports points; Windows and X11 report pixels.
    let (px, py) = if cfg!(target_os = "macos") {
        (x as f64 * os, y as f64 * os)
    } else {
        (x as f64, y as f64)
    };
    let s = ui.window().scale_factor() as f64;
    Some((
        ((px - inner.x as f64) / s) as f32,
        ((py - inner.y as f64) / s) as f32,
    ))
}

/// Places a tool window (`w` × `h` logical points, before it is shown) in the middle of
/// the main window, and inside it when it fits: never under the Windows taskbar or
/// off the bottom of the screen when the main window is maximised.
/// The tallest a tool window may be (logical): the parent's screen less a title bar,
/// the taskbar or Dock and a margin.
fn tallest_allowed(parent: &slint::Window) -> f32 {
    // The work area less the tool window's title bar and a margin, and never more than
    // `TOOL_MAX_HEIGHT`: a section with a long list (pages, groups) scrolls instead.
    work_area(parent)
        .map_or(700.0, |(_, _, _, h)| h - 80.0)
        .min(TOOL_MAX_HEIGHT)
}

/// The tallest a Settings or Session Settings window opens (its pages scroll beyond).
const TOOL_MAX_HEIGHT: f32 = 720.0;

/// Whether the window, not maximised, has its visible frame exactly on the work area of
/// its screen (within 2 pixels): how Windows stretches windows in tablet posture. A
/// window the owner has made big by hand is never exactly there. Always false elsewhere.
pub fn stretched_over_screen(ui: &MainWindow) -> bool {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
        };
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::IsZoomed;
        let Ok(RawWindowHandle::Win32(h)) =
            ui.window().window_handle().window_handle().map(|h| h.as_raw())
        else {
            return false;
        };
        let hwnd = h.hwnd.get() as _;
        // SAFETY: plain queries on the window's own handle; the structures are sized
        // before the calls.
        unsafe {
            if IsZoomed(hwnd) != 0 {
                return false;
            }
            let mut f: RECT = std::mem::zeroed();
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                (&mut f as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            ) != 0
            {
                return false;
            }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) == 0
            {
                return false;
            }
            let r = info.rcWork;
            let near = |a: i32, b: i32| (a - b).abs() <= 2;
            near(f.left, r.left) && near(f.top, r.top) && near(f.right, r.right) && near(f.bottom, r.bottom)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = ui;
        false
    }
}

/// The work area (the screen without the taskbar or Dock) of the monitor holding
/// `win`, in logical points: (x, y, width, height).
pub fn work_area(win: &slint::Window) -> Option<(f32, f32, f32, f32)> {
    let s = win.scale_factor();
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        if let Ok(RawWindowHandle::Win32(h)) =
            win.window_handle().window_handle().map(|h| h.as_raw())
        {
            // SAFETY: plain queries on the window's own handle; MONITORINFO is sized
            // before the call.
            unsafe {
                let mon = MonitorFromWindow(h.hwnd.get() as _, MONITOR_DEFAULTTONEAREST);
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(mon, &mut info) != 0 {
                    let r = info.rcWork;
                    return Some((
                        r.left as f32 / s,
                        r.top as f32 / s,
                        (r.right - r.left) as f32 / s,
                        (r.bottom - r.top) as f32 / s,
                    ));
                }
            }
        }
    }
    win.with_winit_window(|w| {
        w.current_monitor().map(|m| {
            let (p, z) = (m.position(), m.size());
            // No work area here: allow for a menu bar and a Dock.
            let top = if cfg!(target_os = "macos") { 25.0 } else { 0.0 };
            let bottom = if cfg!(target_os = "macos") { 80.0 } else { 0.0 };
            (
                p.x as f32 / s,
                p.y as f32 / s + top,
                z.width as f32 / s,
                z.height as f32 / s - top - bottom,
            )
        })
    })
    .flatten()
}

/// A settings window's height: its first page's (`wanted`), on the screen, or
/// `default` when that could not be measured.
pub fn settings_height(parent: &slint::Window, wanted: f32, default: f32) -> f32 {
    let h = if wanted >= 300.0 { wanted.ceil() } else { default };
    h.min(tallest_allowed(parent)).max(380.0)
}

/// Centres a window of w × h (logical) on the screen holding `parent` (its work area:
/// never under the taskbar). Worked in that screen's pixels, so it lands right on a
/// second screen of another scale too.
pub fn centre_on_screen(child: &slint::Window, parent: &slint::Window, w: f32, h: f32) {
    // The title bar is outside `h`.
    const TITLE: f32 = 32.0;
    let s = parent.scale_factor();
    match work_area(parent) {
        Some((ax, ay, aw, ah)) => {
            let x = (ax + ((aw - w) / 2.0).max(0.0)) * s;
            let y = (ay + ((ah - h - TITLE) / 2.0).max(0.0)) * s;
            child.set_position(slint::PhysicalPosition::new(x.round() as i32, y.round() as i32));
        }
        None => place_over(child, parent, w, h),
    }
}

/// Whether a window at this place (a point on its title bar) would be in a screen's
/// work area now: a remembered place can be off every screen once a monitor is
/// unplugged, or under the taskbar.
pub fn on_a_screen(any: &slint::Window, pos: slint::PhysicalPosition) -> bool {
    any.with_winit_window(|w| {
        let s = w.scale_factor();
        let probe = (pos.x + (60.0 * s) as i32, pos.y + (12.0 * s) as i32);
        w.available_monitors().any(|m| {
            let (p, z) = (m.position(), m.size());
            probe.0 >= p.x
                && probe.1 >= p.y
                && probe.0 < p.x + z.width as i32
                && probe.1 < p.y + z.height as i32
        })
    })
    .unwrap_or(false)
}

pub fn place_over(child: &slint::Window, parent: &slint::Window, w: f32, h: f32) {
    let s = parent.scale_factor();
    let pos = parent.position();
    let size = parent.size();
    let (px, py) = (pos.x as f32 / s, pos.y as f32 / s);
    let (pw, ph) = (size.width as f32 / s, size.height as f32 / s);
    // The tool window's title bar is outside `h`.
    const TITLE: f32 = 32.0;
    let mut x = px + (pw - w) / 2.0;
    let mut y = py + (ph - h - TITLE) / 2.0;
    // Centred on the window, but wholly on its screen and never under the taskbar.
    if let Some((ax, ay, aw, ah)) = work_area(parent) {
        x = x.min(ax + aw - w).max(ax);
        y = y.min(ay + ah - h - TITLE).max(ay);
    }
    child.set_position(slint::LogicalPosition::new(x, y));
}

/// Windows: turns the window's open, close, minimise and maximise animations on or off.
#[cfg(windows)]
fn set_transitions(hwnd: isize, on: bool) {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
    };
    let disabled: i32 = (!on).into();
    // SAFETY: the window's own handle and a BOOL, as the attribute takes.
    unsafe {
        DwmSetWindowAttribute(
            hwnd as _,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            &disabled as *const _ as *const std::ffi::c_void,
            std::mem::size_of_val(&disabled) as u32,
        );
    }
}

/// Puts Bubble's logo in the window's title bar and the taskbar (Windows). Slint only
/// passes a window icon on when it changes, judged by a cache key, and an icon made
/// from pixels (ours) has none, so it never arrived: set it on the window directly.
pub fn set_icon(w: &slint::Window) {
    #[cfg(windows)]
    {
        let rgba: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon-256.rgba"));
        if let Ok(icon) = winit::window::Icon::from_rgba(rgba.to_vec(), 256, 256) {
            w.with_winit_window(|ww| ww.set_window_icon(Some(icon)));
        }
    }
    #[cfg(not(windows))]
    let _ = w;
}

/// The system's accent colour as (base, lighter, deeper) RGB, or `None` to keep
/// Bubble's own. Windows: its accent palette (the shades Windows 11's own controls use
/// in dark and light appearance). macOS: the accent colour in all three.
pub fn system_accent() -> Option<[[u8; 3]; 3]> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW,
        };
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent");
        let value = wide("AccentPalette");
        // Eight RGBA colours: light 3, light 2, light 1, the accent, dark 1, 2, 3, unused.
        let mut buf = [0u8; 32];
        let mut len = buf.len() as u32;
        // SAFETY: a plain registry read into a buffer of the size given.
        let ok = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_BINARY,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        } == 0;
        if !ok || len < 32 {
            return None;
        }
        let at = |i: usize| [buf[i * 4], buf[i * 4 + 1], buf[i * 4 + 2]];
        Some([at(3), at(1), at(4)])
    }
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSColor, NSColorSpace};
        let c =
            NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
        let v = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
        let rgb = [
            v(c.redComponent()),
            v(c.greenComponent()),
            v(c.blueComponent()),
        ];
        Some([rgb, rgb, rgb])
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

/// Windows: hides the window from the screen while it is shown (cloaked, as DWM calls
/// it) or brings it back. A window shown before its first frame is drawn shows white
/// for a moment; cloaked until then, it appears with its content.
pub fn cloak(w: &slint::Window, on: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
        if let Ok(RawWindowHandle::Win32(h)) = w.window_handle().window_handle().map(|h| h.as_raw())
        {
            let v: i32 = on.into();
            // SAFETY: the window's own handle and a BOOL, as the attribute takes.
            unsafe {
                DwmSetWindowAttribute(
                    h.hwnd.get() as _,
                    DWMWA_CLOAK as u32,
                    &v as *const _ as *const std::ffi::c_void,
                    std::mem::size_of_val(&v) as u32,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (w, on);
}

/// Windows: asks the touch keyboard for its number layout while a number is typed
/// (In, Out, Play delay), and for the usual one again after. Slint and winit cannot
/// ask for it on Windows, so the window's input scope is set directly (msctf.dll's
/// `SetInputScope`, looked up once: windows-sys does not bind it). Typed keys are not
/// filtered by it; a hardware keyboard is unaffected.
pub fn numeric_keys(w: &slint::Window, on: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use std::sync::OnceLock;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        type SetInputScope = unsafe extern "system" fn(*mut std::ffi::c_void, i32) -> i32;
        static F: OnceLock<Option<SetInputScope>> = OnceLock::new();
        let f = F.get_or_init(|| {
            let name: Vec<u16> = "msctf.dll\0".encode_utf16().collect();
            // SAFETY: a system library by name, and the address of a function it has
            // exported since Windows XP, taken as its documented signature.
            unsafe {
                let lib = LoadLibraryW(name.as_ptr());
                if lib.is_null() {
                    return None;
                }
                GetProcAddress(lib, c"SetInputScope".as_ptr().cast())
                    .map(|p| std::mem::transmute::<_, SetInputScope>(p))
            }
        });
        // IS_NUMBER (29) or IS_DEFAULT (0).
        if let (Some(f), Ok(RawWindowHandle::Win32(h))) =
            (f, w.window_handle().window_handle().map(|h| h.as_raw()))
        {
            let began = std::time::Instant::now();
            // SAFETY: the window's own handle and an input scope value.
            unsafe {
                f(h.hwnd.get() as _, if on { 29 } else { 0 });
            }
            // It talks to the touch keyboard: say so if it ever holds the interface up.
            let ms = began.elapsed().as_millis();
            if ms >= 20 {
                bubble_core::log::info(&format!("number keyboard request took {ms} ms"));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (w, on);
}

/// Windows 11: asks for the system's rounded window corners (Windows 10 has none and
/// ignores it). Call once the window exists.
pub fn round_corners(w: &slint::Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
        };
        if let Ok(RawWindowHandle::Win32(h)) = w.window_handle().window_handle().map(|h| h.as_raw())
        {
            let pref = DWMWCP_ROUND;
            // SAFETY: the window's own handle and a 4-byte value, as the attribute takes.
            unsafe {
                DwmSetWindowAttribute(
                    h.hwnd.get() as _,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &pref as *const _ as *const std::ffi::c_void,
                    std::mem::size_of_val(&pref) as u32,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = w;
}

/// Windows: whether the right mouse button is down now. Windows ends a context menu on
/// a right-click elsewhere and keeps that click from the window under it.
/// Also true when it was pressed and already let go since the last call (a quick
/// right-click), so call it once before the menu opens to start afresh.
pub fn right_button_down() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RBUTTON};
        // SAFETY: a plain query of the button's state. The high bit: down now; the low
        // bit: pressed since the last query.
        unsafe { GetAsyncKeyState(VK_RBUTTON as i32) as u16 & 0x8001 != 0 }
    }
    #[cfg(not(windows))]
    false
}

/// Ends a press the window is still tracking, before something modal (a menu, the
/// Colour dialog) takes the mouse: its release would never arrive, and the next click
/// would go to whatever was pressed. Released off the window, so it clicks nothing.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn end_press(w: &slint::Window) {
    for button in [
        slint::platform::PointerEventButton::Left,
        slint::platform::PointerEventButton::Right,
    ] {
        w.dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(-10_000.0, -10_000.0),
            button,
        });
    }
}

/// The window icon, rendered from `assets/logo.svg` by the build script.
pub fn icon() -> slint::Image {
    let rgba: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon-256.rgba"));
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba, 256, 256);
    slint::Image::from_rgba8(buf)
}

/// Brings Slint's default macOS app menu in line with the Mac: Quit (⌘Q) closes the
/// window, so it asks about unsaved changes like the close button does; a Settings…
/// item for this computer's settings (`on_settings`, ⌘, as on any Mac); and a Window menu. Slint rebuilds the menu bar when the menus change, so this is checked on
/// every refresh and only acts when its changes are missing.
#[cfg(target_os = "macos")]
pub fn patch_app_menu() {
    use objc2::{MainThreadMarker, sel};
    use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(main) = app.mainMenu() else { return };
    let window = NSString::from_str("Window");
    // Slint rebuilds its items when the menus change and our Window menu can end up
    // first, where macOS would show it as the app menu: keep it last.
    if let Some(item) = main.itemWithTitle(&window)
        && main.indexOfItem(&item) != main.numberOfItems() - 1
    {
        main.removeItem(&item);
        main.addItem(&item);
    }
    // The app menu is the one with Quit (⌘Q).
    let has_quit = |m: &NSMenu| {
        (0..m.numberOfItems()).any(|i| {
            m.itemAtIndex(i).is_some_and(|it| {
                it.keyEquivalent().to_string() == "q"
                    && (it.action() == Some(sel!(terminate:))
                        || it.action() == Some(sel!(performClose:)))
            })
        })
    };
    let Some((app_item, app_menu)) = (0..main.numberOfItems())
        .filter_map(|i| main.itemAtIndex(i))
        .filter_map(|it| it.submenu().map(|m| (it, m)))
        .find(|(_, m)| has_quit(m))
    else {
        return;
    };
    // Slint titles it "App"; once the menu bar changes macOS shows that title.
    let name = NSString::from_str("BubbleWorks");
    if app_item.title().to_string() != "BubbleWorks" {
        app_item.setTitle(&name);
        app_menu.setTitle(&name);
    }
    for i in 0..app_menu.numberOfItems() {
        if let Some(item) = app_menu.itemAtIndex(i)
            && item.action() == Some(sel!(terminate:))
        {
            // SAFETY: performClose: is a standard NSWindow action, sent to the key
            // window through the responder chain (nil target).
            unsafe {
                item.setAction(Some(sel!(performClose:)));
                item.setTarget(None);
            }
        }
    }
    let settings = NSString::from_str("Settings…");
    if app_menu.itemWithTitle(&settings).is_none() && app_menu.numberOfItems() >= 2 {
        // SAFETY: openSettings: is implemented by `SettingsTarget`, kept alive below
        // (a menu item does not retain its target).
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &settings,
                Some(sel!(openSettings:)),
                // ⌘, : the Mac's own shortcut for an app's settings.
                &NSString::from_str(","),
            )
        };
        let target = SETTINGS_TARGET.with(|t| {
            t.borrow_mut()
                .get_or_insert_with(|| SettingsTarget::new(mtm))
                .clone()
        });
        // SAFETY: the target answers the item's action.
        unsafe { item.setTarget(Some(&target)) };
        app_menu.insertItem_atIndex(&item, 2);
        app_menu.insertItem_atIndex(&NSMenuItem::separatorItem(mtm), 3);
    }
    // About Bubble, answered by Bubble (version and credits) rather than the standard
    // panel, which has no room for them. The menu library's own About item is pointed
    // at Bubble's: removing it (and inserting another) made the library raise an
    // Objective-C exception when it next rebuilt the menu, which aborted Bubble as a
    // session opened.
    let about = NSString::from_str("About BubbleWorks");
    let target = SETTINGS_TARGET.with(|t| {
        t.borrow_mut()
            .get_or_insert_with(|| SettingsTarget::new(mtm))
            .clone()
    });
    for i in 0..app_menu.numberOfItems() {
        if let Some(it) = app_menu.itemAtIndex(i)
            && it.action() != Some(sel!(aboutBubble:))
            && (it.title().to_string().starts_with("About ")
                || it.action() == Some(sel!(orderFrontStandardAboutPanel:)))
        {
            it.setTitle(&about);
            // SAFETY: aboutBubble: is implemented by `SettingsTarget`, kept alive in
            // SETTINGS_TARGET for the life of the app.
            unsafe {
                it.setAction(Some(sel!(aboutBubble:)));
                it.setTarget(Some(&target));
            }
        }
    }
    if main.itemWithTitle(&window).is_none() {
        let menu = NSMenu::initWithTitle(mtm.alloc(), &window);
        let add = |title: &str, action, key: &str| {
            // SAFETY: standard NSWindow / NSApplication actions with a nil target.
            unsafe {
                menu.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            }
        };
        add("Minimize", sel!(performMiniaturize:), "m");
        add("Zoom", sel!(performZoom:), "");
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add("Bring All to Front", sel!(arrangeInFront:), "");
        let item = NSMenuItem::new(mtm);
        item.setTitle(&window);
        item.setSubmenu(Some(&menu));
        main.addItem(&item);
        app.setWindowsMenu(Some(&menu));
    }
}

#[cfg(not(target_os = "macos"))]
pub fn patch_app_menu() {}

#[cfg(target_os = "macos")]
objc2::define_class!(
    /// Answers Bubble ▸ Settings… and About Bubble by running the handlers `on_settings`
    /// and `on_about` set.
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = objc2::MainThreadOnly]
    #[name = "BubbleSettingsTarget"]
    struct SettingsTarget;

    impl SettingsTarget {
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&objc2::runtime::AnyObject>) {
            ON_SETTINGS.with(|f| {
                if let Some(f) = f.borrow().as_ref() {
                    f();
                }
            });
        }

        #[unsafe(method(aboutBubble:))]
        fn about_bubble(&self, _sender: Option<&objc2::runtime::AnyObject>) {
            ON_ABOUT.with(|f| {
                if let Some(f) = f.borrow().as_ref() {
                    f();
                }
            });
        }
    }
);

#[cfg(target_os = "macos")]
impl SettingsTarget {
    fn new(mtm: objc2::MainThreadMarker) -> objc2::rc::Retained<Self> {
        use objc2::MainThreadOnly;
        // SAFETY: NSObject's init, on a freshly allocated object.
        unsafe { objc2::msg_send![Self::alloc(mtm), init] }
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static SETTINGS_TARGET: std::cell::RefCell<Option<objc2::rc::Retained<SettingsTarget>>> =
        const { std::cell::RefCell::new(None) };
}

thread_local! {
    static ON_SETTINGS: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

thread_local! {
    static ON_ABOUT: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// What Bubble ▸ About Bubble does (macOS; elsewhere it is in the Help menu).
pub fn on_about(f: impl Fn() + 'static) {
    ON_ABOUT.with(|s| *s.borrow_mut() = Some(Box::new(f)));
}

/// What Bubble ▸ Settings… does (macOS; elsewhere it is File ▸ Settings…).
pub fn on_settings(f: impl Fn() + 'static) {
    ON_SETTINGS.with(|s| *s.borrow_mut() = Some(Box::new(f)));
}

/// Whether this computer has a touch screen (Windows tablets such as the Surface).
#[cfg(windows)]
pub fn has_touch_screen() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_MAXIMUMTOUCHES};
    // SAFETY: a plain query with no pointers.
    unsafe { GetSystemMetrics(SM_MAXIMUMTOUCHES) > 0 }
}

#[cfg(not(windows))]
pub fn has_touch_screen() -> bool {
    false
}

/// Runs `f` on the UI thread once the current event handler has returned. Native
/// menus and alerts run their own event loop; started inside a Slint timer or a winit
/// handler, that loop re-enters them (a panic on macOS). On a Mac the main dispatch
/// queue runs it outside both; elsewhere Slint's own queue.
pub fn on_main(f: impl FnOnce() + Send + 'static) {
    #[cfg(target_os = "macos")]
    dispatch2::DispatchQueue::main().exec_async(f);
    #[cfg(not(target_os = "macos"))]
    let _ = slint::invoke_from_event_loop(f);
}

#[cfg(target_os = "macos")]
thread_local! {
    static MAIN_MENU: std::cell::RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSMenu>>> =
        const { std::cell::RefCell::new(None) };
}

/// A Mac has one menu bar, and Slint gives a window with no menu of its own an empty
/// one when it becomes key. So a tool window keeps the main window's: remember it
/// while the main window is key, and put it back when the tool window becomes key.
pub fn remember_menu() {
    #[cfg(target_os = "macos")]
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        let menu = objc2_app_kit::NSApplication::sharedApplication(mtm).mainMenu();
        MAIN_MENU.with(|m| *m.borrow_mut() = menu);
    }
}

/// See `remember_menu`. Runs after Slint has swapped in its own.
pub fn restore_menu() {
    #[cfg(target_os = "macos")]
    on_main(|| {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        MAIN_MENU.with(|m| {
            if let Some(menu) = m.borrow().as_ref() {
                objc2_app_kit::NSApplication::sharedApplication(mtm).setMainMenu(Some(menu));
            }
        });
    });
}

/// Whether the window has the keyboard (is the key window).
pub fn is_key(w: &slint::Window) -> bool {
    w.with_winit_window(|w| w.has_focus()).unwrap_or(false)
}

/// Keeps a tool window (Cart Setup) in front of the main window until it is closed.
/// macOS: the floating level, hidden while Bubble is in the background, as inspector
/// windows are. Windows: owned by the main window, which it then always stays above.
pub fn keep_above(child: &slint::Window, parent: &slint::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let raw = |w: &slint::Window| w.window_handle().window_handle().map(|h| h.as_raw()).ok();
    #[cfg(target_os = "macos")]
    {
        let _ = parent;
        use objc2::rc::Retained;
        use objc2_app_kit::{NSFloatingWindowLevel, NSView};
        if let Some(RawWindowHandle::AppKit(h)) = raw(child)
            && let Some(view) = unsafe { Retained::retain(h.ns_view.as_ptr() as *mut NSView) }
            && let Some(win) = view.window()
        {
            win.setLevel(NSFloatingWindowLevel);
            win.setHidesOnDeactivate(true);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_HWNDPARENT, SetWindowLongPtrW};
        if let (Some(RawWindowHandle::Win32(c)), Some(RawWindowHandle::Win32(p))) =
            (raw(child), raw(parent))
        {
            unsafe { SetWindowLongPtrW(c.hwnd.get() as _, GWLP_HWNDPARENT, p.hwnd.get()) };
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (child, parent, raw);
}

/// Windows: turns all input to a window on or off, as a modal dialog does for its owner
/// (a click on it then brings the dialog forward).
pub fn set_enabled(w: &slint::Window, on: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
        let handle = w.window_handle();
        if let Ok(RawWindowHandle::Win32(h)) = handle.window_handle().map(|h| h.as_raw()) {
            // SAFETY: the window's own handle.
            unsafe { EnableWindow(h.hwnd.get() as _, on.into()) };
        }
    }
    #[cfg(not(windows))]
    let _ = (w, on);
}

/// Tells the window where the pointer really is. It hears nothing while it is disabled or
/// behind another window, and a click would otherwise land where the pointer last was.
pub fn sync_pointer(ui: &MainWindow) {
    if let Some((x, y)) = pointer_in_window(ui) {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
    }
}

/// Gives a window of Bubble's the keyboard. Windows: directly, not through winit's
/// `focus_window`, after which the event loop can sleep through its timers until the
/// next message arrives (the interface stops updating).
pub fn focus(w: &slint::Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
        let handle = w.window_handle();
        if let Ok(RawWindowHandle::Win32(h)) = handle.window_handle().map(|h| h.as_raw()) {
            // SAFETY: the window's own handle.
            unsafe { SetForegroundWindow(h.hwnd.get() as _) };
        }
    }
    #[cfg(not(windows))]
    w.with_winit_window(|w| w.focus_window());
}

/// Windows: a menu (the menu bar's or a context menu) is open on the main window.
#[cfg_attr(not(windows), allow(dead_code))]
pub static MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The main window's HWND (Windows; 0 elsewhere or before it exists).
pub fn hwnd(w: &slint::Window) -> isize {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::Win32(h)) = w.window_handle().window_handle().map(|h| h.as_raw())
        {
            return h.hwnd.get();
        }
    }
    let _ = w;
    0
}

/// Windows: moving or resizing a window (dragging its title bar or edge, or holding a
/// finger on the title bar) runs Windows' own message loop until it is let go, and that
/// loop runs no Slint timers: every Bubble window stopped updating meanwhile (B-052).
/// As for an open menu (below), a timer keeps them going, and the stall watchdog is
/// told. Safe to call again for the same window (the subclass is replaced).
pub fn keep_updating_while_moved(w: &slint::Window, tool: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP,
            HTTOPLEFT, HTTOPRIGHT, KillTimer, SC_MOVE, SC_SIZE, SetTimer, WM_ENTERMENULOOP,
            WM_ENTERSIZEMOVE, WM_EXITMENULOOP, WM_EXITSIZEMOVE, WM_NCLBUTTONDOWN,
            WM_SYSCOMMAND, WM_TIMER,
        };

        /// The timer's id on the window (any number other timers there do not use).
        const MOVE_TIMER: usize = 0xB0B2;
        /// An update has been asked of the event loop and not yet run: no more are asked
        /// meanwhile, so they never pile up.
        static ASKED: AtomicBool = AtomicBool::new(false);

        fn start(hwnd: HWND) {
            crate::stall::MOVING.store(true, Relaxed);
            // SAFETY: this window; the timer is killed when the move ends.
            unsafe { SetTimer(hwnd, MOVE_TIMER, 16, None) };
        }
        fn end(hwnd: HWND) {
            crate::stall::MOVING.store(false, Relaxed);
            // SAFETY: this window's own timer.
            unsafe { KillTimer(hwnd, MOVE_TIMER) };
        }

        unsafe extern "system" fn proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _id: usize,
            tool: usize,
        ) -> LRESULT {
            // A tool window's own menu (a finger held on its title bar opens it) runs a
            // loop with no Slint timers too; the main window's menus are covered by
            // `keep_menus_out_of_the_way`.
            if tool != 0 {
                match msg {
                    WM_ENTERMENULOOP => {
                        crate::stall::TOOL_MENU.store(true, Relaxed);
                        // SAFETY: this window; killed when the menu closes.
                        unsafe { SetTimer(hwnd, MOVE_TIMER, 16, None) };
                    }
                    WM_EXITMENULOOP => {
                        crate::stall::TOOL_MENU.store(false, Relaxed);
                        if !crate::stall::MOVING.load(Relaxed) {
                            // SAFETY: this window's own timer.
                            unsafe { KillTimer(hwnd, MOVE_TIMER) };
                        }
                    }
                    _ => {}
                }
            }
            // A press on the title bar or an edge: Windows waits inside it until the
            // pointer moves (a finger held still on the title bar), then runs the move
            // loop, all before the call returns. The timer covers the whole of it.
            let edge = matches!(
                wparam as u32,
                HTCAPTION
                    | HTLEFT
                    | HTRIGHT
                    | HTTOP
                    | HTBOTTOM
                    | HTTOPLEFT
                    | HTTOPRIGHT
                    | HTBOTTOMLEFT
                    | HTBOTTOMRIGHT
            );
            let menu_move = msg == WM_SYSCOMMAND
                && matches!((wparam & 0xFFF0) as u32, SC_MOVE | SC_SIZE);
            if (msg == WM_NCLBUTTONDOWN && edge) || menu_move {
                start(hwnd);
                // SAFETY: passes the message on, as a subclass must.
                let r = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                end(hwnd);
                return r;
            }
            match msg {
                // Any other way into the loop (the keyboard's Move and Size).
                WM_ENTERSIZEMOVE => start(hwnd),
                WM_EXITSIZEMOVE => end(hwnd),
                // Through the event loop, as Slint's timers normally run, so winit keeps
                // its own order of window messages around the update.
                WM_TIMER if wparam == MOVE_TIMER => {
                    if !ASKED.swap(true, Relaxed) {
                        let _ = slint::invoke_from_event_loop(|| {
                            ASKED.store(false, Relaxed);
                            slint::platform::update_timers_and_animations();
                        });
                    }
                    return 0;
                }
                _ => {}
            }
            // SAFETY: passes the message on, as a subclass must.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        if let Ok(RawWindowHandle::Win32(h)) = w.window_handle().window_handle().map(|h| h.as_raw())
        {
            // SAFETY: a window of Bubble's, and a function valid for the whole run.
            unsafe { SetWindowSubclass(h.hwnd.get() as HWND, Some(proc), 3, usize::from(tool)) };
        }
    }
    #[cfg(not(windows))]
    let _ = (w, tool);
}

/// Windows: the menu bar must never take the keyboard or stop the window updating.
/// Alt or F10 alone puts a window's menu bar in menu mode, where keys go to the menu
/// (hot keys did nothing) and the menu's own message loop runs no Slint timers (the
/// window stopped updating until Esc). So Alt and F10 alone are ignored; Alt with a
/// menu's letter still opens it. While a menu is open, by mouse or letter, a timer
/// keeps Slint's timers, and so the window, going.
pub fn keep_menus_out_of_the_way(ui: &MainWindow) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            KillTimer, SC_KEYMENU, SetTimer, WM_ENTERMENULOOP, WM_EXITMENULOOP, WM_SYSCOMMAND,
            WM_TIMER,
        };

        /// The timer's id on the window (any number other timers there do not use).
        const MENU_TIMER: usize = 0xB0B1;

        unsafe extern "system" fn proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _id: usize,
            _data: usize,
        ) -> LRESULT {
            match msg {
                // A menu letter comes in lparam; Alt or F10 alone has none.
                WM_SYSCOMMAND if wparam & 0xFFF0 == SC_KEYMENU as usize && lparam == 0 => {
                    return 0;
                }
                WM_ENTERMENULOOP => {
                    MENU_OPEN.store(true, std::sync::atomic::Ordering::Relaxed);
                    // SAFETY: this window; the timer is killed when the menu closes.
                    unsafe { SetTimer(hwnd, MENU_TIMER, 16, None) };
                }
                WM_EXITMENULOOP => {
                    MENU_OPEN.store(false, std::sync::atomic::Ordering::Relaxed);
                    // SAFETY: this window's own timer.
                    unsafe { KillTimer(hwnd, MENU_TIMER) };
                }
                WM_TIMER if wparam == MENU_TIMER => {
                    slint::platform::update_timers_and_animations();
                    return 0;
                }
                _ => {}
            }
            // SAFETY: passes the message on, as a subclass must.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        if let Ok(RawWindowHandle::Win32(h)) = ui
            .window()
            .window_handle()
            .window_handle()
            .map(|h| h.as_raw())
        {
            // SAFETY: the main window, and a function valid for the whole run.
            unsafe { SetWindowSubclass(h.hwnd.get() as HWND, Some(proc), 2, 0) };
        }
    }
    #[cfg(not(windows))]
    let _ = ui;
}
