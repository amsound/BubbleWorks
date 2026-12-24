//! The main window and the operating system, through Slint's winit accessor
//! (`unstable-winit-030`): its place on screen, the title bar's light/dark theme,
//! bringing it to the front, and where the pointer is during an OS
//! file drag.

use bubble_core::prefs::{Appearance, WindowPlace};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit;

use crate::MainWindow;
use crate::places::{self, Area, Edges};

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
    // The place kept is the window's outer corner (`place`). A Mac has to be asked for it
    // another way before the window is made (`move_to`): asked for as it is, the window
    // opened its title bar's height higher at every launch (B-148).
    if cfg!(target_os = "macos") {
        move_to(w, p.x, p.y);
    } else {
        w.set_position(slint::LogicalPosition::new(p.x, p.y));
    }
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
        Some(windows_apps_dark())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    ui.window()
        .with_winit_window(|w| w.theme())
        .flatten()
        .map(|t| t == winit::window::Theme::Dark)
}

/// Windows: whether programs are to be dark (Settings > Personalisation > Colours), read
/// from the setting itself.
#[cfg(windows)]
fn windows_apps_dark() -> bool {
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
    r == 0 && light == 0
}

/// The title bar (and on a Mac the app's menus, which macOS draws in the app's
/// appearance) follow Bubble's appearance, not only the system's (W4). On Windows every
/// Bubble window's title bar, the menu bar and the drop-down menus do (B-122).
pub fn set_title_bar_theme(ui: &MainWindow, a: Appearance) {
    #[cfg(not(windows))]
    ui.window().with_winit_window(|w| {
        w.set_theme(match a {
            Appearance::System => None,
            Appearance::Light => Some(winit::window::Theme::Light),
            Appearance::Dark => Some(winit::window::Theme::Dark),
        })
    });
    #[cfg(windows)]
    {
        let forced = match a {
            Appearance::System => None,
            Appearance::Light => Some(false),
            Appearance::Dark => Some(true),
        };
        FORCED_DARK.store(
            match forced {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            },
            std::sync::atomic::Ordering::Relaxed,
        );
        theme_all_title_bars();
        i_slint_backend_winit::set_menu_bar_theme(ui.window(), forced);
        set_menu_theme(a);
    }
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

/// Windows: Bubble's own Light (1) or Dark (2) choice for the title bars, or 0 to follow
/// the system.
#[cfg(windows)]
static FORCED_DARK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Windows: whether Bubble shows the system's appearance now (not a Light or Dark of its
/// own, from Settings, the audit or the soak).
#[cfg(windows)]
pub fn follows_system() -> bool {
    FORCED_DARK.load(std::sync::atomic::Ordering::Relaxed) == 0
}

/// Windows: whether title bars are to be dark: Bubble's choice, else the system's.
#[cfg(windows)]
fn title_bars_dark() -> bool {
    match FORCED_DARK.load(std::sync::atomic::Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => windows_apps_dark(),
    }
}

/// Windows: every Bubble window's title bar in Bubble's appearance. winit themed only
/// the window it was asked about (the main window), and the tool windows kept the
/// system's dark or light whatever Bubble showed (B-122).
#[cfg(windows)]
fn theme_all_title_bars() {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GWL_STYLE, GetWindowLongW, WS_CAPTION,
    };
    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> i32 {
        // SAFETY: a window handle Windows has just given.
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        // Windows with a title bar only (not winit's hidden message window).
        if style & WS_CAPTION == WS_CAPTION {
            theme_title_bar(hwnd as isize);
        }
        1
    }
    // SAFETY: the interface thread's own windows (every Bubble window is made there),
    // with a callback that only reads and themes each.
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(each), 0) };
}

/// Windows: one window's title bar in Bubble's appearance, kept so when Windows sends a
/// setting change: winit then puts the system's theme back on every window, as it was
/// never told of Bubble's choice (its `set_theme` does not remember one on Windows).
#[cfg(windows)]
fn theme_title_bar(hwnd: isize) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_NCDESTROY, WM_SETTINGCHANGE, WM_THEMECHANGED,
    };
    /// The subclass's id on the window (1 to 3 are Bubble's other subclasses).
    const THEME_SUBCLASS: usize = 4;

    /// Sets the title bar's theme. The subclass's data keeps what was set last (0 none
    /// yet, 1 light, 2 dark): when that changes the frame is redrawn, as Windows 10
    /// often leaves the caption as it was until the window's focus changes. It is set
    /// again each time, as winit may have put the system's theme back meanwhile.
    fn apply(hwnd: HWND) {
        use windows_sys::Win32::UI::Shell::GetWindowSubclass;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        };
        // DWMWA_USE_IMMERSIVE_DARK_MODE: 20 since Windows 10 20H1, 19 before it.
        let attribute = if windows_build() >= 18985 { 20 } else { 19 };
        let dark = title_bars_dark();
        let value: i32 = dark.into();
        // SAFETY: a window of ours and a BOOL, as the attribute takes. Windows before
        // 1809 refuses the attribute and keeps its light title bar.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                &value as *const i32 as *const std::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
        let now = if dark { 2 } else { 1 };
        let mut before = 0usize;
        // SAFETY: this window's own subclass and its data, on its thread.
        let found = unsafe { GetWindowSubclass(hwnd, Some(proc), THEME_SUBCLASS, &mut before) };
        if found != 0 && before != now {
            // SAFETY: as above; the frame is only redrawn, nothing moves or activates.
            unsafe {
                SetWindowSubclass(hwnd, Some(proc), THEME_SUBCLASS, now);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        // SAFETY: passes the message on, as a subclass must; winit handles it there.
        let r = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        match msg {
            // After winit has put the system's theme back: Bubble's choice again (or the
            // system's new one, if Bubble follows it).
            WM_SETTINGCHANGE | WM_THEMECHANGED => apply(hwnd),
            // SAFETY: this window's own subclass, removed as it goes.
            WM_NCDESTROY => unsafe {
                RemoveWindowSubclass(hwnd, Some(proc), THEME_SUBCLASS);
            },
            _ => {}
        }
        r
    }

    let hwnd = hwnd as HWND;
    if hwnd.is_null() {
        return;
    }
    use windows_sys::Win32::UI::Shell::GetWindowSubclass;
    let mut data = 0usize;
    // SAFETY: a window of ours, on its own thread, and a function valid for the whole
    // run; the subclass is added once, with nothing set yet.
    unsafe {
        if GetWindowSubclass(hwnd, Some(proc), THEME_SUBCLASS, &mut data) == 0 {
            SetWindowSubclass(hwnd, Some(proc), THEME_SUBCLASS, 0);
        }
    }
    apply(hwnd);
}

/// A window's title bar in Bubble's appearance (Windows; set for the others by
/// `set_title_bar_theme`): for a window made again.
pub fn theme_title_bar_of(w: &slint::Window) {
    #[cfg(windows)]
    theme_title_bar(hwnd(w));
    #[cfg(not(windows))]
    let _ = w;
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
            SC_CLOSE, WM_CLOSE, WM_ENDSESSION, WM_POWERBROADCAST, WM_QUERYENDSESSION,
            WM_SYSCOMMAND,
        };

        const SC_SCREENSAVE: u32 = 0xF140;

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
            // Asked of the window in front before a screen saver starts: not over a show.
            if msg == WM_SYSCOMMAND && (wparam & 0xFFF0) as u32 == SC_SCREENSAVE {
                return 0;
            }
            if msg == WM_POWERBROADCAST {
                crate::awake::power_message(wparam, lparam);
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
            crate::awake::watch_screen(h.hwnd.get() as HWND);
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
        // Its title bar in Bubble's appearance, not only the system's (B-122).
        theme_title_bar_of(w);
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

/// What the system adds round a window on the main window's screen.
#[cfg(windows)]
fn edges(main: &slint::Window) -> Edges {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_VISIBLE_FRAME_BORDER_THICKNESS, DwmGetWindowAttribute,
    };
    let s = main.scale_factor();
    let (border, top) =
        frame_at((s * 96.0).round() as u32).map_or(Edges::nearly(s), |(b, t)| (b as f32, t as f32));
    // Windows 11 says how thick its line is; Windows 10 cannot, and draws one pixel.
    let mut line = 0u32;
    if let Ok(RawWindowHandle::Win32(h)) = main.window_handle().window_handle().map(|h| h.as_raw()) {
        // SAFETY: a plain query on the window's own handle into a number of the size given.
        let r = unsafe {
            DwmGetWindowAttribute(
                h.hwnd.get() as _,
                DWMWA_VISIBLE_FRAME_BORDER_THICKNESS as u32,
                (&mut line as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if r != 0 {
            line = 0;
        }
    }
    Edges::windows(border, top, line.max(1) as f32, s)
}

/// What Windows says is round the inside of an ordinary window without menus, in pixels: at
/// the left, right and bottom, and at the top.
#[cfg(windows)]
fn frame_at(dpi: u32) -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
    use windows_sys::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
    // SAFETY: all zeros is an empty RECT.
    let mut r: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: grows the empty RECT by the frame.
    let ok = unsafe { AdjustWindowRectExForDpi(&mut r, WS_OVERLAPPEDWINDOW, 0, 0, dpi) };
    (ok != 0).then_some((-r.left, -r.top))
}

#[cfg(not(windows))]
fn edges(_main: &slint::Window) -> Edges {
    Edges { hidden: 0.0, line: 0.0, title: title_bar() }
}

/// The height of a tool window's title bar on a Mac (Windows': `edges`).
fn title_bar() -> f32 {
    #[cfg(target_os = "macos")]
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        use objc2_app_kit::{NSWindow, NSWindowStyleMask};
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        let inside = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 400.0));
        let frame = NSWindow::frameRectForContentRect_styleMask(
            inside,
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable,
            mtm,
        );
        return (frame.size.height - inside.size.height) as f32;
    }
    0.0
}

/// Pixels to one unit of `places`' sums for a place `w` reports. Windows: the desktop is
/// in pixels, whatever each screen's scale, so the main window's scale does for all. A Mac:
/// the desktop is in points, and a window reports them times its own screen's scale.
fn unit(w: &slint::Window, main: &slint::Window) -> f32 {
    if cfg!(target_os = "macos") {
        w.scale_factor()
    } else {
        main.scale_factor()
    }
}

/// What shows of a window: with its title bar, and without it (and without its menus).
/// None before the window exists.
fn areas(w: &slint::Window, main: &slint::Window) -> Option<(Area, Area)> {
    let s = unit(w, main);
    let (top, inside) = on_desktop(w)?;
    let inside = Area { x: inside.x / s, y: inside.y / s, w: inside.w / s, h: inside.h / s };
    Some((edges(main).around(&inside, top / s), inside))
}

/// The top of a window and its inside, in the units the window reports. Windows is asked
/// itself, so that a test can do it with a window that is not Slint's.
#[cfg(windows)]
fn on_desktop(w: &slint::Window) -> Option<(f32, Area)> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};
    let handle = w.window_handle();
    let RawWindowHandle::Win32(h) = handle.window_handle().ok()?.as_raw() else { return None };
    let h = h.hwnd.get() as _;
    // SAFETY: plain queries on the window's own handle, into places of the right kind.
    unsafe {
        let (mut outer, mut size): (RECT, RECT) = std::mem::zeroed();
        let mut at = POINT { x: 0, y: 0 };
        let ok = GetWindowRect(h, &mut outer) != 0
            && GetClientRect(h, &mut size) != 0
            && ClientToScreen(h, &mut at) != 0;
        let inside = Area { x: at.x as f32, y: at.y as f32, w: size.right as f32, h: size.bottom as f32 };
        ok.then_some((outer.top as f32, inside))
    }
}

#[cfg(not(windows))]
fn on_desktop(w: &slint::Window) -> Option<(f32, Area)> {
    w.with_winit_window(|w| {
        let (outer, inner) = (w.outer_position().ok()?, w.inner_position().ok()?);
        let size = w.inner_size();
        let inside =
            Area { x: inner.x as f32, y: inner.y as f32, w: size.width as f32, h: size.height as f32 };
        Some((outer.y as f32, inside))
    })
    .flatten()
}

/// The usable part (without the taskbar, or the Dock and menu bar) of the screen holding
/// the main window.
pub fn usable_screen(main: &slint::Window) -> Option<Area> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = main.window_handle();
    let handle = handle.window_handle().ok()?.as_raw();
    #[cfg(windows)]
    if let RawWindowHandle::Win32(h) = handle {
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        let s = main.scale_factor();
        // SAFETY: plain queries on the window's own handle; MONITORINFO is sized before
        // the call.
        unsafe {
            let mon = MonitorFromWindow(h.hwnd.get() as _, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(mon, &mut info) != 0 {
                let r = info.rcWork;
                return Some(Area {
                    x: r.left as f32 / s,
                    y: r.top as f32 / s,
                    w: (r.right - r.left) as f32 / s,
                    h: (r.bottom - r.top) as f32 / s,
                });
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let RawWindowHandle::AppKit(h) = handle {
        use objc2::rc::Retained;
        use objc2_app_kit::{NSScreen, NSView};
        let mtm = objc2::MainThreadMarker::new()?;
        // SAFETY: the window's own view, on the main thread.
        let view = unsafe { Retained::retain(h.ns_view.as_ptr() as *mut NSView) }?;
        let screen = view
            .window()
            .and_then(|w| w.screen())
            .or_else(|| NSScreen::mainScreen(mtm))?;
        let v = screen.visibleFrame();
        // AppKit measures up from the bottom of the first screen; windows are placed down
        // from its top.
        let top = NSScreen::screens(mtm).iter().next()?.frame().size.height;
        return Some(Area {
            x: v.origin.x as f32,
            y: (top - v.origin.y - v.size.height) as f32,
            w: v.size.width as f32,
            h: v.size.height as f32,
        });
    }
    let _ = handle;
    None
}

/// Moves a window's outer top left corner to a place on the desktop (Windows: pixels; a
/// Mac: points), shown yet or not.
fn move_to(w: &slint::Window, x: f32, y: f32) {
    if cfg!(target_os = "macos") {
        // A window not made yet is made with the inside of it at the place asked for, and
        // its title bar above.
        let made = w.with_winit_window(|_| ()).is_some();
        let y = if made { y } else { y + title_bar() };
        w.set_position(slint::LogicalPosition::new(x, y));
    } else {
        w.set_position(slint::PhysicalPosition::new(x.round() as i32, y.round() as i32));
    }
}

/// Puts a window, its inside `size`, where `places` worked out.
fn put(w: &slint::Window, main: &slint::Window, at: &Area, size: slint::LogicalSize) -> Kept {
    let s = if cfg!(target_os = "macos") { 1.0 } else { main.scale_factor() };
    let (x, y) = edges(main).outer(at);
    let kept = Kept {
        x: x * s,
        y: y * s,
        middle: ((at.x + at.w / 2.0) * s, (at.y + at.h / 2.0) * s),
        size,
    };
    move_to(w, kept.x, kept.y);
    kept
}

/// Checks a window just shown is where it was put, once it exists, and puts it right if not.
///
/// Windows makes a window on a screen of its own choice, at that screen's scale, and only
/// then moves it. Next to a screen of another scale it can be so big at first that most of
/// it still lies on the wrong one, and it keeps that one's scale. Done at once, and again a
/// moment later when any change of scale has gone through, unless the window was moved or
/// sized meanwhile. Nothing moves when it is right, as it is with one screen.
pub fn settle<T: slint::ComponentHandle + 'static>(win: &T, put: Kept) {
    settle_when_made(win.as_weak(), put, 100);
}

/// What `settle` asks of a window: a real one, or a test's pretend one.
trait OnDesktop: Clone + 'static {
    /// As `real_place`.
    fn place(&self) -> Option<(f32, f32, f32)>;
    /// The screens whose scale its place and size depend on: none on a Mac, where both are
    /// in points and right whatever the scale.
    fn scaling_screens(&self) -> Vec<Screen>;
    /// With its borders, in pixels.
    fn outer_size(&self) -> (f32, f32);
    /// Its inside, in pixels, as the system has it.
    fn inner_size(&self) -> Option<(u32, u32)>;
    /// Its inside, as Slint has it.
    fn size(&self) -> slint::LogicalSize;
    fn move_to(&self, x: f32, y: f32);
    fn set_size(&self, size: slint::LogicalSize);
}

impl<T: slint::ComponentHandle + 'static> OnDesktop for slint::Weak<T> {
    fn place(&self) -> Option<(f32, f32, f32)> {
        real_place(self.upgrade()?.window())
    }
    fn scaling_screens(&self) -> Vec<Screen> {
        match self.upgrade() {
            Some(w) if !cfg!(target_os = "macos") => screens(w.window()),
            _ => Vec::new(),
        }
    }
    fn outer_size(&self) -> (f32, f32) {
        let size = self.upgrade().and_then(|w| w.window().with_winit_window(|w| w.outer_size()));
        size.map_or((0.0, 0.0), |s| (s.width as f32, s.height as f32))
    }
    fn inner_size(&self) -> Option<(u32, u32)> {
        self.upgrade()?.window().with_winit_window(|w| w.inner_size().into())
    }
    fn size(&self) -> slint::LogicalSize {
        self.upgrade().map_or_else(Default::default, |w| w.window().size().to_logical(w.window().scale_factor()))
    }
    fn move_to(&self, x: f32, y: f32) {
        if let Some(w) = self.upgrade() {
            move_to(w.window(), x, y);
        }
    }
    fn set_size(&self, size: slint::LogicalSize) {
        if let Some(w) = self.upgrade() {
            w.window().set_size(size);
        }
    }
}

fn settle_when_made(w: impl OnDesktop, put: Kept, tries: u32) {
    use std::time::Duration;
    // It is made in the event loop's next turn: looked for every 10 ms, for a second.
    let wait = Duration::from_millis(if tries == 100 { 0 } else { 10 });
    slint::Timer::single_shot(wait, move || {
        let Some(before) = w.place() else {
            if tries > 0 {
                settle_when_made(w, put, tries - 1);
            }
            return;
        };
        correct(&w, &put, before);
        let left = (w.place(), w.inner_size());
        slint::Timer::single_shot(Duration::from_millis(150), move || {
            let Some(place) = w.place().filter(|p| Some(*p) == left.0) else { return };
            // Its size only now: Slint has heard of a change of scale by this time.
            let sized = w.inner_size() != left.1;
            correct(&w, &put, place);
            if sized {
                return;
            }
            let size = w.size();
            if (size.width - put.size.width).abs() > 1.5 || (size.height - put.size.height).abs() > 1.5 {
                w.set_size(put.size);
            }
        });
    });
}

/// A screen: where it is and how big, in the units of `Kept`, and its scale.
#[derive(Clone, Copy)]
struct Screen {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
}

impl Screen {
    fn holds(&self, (x, y): (f32, f32)) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// The screens there are; none before the window exists.
fn screens(w: &slint::Window) -> Vec<Screen> {
    w.with_winit_window(|w| {
        let screen = |m: winit::monitor::MonitorHandle| {
            let scale = m.scale_factor() as f32;
            let u = if cfg!(target_os = "macos") { scale } else { 1.0 };
            let (p, z) = (m.position(), m.size());
            Screen {
                x: p.x as f32 / u,
                y: p.y as f32 / u,
                w: z.width as f32 / u,
                h: z.height as f32 / u,
                scale,
            }
        };
        w.available_monitors().map(screen).collect()
    })
    .unwrap_or_default()
}

/// A window's outer place on the desktop (Windows: pixels; a Mac: points) and its scale, as
/// the system has them. None before it exists, or while it is minimised or fills the screen.
fn real_place(w: &slint::Window) -> Option<(f32, f32, f32)> {
    w.with_winit_window(|w| {
        if w.is_minimized() == Some(true) || w.is_maximized() || w.fullscreen().is_some() {
            return None;
        }
        let s = w.scale_factor() as f32;
        let u = if cfg!(target_os = "macos") { s } else { 1.0 };
        let p = w.outer_position().ok()?;
        Some((p.x as f32 / u, p.y as f32 / u, s))
    })
    .flatten()
}

/// Moves a window to where it was put, if it is not there or has another screen's scale.
fn correct(w: &impl OnDesktop, put: &Kept, (x, y, scale): (f32, f32, f32)) {
    let off = |a: f32, b: f32| (a - b).abs() > 1.5;
    let screen = w.scaling_screens().into_iter().find(|m| m.holds(put.middle));
    let wrong_scale = screen.filter(|m| (m.scale - scale).abs() >= 0.01).map(|m| {
        // The place that puts the window's middle on the screen's: whatever its size, most
        // of it is then on that screen, so Windows gives it that scale.
        let (width, height) = w.outer_size();
        (m.x + (m.w - width) / 2.0, m.y + (m.h - height) / 2.0)
    });
    if wrong_scale.is_none() && !off(x, put.x) && !off(y, put.y) {
        return;
    }
    if let Some((x, y)) = wrong_scale {
        w.move_to(x, y);
    }
    w.move_to(put.x, put.y);
    bubble_core::log::info(&format!(
        "a window opened at {x:.0},{y:.0} (scale {scale}); put at {:.0},{:.0}",
        put.x, put.y
    ));
}

/// Sizes a tool window not yet shown and puts it over the main window, wholly on its
/// screen. Its inside is `full`; a side is shorter, down to `least`, only when the screen
/// cannot hold it. Returns where it went and the size it got, for `settle`.
pub fn open_over(
    child: &slint::Window,
    main: &slint::Window,
    full: (f32, f32),
    least: (f32, f32),
) -> Option<Kept> {
    let Some((whole, _)) = areas(main, main) else {
        child.set_size(slint::LogicalSize::new(full.0, full.1));
        return None;
    };
    let screen = usable_screen(main).unwrap_or(whole);
    let edges = edges(main);
    let w = places::side_that_fits(full.0, least.0, 2.0 * edges.line, screen.w);
    let h = places::side_that_fits(full.1, least.1, edges.title, screen.h);
    let size = slint::LogicalSize::new(w, h);
    child.set_size(size);
    let at = places::over(&whole, &screen, edges.shown((w, h)));
    Some(put(child, main, &at, size))
}

/// Something in a window, on the desktop, from the window's `inside`.
fn from_inside(inside: &Area, a: Area) -> Area {
    Area {
        x: inside.x + a.x,
        y: inside.y + a.y,
        ..a
    }
}

/// `from_inside` for the audit.
pub fn area_on_desktop(main: &slint::Window, a: Area) -> Option<Area> {
    areas(main, main).map(|(_, inside)| from_inside(&inside, a))
}

/// For the audit: puts the main window so that `at` is what shows of it.
pub fn move_main(ui: &MainWindow, at: &Area) {
    let w = ui.window();
    let Some((whole, inside)) = areas(w, w) else { return };
    let line = edges(w).line;
    let size = slint::LogicalSize::new(at.w - 2.0 * line, at.h - (whole.h - inside.h));
    w.set_size(size);
    put(w, w, at, size);
}

/// For the audit: gives a tool window this frame, as a drag of it and of its edges would.
pub fn move_tool(w: &slint::Window, main: &slint::Window, at: &Area) {
    let edges = edges(main);
    let size = slint::LogicalSize::new(at.w - 2.0 * edges.line, at.h - edges.title);
    w.set_size(size);
    put(w, main, at, size);
}

/// For the audit: what the system says shows of a window, asked for another way than
/// `areas` does, so the sums are not checked against themselves.
pub fn real_frame(w: &slint::Window, main: &slint::Window) -> Option<Area> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = w.window_handle();
    let handle = handle.window_handle().ok()?.as_raw();
    #[cfg(windows)]
    if let RawWindowHandle::Win32(h) = handle {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
        };
        let s = main.scale_factor();
        // SAFETY: a plain query on the window's own handle into a RECT of the size given.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            let size = std::mem::size_of::<RECT>() as u32;
            let to = (&mut r as *mut RECT).cast();
            if DwmGetWindowAttribute(h.hwnd.get() as _, DWMWA_EXTENDED_FRAME_BOUNDS as u32, to, size) == 0 {
                return Some(Area {
                    x: r.left as f32 / s,
                    y: r.top as f32 / s,
                    w: (r.right - r.left) as f32 / s,
                    h: (r.bottom - r.top) as f32 / s,
                });
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let RawWindowHandle::AppKit(h) = handle {
        use objc2::rc::Retained;
        use objc2_app_kit::{NSScreen, NSView};
        let mtm = objc2::MainThreadMarker::new()?;
        // SAFETY: the window's own view, on the main thread.
        let view = unsafe { Retained::retain(h.ns_view.as_ptr() as *mut NSView) }?;
        let f = view.window()?.frame();
        let top = NSScreen::screens(mtm).iter().next()?.frame().size.height;
        return Some(Area {
            x: f.origin.x as f32,
            y: (top - f.origin.y - f.size.height) as f32,
            w: f.size.width as f32,
            h: f.size.height as f32,
        });
    }
    let _ = (handle, main);
    None
}

/// Puts a Speed bar not yet shown (its inside `w` × `h`) above or below its tile, and
/// returns where, and that for `settle`. `tile` and `quick` (quick edit, while open) are in
/// the main window's own coordinates; no tile when it is not on show. `open`: the other Speed bars, each with
/// where it opened, for one whose window is not made yet.
pub fn place_speed_bar<'a>(
    child: &slint::Window,
    main: &slint::Window,
    (w, h): (f32, f32),
    tile: Option<Area>,
    quick: Option<Area>,
    open: impl Iterator<Item = (&'a slint::Window, Option<Area>)>,
) -> Option<(Area, Kept)> {
    let (whole, inside) = areas(main, main)?;
    let screen = usable_screen(main).unwrap_or(whole);
    let [tile, quick] = [tile, quick].map(|a| a.map(|a| from_inside(&inside, a)));
    let others: Vec<Area> = open
        .filter_map(|(o, opened_at)| areas(o, main).map(|(whole, _)| whole).or(opened_at))
        .collect();
    let at = places::speed_bar(edges(main).shown((w, h)), &screen, &whole, tile, quick, &others);
    let kept = put(child, main, &at, slint::LogicalSize::new(w, h));
    Some((at, kept))
}

/// Where a window is on the desktop and how big, to open it there again or to check it
/// opened there (Windows: pixels; a Mac: points).
#[derive(Clone, Copy)]
pub struct Kept {
    x: f32,
    y: f32,
    /// A point well inside it: the screen it belongs to is the one holding this.
    middle: (f32, f32),
    /// Its inside.
    pub size: slint::LogicalSize,
}

/// A window's place and size now.
pub fn keep(w: &slint::Window) -> Kept {
    let s = if cfg!(target_os = "macos") { w.scale_factor() } else { 1.0 };
    let (pos, size) = (w.position(), w.size());
    let (x, y) = (pos.x as f32 / s, pos.y as f32 / s);
    Kept {
        x,
        y,
        middle: (x + size.width as f32 / s / 2.0, y + size.height as f32 / s / 2.0),
        size: size.to_logical(w.scale_factor()),
    }
}

/// Puts a window not yet shown back where it was, unless that is off every screen now (a
/// monitor unplugged): then None, and nothing is done.
pub fn put_back(child: &slint::Window, main: &slint::Window, kept: Kept) -> Option<Kept> {
    let s = if cfg!(target_os = "macos") { 1.0 } else { main.scale_factor() };
    put_back_on(child, &screens(main), s, kept)
}

fn put_back_on(child: &slint::Window, screens: &[Screen], s: f32, kept: Kept) -> Option<Kept> {
    // A point on its title bar must be on a screen.
    let on_a_screen = screens.iter().any(|m| m.holds((kept.x + 60.0 * s, kept.y + 12.0 * s)));
    if on_a_screen {
        move_to(child, kept.x, kept.y);
        child.set_size(kept.size);
    }
    on_a_screen.then_some(kept)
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

/// Brings Slint's default macOS app menu in line with the Mac: Quit (⌘Q) asks first, as
/// closing the main window does, whichever window is in front (`on_quit`); a Settings…
/// item for this computer's settings (`on_settings`, ⌘, as on any Mac); and a Window menu.
/// Slint keeps the app menu and the Window menu when the other menus change
/// (vendor/README.md); this is checked on every refresh and only acts when its changes are
/// missing.
#[cfg(target_os = "macos")]
///
/// `on`: whether its Settings… and About do anything now, and `quit`: whether Quit does;
/// dimmed if not.
pub fn patch_app_menu(on: bool, quit: bool) {
    use objc2::{MainThreadMarker, sel};
    use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(main) = app.mainMenu() else { return };
    let window = NSString::from_str("Window");
    // Slint puts its own menus before our Window menu; should it ever not be last, move it
    // (first in the bar, macOS would show it as the app menu).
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
                        || it.action() == Some(sel!(quitBubble:)))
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
    // Slint titles it after the program's file, which a test build may have renamed. Only
    // the item, never the menu's own title: macOS (13 at least) keeps its mark for the
    // bold app name there, and a new title overwrites it, so the name went to normal
    // weight (B-137).
    if app_item.title().to_string() != "BubbleWorks" {
        app_item.setTitle(&NSString::from_str("BubbleWorks"));
    }
    let target = SETTINGS_TARGET.with(|t| {
        t.borrow_mut()
            .get_or_insert_with(|| SettingsTarget::new(mtm))
            .clone()
    });
    for i in 0..app_menu.numberOfItems() {
        if let Some(item) = app_menu.itemAtIndex(i)
            && item.action() == Some(sel!(terminate:))
        {
            // SAFETY: quitBubble: is implemented by `SettingsTarget`, kept alive in
            // SETTINGS_TARGET for the life of the app.
            unsafe {
                item.setAction(Some(sel!(quitBubble:)));
                item.setTarget(Some(&target));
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
    for i in 0..app_menu.numberOfItems() {
        let Some(it) = app_menu.itemAtIndex(i) else { continue };
        let action = it.action();
        let on = if action == Some(sel!(quitBubble:)) {
            quit
        } else if action == Some(sel!(openSettings:)) || action == Some(sel!(aboutBubble:)) {
            on
        } else {
            continue;
        };
        if it.isEnabled() != on {
            it.setEnabled(on);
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
pub fn patch_app_menu(_on: bool, _quit: bool) {}

#[cfg(test)]
thread_local! {
    /// For tests, with none of Bubble's windows in front (`TEST_KEY`): one of the system's is.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub static TEST_SYSTEM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// For tests: a file panel is on screen.
    pub static TEST_PANEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// For tests: what `edit_in_panel` was asked for, last.
    pub static TEST_PANEL_EDIT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// Whether a window of this program has the keyboard (macOS), whoever made it.
#[cfg(target_os = "macos")]
pub fn a_window_is_key() -> bool {
    #[cfg(test)]
    if let Some(key) = TEST_KEY.get() {
        return key != 0 || TEST_SYSTEM.get();
    }
    objc2::MainThreadMarker::new().is_some_and(|mtm| {
        objc2_app_kit::NSApplication::sharedApplication(mtm).keyWindow().is_some()
    })
}

#[cfg(not(target_os = "macos"))]
pub fn a_window_is_key() -> bool {
    false
}

/// Whether one of the system's file panels is on screen (macOS).
#[cfg(target_os = "macos")]
pub fn panel_open() -> bool {
    use objc2_app_kit::{NSApplication, NSSavePanel};
    #[cfg(test)]
    if TEST_PANEL.get() {
        return true;
    }
    // The Open panel is a kind of Save panel.
    objc2::MainThreadMarker::new().is_some_and(|mtm| {
        let windows = NSApplication::sharedApplication(mtm).windows();
        windows.iter().any(|w| w.isVisible() && w.downcast_ref::<NSSavePanel>().is_some())
    })
}

#[cfg(not(target_os = "macos"))]
pub fn panel_open() -> bool {
    false
}

/// Gives Cut, Copy, Paste, Undo or Redo ("cut" …) to the field typed in, in a file panel or a
/// small window of its own (Go to Folder), as macOS' own Edit menu would.
#[cfg(target_os = "macos")]
pub fn edit_in_panel(what: &'static str) {
    use objc2::{MainThreadMarker, sel};
    #[cfg(test)]
    TEST_PANEL_EDIT.set(what);
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let action = match what {
        "cut" => sel!(cut:),
        "copy" => sel!(copy:),
        "paste" => sel!(paste:),
        "undo" => sel!(undo:),
        "redo" => sel!(redo:),
        _ => return,
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    // SAFETY: standard editing actions, sent to whatever has the keyboard (nil target).
    unsafe { app.sendAction_to_from(action, None, None) };
}

#[cfg(not(target_os = "macos"))]
pub fn edit_in_panel(_what: &'static str) {}

/// A key pressed with ⌘ on a Mac: with Shift too, and what it types. Or [`ESCAPE`].
pub type MenuKey = (bool, char);

/// Escape, pressed alone: no menu has it, but it is the Colours panel's Cancel.
pub const ESCAPE: MenuKey = (false, '\u{1b}');

/// ⌘., a Mac's Cancel: for the window in front, and never a menu's.
pub const PERIOD: MenuKey = (false, '.');

/// ⌘C.
pub const COPY: MenuKey = (false, 'c');

/// ⇧⌘A: Stop All Now.
pub const STOP_ALL_NOW: MenuKey = (true, 'a');

/// Where such a key goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum KeyGoes {
    /// On its way, to the menu bar.
    On,
    /// No further: Bubble has it.
    Taken,
    /// To the system's window in front (a question, a file panel), past the menu bar.
    ToWindow,
    /// To that window as Escape, which presses its Cancel as ⌘. does.
    Cancel,
}

/// macOS: `f` is asked about each key pressed with ⌘ before the menu bar has it. The bar
/// keeps the keys of its items from the windows, even while they are off.
#[cfg(target_os = "macos")]
pub fn on_menu_key(f: impl Fn(MenuKey) -> KeyGoes + 'static) {
    use objc2_app_kit::{NSApplication, NSEvent, NSEventMask};
    let held = std::cell::Cell::new(None);
    let block = block2::RcBlock::new(move |ev: std::ptr::NonNull<NSEvent>| {
        // SAFETY: macOS gives a live event for the length of the call.
        let event = unsafe { ev.as_ref() };
        match menu_key_goes(event, &held, &f) {
            KeyGoes::On => return ev.as_ptr(),
            KeyGoes::Taken => {}
            KeyGoes::Cancel => {
                if let Some(esc) = escape(event) {
                    return objc2::rc::Retained::autorelease_ptr(esc);
                }
            }
            KeyGoes::ToWindow => {
                let front = objc2::MainThreadMarker::new()
                    .and_then(|mtm| NSApplication::sharedApplication(mtm).keyWindow());
                if let Some(win) = front {
                    give_key(&win, event);
                }
            }
        }
        std::ptr::null_mut()
    });
    // SAFETY: the block returns the event it was given, another live one, or null.
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
    };
    // For as long as Bubble runs.
    std::mem::forget(monitor);
}

/// Escape, pressed where and when `ev` was.
#[cfg(target_os = "macos")]
pub fn escape(ev: &objc2_app_kit::NSEvent) -> Option<objc2::rc::Retained<objc2_app_kit::NSEvent>> {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    let esc = objc2_foundation::NSString::from_str("\u{1b}");
    NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown, ev.locationInWindow(), NSEventModifierFlags::empty(), ev.timestamp(),
        ev.windowNumber(), None, &esc, &esc, ev.isARepeat(), 53,
    )
}

/// Gives a window a key as the app does when no menu item has it.
#[cfg(target_os = "macos")]
pub fn give_key(win: &objc2_app_kit::NSWindow, ev: &objc2_app_kit::NSEvent) {
    if !win.performKeyEquivalent(ev) {
        win.sendEvent(ev);
    }
}

/// Where a key press goes, `f` saying so. The repeats of one that did not go to the menu bar
/// go nowhere: the window it closed may have gone, and ⌘W is Close Session then.
#[cfg(target_os = "macos")]
pub fn menu_key_goes(
    ev: &objc2_app_kit::NSEvent,
    held: &std::cell::Cell<Option<MenuKey>>,
    f: &impl Fn(MenuKey) -> KeyGoes,
) -> KeyGoes {
    let Some(key) = menu_key(ev) else {
        held.set(None);
        return KeyGoes::On;
    };
    if ev.isARepeat() {
        return if held.get() == Some(key) { KeyGoes::Taken } else { KeyGoes::On };
    }
    let goes = f(key);
    held.set((goes != KeyGoes::On).then_some(key));
    goes
}

/// The key as a menu shortcut has it.
#[cfg(target_os = "macos")]
fn menu_key(ev: &objc2_app_kit::NSEvent) -> Option<MenuKey> {
    use objc2_app_kit::NSEventModifierFlags as M;
    let with = ev.modifierFlags() & (M::Command | M::Shift | M::Control | M::Option);
    let shift = with.contains(M::Shift);
    if with.is_empty() && ev.keyCode() == 53 {
        return Some(ESCAPE);
    }
    if with != M::Command && with != (M::Command | M::Shift) {
        return None;
    }
    let one = |s: Option<objc2::rc::Retained<objc2_foundation::NSString>>| {
        s.and_then(|s| s.to_string().chars().next())
    };
    let plain = one(ev.charactersIgnoringModifiers());
    // A full stop typed with Shift, as on a French keyboard: ⌘. all the same.
    if shift && plain == Some('.') {
        return Some((false, '.'));
    }
    // With ⌘ a Russian keyboard, say, types Latin letters, and only `characters` has them.
    let c = one(ev.characters()).filter(char::is_ascii_graphic).or(plain)?;
    Some((shift, c.to_ascii_lowercase()))
}

/// The Mac's menu bar as the graphics audit checks it.
#[derive(Clone, Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct NativeMenuBar {
    pub titles: Vec<String>,
    /// Which native item is first (its address), to notice when it is replaced.
    pub app_item: usize,
    /// Whether the first menu is the app menu (it has Quit).
    pub app_menu_first: bool,
    /// Menus with nothing in them.
    pub empty: Vec<String>,
}

/// The native menu bar's state now; None where there is none to read. Reads the menu, not
/// the screen, so it needs no permission; it cannot see the weight a title is drawn in.
#[cfg(target_os = "macos")]
pub fn native_menu_bar() -> Option<NativeMenuBar> {
    use objc2::{MainThreadMarker, rc::Retained, sel};
    let app = objc2_app_kit::NSApplication::sharedApplication(MainThreadMarker::new()?);
    let main = app.mainMenu()?;
    let items: Vec<_> = (0..main.numberOfItems())
        .filter_map(|i| main.itemAtIndex(i))
        .collect();
    let first = items.first()?;
    let app_menu_first = first.submenu().is_some_and(|m| {
        (0..m.numberOfItems()).any(|i| {
            m.itemAtIndex(i)
                .is_some_and(|it| it.action() == Some(sel!(quitBubble:)))
        })
    });
    Some(NativeMenuBar {
        titles: items.iter().map(|i| i.title().to_string()).collect(),
        app_item: Retained::as_ptr(first) as usize,
        app_menu_first,
        empty: items
            .iter()
            .filter(|i| i.submenu().is_none_or(|m| m.numberOfItems() == 0))
            .map(|i| i.title().to_string())
            .collect(),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn native_menu_bar() -> Option<NativeMenuBar> {
    None
}

#[cfg(target_os = "macos")]
objc2::define_class!(
    /// Answers Bubble ▸ Settings…, About Bubble and Quit by running the handlers
    /// `on_settings`, `on_about` and `on_quit` set.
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

        #[unsafe(method(quitBubble:))]
        fn quit_bubble(&self, _sender: Option<&objc2::runtime::AnyObject>) {
            ON_QUIT.with(|f| {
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
    static ON_QUIT: std::cell::RefCell<Option<Box<dyn Fn()>>> =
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

/// What Quit in the app menu does (macOS; elsewhere it is File ▸ Exit).
pub fn on_quit(f: impl Fn() + 'static) {
    ON_QUIT.with(|s| *s.borrow_mut() = Some(Box::new(f)));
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

#[cfg(test)]
thread_local! {
    /// For tests, whose windows never have the keyboard: the window (its address) that is
    /// said to have it, 0 for none of Bubble's.
    pub static TEST_KEY: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Whether the window has the keyboard (is the key window).
pub fn is_key(w: &slint::Window) -> bool {
    #[cfg(test)]
    if let Some(key) = TEST_KEY.get() {
        return key == std::ptr::from_ref(w) as usize;
    }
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
/// (a click on it then brings the dialog forward). macOS: the buttons and the moving of its
/// title bar; the rest is Bubble's (`blocked` in main.slint, `App::keep_tool_in_front`).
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
    #[cfg(target_os = "macos")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = w.window_handle();
        if let Ok(RawWindowHandle::AppKit(h)) = handle.window_handle().map(|h| h.as_raw())
            // SAFETY: the window's own view, on the main thread.
            && let Some(view) =
                unsafe { objc2::rc::Retained::retain(h.ns_view.as_ptr() as *mut objc2_app_kit::NSView) }
            && let Some(win) = view.window()
        {
            set_title_bar_enabled(&win, on);
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (w, on);
}

#[cfg(target_os = "macos")]
pub fn set_title_bar_enabled(win: &objc2_app_kit::NSWindow, on: bool) {
    use objc2_app_kit::NSWindowButton as B;
    for b in [B::CloseButton, B::MiniaturizeButton, B::ZoomButton] {
        if let Some(b) = win.standardWindowButton(b)
            && b.isEnabled() != on
        {
            b.setEnabled(on);
        }
    }
    if win.isMovable() != on {
        win.setMovable(on);
    }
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

/// When that menu last closed.
#[cfg_attr(not(windows), allow(dead_code))]
static MENU_CLOSED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// How long after a menu closes a click in it may still be on its way.
pub const MENU_SETTLES: std::time::Duration = std::time::Duration::from_millis(100);

/// Windows says a menu opened on the main window.
#[cfg(any(windows, test))]
pub fn menu_opened() {
    MENU_OPEN.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Windows says it closed.
#[cfg(any(windows, test))]
pub fn menu_closed() {
    if let Ok(mut closed) = MENU_CLOSED.lock() {
        *closed = Some(std::time::Instant::now());
    }
    MENU_OPEN.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Windows: a menu is open on the main window, or closed so lately that a click in it may
/// still be on its way: its items must stay where they are. (On a Mac the vendored backend
/// sees to that.)
pub fn menu_in_use() -> bool {
    MENU_OPEN.load(std::sync::atomic::Ordering::Relaxed)
        || MENU_CLOSED
            .lock()
            .is_ok_and(|c| c.is_some_and(|t| t.elapsed() < MENU_SETTLES))
}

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
                    menu_opened();
                    // SAFETY: this window; the timer is killed when the menu closes.
                    unsafe { SetTimer(hwnd, MENU_TIMER, 16, None) };
                }
                WM_EXITMENULOOP => {
                    menu_closed();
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

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{RepaintBufferType, SoftwareRenderer};
    use slint::platform::{Platform, Renderer, WindowAdapter, WindowEvent, WindowProperties};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    /// A window that is never made or shown: it only notes what it is asked for, and is
    /// where and as big as the test says.
    struct Asked {
        window: slint::Window,
        renderer: SoftwareRenderer,
        position: RefCell<Option<slint::WindowPosition>>,
        at: Cell<slint::PhysicalPosition>,
        size: Cell<slint::PhysicalSize>,
        /// The least the system lets it be sized to by hand.
        least: Cell<Option<slint::LogicalSize>>,
        /// A window of Windows' own to stand for it.
        #[cfg(windows)]
        real: Cell<Option<std::num::NonZeroIsize>>,
    }

    impl WindowAdapter for Asked {
        fn window(&self) -> &slint::Window {
            &self.window
        }
        fn size(&self) -> slint::PhysicalSize {
            self.size.get()
        }
        fn set_size(&self, size: slint::WindowSize) {
            self.size.set(size.to_physical(self.window.scale_factor()));
        }
        fn renderer(&self) -> &dyn Renderer {
            &self.renderer
        }
        fn position(&self) -> Option<slint::PhysicalPosition> {
            Some(self.at.get())
        }
        fn set_position(&self, position: slint::WindowPosition) {
            *self.position.borrow_mut() = Some(position);
        }
        fn update_window_properties(&self, properties: WindowProperties<'_>) {
            self.least.set(properties.layout_constraints().min);
        }
        #[cfg(windows)]
        fn window_handle_06(
            &self,
        ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
            use raw_window_handle::{HandleError, Win32WindowHandle, WindowHandle};
            let hwnd = self.real.get().ok_or(HandleError::Unavailable)?;
            // SAFETY: the test keeps that window for as long as it uses this one.
            Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(hwnd).into()) })
        }
    }

    thread_local! {
        /// The last window made, and the time Slint's timers see.
        static LAST: RefCell<Option<Rc<Asked>>> = const { RefCell::new(None) };
        static NOW: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    }

    struct Pretend;

    impl Platform for Pretend {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            let asked = Rc::new_cyclic(|me: &std::rc::Weak<Asked>| Asked {
                window: slint::Window::new(me.clone()),
                renderer: SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer),
                position: RefCell::new(None),
                at: Cell::default(),
                size: Cell::new(slint::PhysicalSize::new(1200, 760)),
                least: Cell::new(None),
                #[cfg(windows)]
                real: Cell::new(None),
            });
            LAST.set(Some(asked.clone()));
            Ok(asked)
        }
        fn duration_since_start(&self) -> Duration {
            NOW.get()
        }
    }

    fn pretend() {
        slint::platform::set_platform(Box::new(Pretend)).unwrap();
    }

    /// The scales tried: 100 % to 200 %.
    #[cfg(windows)]
    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    /// As Bubble is: Windows then gives sizes at the scale asked for.
    #[cfg(windows)]
    fn know_scales() {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        // SAFETY: a setting of this test's own thread.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    /// `edges` takes a window's frame from Windows at each scale. Checked against the parts
    /// Microsoft describes, asked for another way: the sizing border and its padding all
    /// round, and the caption on top. No window is needed, nor a screen.
    #[cfg(windows)]
    #[test]
    fn the_frame_is_windows_own_at_each_scale() {
        use windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi;
        use windows_sys::Win32::UI::WindowsAndMessaging::{SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYCAPTION};
        know_scales();
        pretend();
        let ui = MainWindow::new().unwrap();
        for s in SCALES {
            let dpi = (s * 96.0) as u32;
            // SAFETY: plain queries.
            let part = |what| unsafe { GetSystemMetricsForDpi(what, dpi) };
            let border = part(SM_CXSIZEFRAME) + part(SM_CXPADDEDBORDER);
            let top = border + part(SM_CYCAPTION);
            println!("{dpi} dpi: {border} at the sides, {top} on top");
            assert!(border > 0 && top > border, "{dpi} dpi: {border}, {top}");
            assert_eq!(frame_at(dpi), Some((border, top)), "{dpi} dpi");
            // Worked out from the audit's logs: a Surface Go 3 (144) and a Pro 7 (192).
            let logged = match dpi {
                144 => Some((11, 45)),
                192 => Some((13, 58)),
                _ => None,
            };
            if logged.is_some_and(|l| l != (border, top)) {
                say(&format!("window frames have other sizes on this PC: {border}, {top} at {dpi} dpi, not {logged:?}"));
            }
            ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: s });
            let e = edges(ui.window());
            let line = e.line * s;
            assert!(line >= 1.0 && (line - line.round()).abs() < 0.01, "{dpi} dpi: a line of {line}");
            assert!((e.hidden * s + line - border as f32).abs() < 0.01, "{dpi} dpi: {e:?}");
            assert!((e.title * s - line - top as f32).abs() < 0.01, "{dpi} dpi: {e:?}");
        }
    }

    /// What shows of an open window is its inside with the line round it, below its title
    /// bar. With a window of Windows' own, made but never shown, so no screen is needed.
    #[cfg(windows)]
    #[test]
    fn an_open_window_is_counted_with_the_line_round_it() {
        use windows_sys::Win32::Foundation::{POINT, RECT};
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetClientRect, GetWindowRect, WS_OVERLAPPEDWINDOW,
        };
        know_scales();
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let none = std::ptr::null_mut();
        // SAFETY: a plain window of a class Windows has, destroyed below.
        let hwnd = unsafe {
            CreateWindowExW(
                0, class.as_ptr(), std::ptr::null(), WS_OVERLAPPEDWINDOW, 120, 90, 500, 300, none, none, none,
                std::ptr::null(),
            )
        };
        let Some(real) = std::num::NonZeroIsize::new(hwnd as isize) else {
            let why = std::io::Error::last_os_error();
            return leave_out(&format!("an open window's frame: Windows makes no window here ({why})"));
        };
        // SAFETY: plain queries on that window.
        let (outer, size, at) = unsafe {
            let (mut outer, mut size): (RECT, RECT) = std::mem::zeroed();
            let mut at = POINT { x: 0, y: 0 };
            assert!(GetWindowRect(hwnd, &mut outer) != 0 && GetClientRect(hwnd, &mut size) != 0);
            assert!(ClientToScreen(hwnd, &mut at) != 0);
            (outer, size, at)
        };
        assert!(outer.left < at.x && outer.top < at.y && size.right > 0 && size.bottom > 0);
        pretend();
        let ui = MainWindow::new().unwrap();
        assert!(areas(ui.window(), ui.window()).is_none(), "not made yet");
        LAST.with_borrow(|w| w.as_ref().unwrap().real.set(Some(real)));
        for s in SCALES {
            ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: s });
            let line = edges(ui.window()).line * s;
            assert!(line >= 1.0, "a line of {line}");
            let (whole, inside) = areas(ui.window(), ui.window()).unwrap();
            let (left, right) = (at.x as f32, (at.x + size.right) as f32);
            let bottom = (at.y + size.bottom) as f32;
            for (is, should) in [
                (inside.x, left),
                (inside.y, at.y as f32),
                (inside.right(), right),
                (inside.bottom(), bottom),
                (whole.x, left - line),
                (whole.y, outer.top as f32),
                (whole.right(), right + line),
                (whole.bottom(), bottom + line),
            ] {
                assert!((is * s - should).abs() < 0.01, "at {s}: {whole:?} round {inside:?}, a line of {line}");
            }
        }
        // SAFETY: made above, and used by nothing any more.
        unsafe { DestroyWindow(hwnd) };
    }

    /// Says something even though the test passes. Not `eprintln!`, which the test program
    /// keeps to itself then.
    #[cfg(windows)]
    fn say(what: &str) {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "NOTE: {what}");
    }

    /// This computer cannot check something: the test says so and passes, but not on a CI
    /// machine, which must be able to.
    #[cfg(windows)]
    fn leave_out(what: &str) {
        assert!(std::env::var_os("CI").is_none(), "on a CI machine: {what}");
        say(&format!("not tested: {what}"));
    }

    /// Lets this much time go by, a millisecond at a time.
    fn pass(ms: u64) {
        for _ in 0..ms {
            NOW.set(NOW.get() + Duration::from_millis(1));
            slint::platform::update_timers_and_animations();
        }
    }

    /// Where the system puts the outer corner of a new window asked for at `at`: a Mac puts
    /// its inside there and its title bar above; Windows its outer corner.
    fn made_at(y: f32) -> f32 {
        if cfg!(target_os = "macos") { y - title_bar() } else { y }
    }

    #[test]
    fn the_main_window_opens_where_it_was_launch_after_launch() {
        pretend();
        let ui = MainWindow::new().unwrap();
        let asked = LAST.take().unwrap();
        // On the main screen, on one left of and above it, and one to return to from
        // filling the screen (Windows shows that one its own way, `show_maximised`).
        let maximised = [false, cfg!(target_os = "macos")];
        for (x, y) in [(200.0, 160.0), (-1500.0, -700.0), (1700.0, 40.0)] {
            for maximized in maximised {
                let first = WindowPlace { x, y, w: 1000.0, h: 700.0, maximized };
                let mut kept = first;
                for launch in 1..=5 {
                    restore_place(&ui, Some(kept));
                    let Some(slint::WindowPosition::Logical(at)) = asked.position.take() else {
                        panic!("not asked for in logical units");
                    };
                    // What the system makes of it, and `place` then keeps.
                    kept = WindowPlace { x: at.x, y: made_at(at.y), ..kept };
                    assert_eq!(kept, first, "launch {launch}");
                }
            }
        }
    }

    /// The Playout log moved, sized and closed opens again as it was left, time after time
    /// (B-139: on a Mac each opening was a title bar higher).
    #[test]
    fn the_playout_log_opens_where_it_was_closed_time_after_time() {
        pretend();
        let screens = [
            Screen { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0, scale: 1.0 },
            Screen { x: -2560.0, y: -900.0, w: 2560.0, h: 1440.0, scale: 1.0 },
        ];
        for scale in [1.0, 1.5, 2.0] {
            // Places are in pixels; a Mac's are points times the window's scale.
            let u = if cfg!(target_os = "macos") { scale } else { 1.0 };
            for (x, y) in [(300.0, 220.0), (-2000.0, -640.0)] {
                let mut kept: Option<Kept> = None;
                for opening in 0..5 {
                    let win = crate::PlayoutLogWindow::new().unwrap();
                    let log = LAST.take().unwrap();
                    log.window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
                    let (x, y, size) = match kept {
                        // As the user leaves it the first time.
                        None => (x, y, slint::LogicalSize::new(760.0, 320.0)),
                        Some(k) => {
                            assert!(put_back_on(win.window(), &screens, 1.0, k).is_some());
                            let at = match log.position.take() {
                                Some(slint::WindowPosition::Logical(p)) => (p.x, p.y),
                                Some(slint::WindowPosition::Physical(p)) => (p.x as f32, p.y as f32),
                                None => panic!("not asked for"),
                            };
                            (at.0, made_at(at.1), log.size.get().to_logical(scale))
                        }
                    };
                    log.at.set(slint::PhysicalPosition::new((x * u) as i32, (y * u) as i32));
                    log.size.set(size.to_physical(scale));
                    let now = keep(win.window());
                    if let Some(k) = kept {
                        assert_eq!((now.x, now.y, now.size), (k.x, k.y, k.size), "opening {opening}");
                    }
                    kept = Some(now);
                }
                // Its screen unplugged: it is not put there.
                let win = crate::PlayoutLogWindow::new().unwrap();
                let kept = Kept { x: 5000.0, ..kept.unwrap() };
                assert!(put_back_on(win.window(), &screens, 1.0, kept).is_none());
                assert!(LAST.take().unwrap().position.take().is_none());
            }
        }
    }

    /// The least width the system is given for a window is the one it holds a drag to.
    #[test]
    fn settings_cannot_be_made_narrower_than_it_opens() {
        pretend();
        let win = crate::SettingsWindow::new().unwrap();
        let settings = LAST.take().unwrap();
        win.show().unwrap();
        let least = settings.least.get().expect("no least size");
        assert_eq!((least.width, least.height), (920.0, 420.0));
        win.hide().unwrap();
    }

    /// Windows' desktop, as far as `settle` goes: a window is made on the main screen, at
    /// its scale, some time after it is shown, then moved to its place. It takes the scale
    /// of the screen most of it is on, and its size in pixels goes with it.
    #[derive(Clone)]
    struct Desk(Rc<RefCell<OnDesk>>);

    struct OnDesk {
        screens: Vec<Screen>,
        made: Duration,
        x: f32,
        y: f32,
        scale: f32,
        size: slint::LogicalSize,
        moves: u32,
    }

    impl OnDesk {
        fn pixels(&self) -> (f32, f32) {
            (self.size.width * self.scale, self.size.height * self.scale)
        }
    }

    impl Desk {
        fn new(screens: &[Screen], put: &Kept, made: u64) -> Self {
            let desk = Desk(Rc::new(RefCell::new(OnDesk {
                screens: screens.to_vec(),
                made: NOW.get() + Duration::from_millis(made),
                x: 100.0,
                y: 100.0,
                scale: screens[0].scale,
                size: put.size,
                moves: 0,
            })));
            desk.move_to(put.x, put.y);
            desk.0.borrow_mut().moves = 0;
            desk
        }
        fn now(&self) -> (f32, f32, f32, f32) {
            let d = self.0.borrow();
            (d.x, d.y, d.scale, d.size.width)
        }
    }

    impl OnDesktop for Desk {
        fn place(&self) -> Option<(f32, f32, f32)> {
            let d = self.0.borrow();
            (NOW.get() >= d.made).then_some((d.x, d.y, d.scale))
        }
        fn scaling_screens(&self) -> Vec<Screen> {
            self.0.borrow().screens.clone()
        }
        fn outer_size(&self) -> (f32, f32) {
            self.0.borrow().pixels()
        }
        fn inner_size(&self) -> Option<(u32, u32)> {
            let (w, h) = self.0.borrow().pixels();
            Some((w as u32, h as u32))
        }
        fn size(&self) -> slint::LogicalSize {
            self.0.borrow().size
        }
        fn move_to(&self, x: f32, y: f32) {
            let mut d = self.0.borrow_mut();
            (d.x, d.y) = (x, y);
            d.moves += 1;
            let (w, h) = d.pixels();
            let at = Area { x, y, w, h };
            let on = |m: &Screen| at.covers(&Area { x: m.x, y: m.y, w: m.w, h: m.h });
            let most = d.screens.iter().copied().max_by(|a, b| on(a).total_cmp(&on(b))).unwrap();
            d.scale = most.scale;
        }
        fn set_size(&self, size: slint::LogicalSize) {
            self.0.borrow_mut().size = size;
        }
    }

    /// Settings over a main window on `screen`, its left edge `left` pixels from that
    /// screen's.
    fn settings_on(screen: &Screen, left: f32) -> Kept {
        let size = slint::LogicalSize::new(920.0, 588.0);
        let (x, y) = (screen.x + left, screen.y + 100.0);
        let middle = (x + size.width * screen.scale / 2.0, y + size.height * screen.scale / 2.0);
        Kept { x, y, middle, size }
    }

    #[test]
    fn a_window_beside_a_screen_of_another_scale_gets_its_own_scale_and_place() {
        pretend();
        // A window is made on the main screen, 2.5 times as big. Moved against the right side
        // of the second it hangs over the third, with more of it there.
        let all = [
            Screen { x: 0.0, y: 0.0, w: 3840.0, h: 2160.0, scale: 2.5 },
            Screen { x: 3840.0, y: 0.0, w: 1920.0, h: 1080.0, scale: 1.0 },
            Screen { x: 5760.0, y: 0.0, w: 3840.0, h: 2160.0, scale: 2.5 },
        ];
        let put = settings_on(&all[1], 1920.0 - 920.0);
        let right = (put.x, put.y, 1.0, 920.0);
        // Made at once, or late, by a slow machine.
        for made in [0, 5, 600] {
            let desk = Desk::new(&all, &put, made);
            assert_eq!(desk.now(), (put.x, put.y, 2.5, 920.0), "as Windows leaves it");
            settle_when_made(desk.clone(), put, 100);
            pass(made + 200);
            assert_eq!(desk.now(), right, "made after {made} ms");
        }
        // In the wrong place, or of the wrong size, on the right screen.
        let desk = Desk::new(&all, &put, 0);
        desk.move_to(all[1].x, 50.0);
        desk.0.borrow_mut().size = slint::LogicalSize::new(460.0, 294.0);
        settle_when_made(desk.clone(), put, 100);
        pass(200);
        assert_eq!(desk.now(), right);
        // One already right is never touched.
        desk.0.borrow_mut().moves = 0;
        settle_when_made(desk.clone(), put, 100);
        pass(300);
        assert_eq!((desk.now(), desk.0.borrow().moves), (right, 0));
        // Moved by hand meanwhile: left there.
        settle_when_made(desk.clone(), put, 100);
        pass(50);
        desk.move_to(put.x - 300.0, put.y);
        pass(300);
        assert_eq!(desk.now(), (put.x - 300.0, put.y, 1.0, 920.0));
    }
}
