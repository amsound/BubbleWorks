//! When a window can't be drawn (a lost graphics device, a surface error, a driver
//! fault), Bubble keeps running: audio, hot keys and MIDI don't depend on drawing. The
//! winit backend (vendor/i-slint-backend-winit, `draw_failure.rs`) logs the error, skips
//! the frame, retries, and rebuilds the window's graphics after a few failures in a row.
//! This file is the app's side of that: re-hooking a rebuilt window, closing a tool
//! window that can't draw, telling the operator when the main window can't, and the
//! `BUBBLE_TEST_FAIL_DRAW` test aid.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use i_slint_backend_winit::DrawTrouble;
use slint::ComponentHandle;

use super::{App, log_info, window, with};

/// What the operator is told when the main window can't be drawn, even after the
/// graphics were rebuilt (shown when nothing is playing; the alerts say so meanwhile).
const SHORT: &str = "The display failed (details when nothing is playing)";
const FULL: &str = "The display stopped drawing and could not be recovered. Audio, hot keys \
and MIDI are not affected. Restart BubbleWorks when convenient. If it happens again, start \
BubbleWorks with the software renderer (set BUBBLE_RENDERER=software).";

/// Frames still to be failed for `BUBBLE_TEST_FAIL_DRAW`: below 0 is every frame.
static FAIL_LEFT: AtomicI64 = AtomicI64::new(0);

thread_local! {
    static APP: RefCell<Option<Weak<RefCell<App>>>> = const { RefCell::new(None) };
    /// The main window, to tell it from the tool windows.
    static MAIN: Cell<usize> = const { Cell::new(0) };
}

fn ptr(w: &slint::Window) -> usize {
    w as *const slint::Window as usize
}

/// Connects the backend's reports to the app. Called once the main window exists.
pub(super) fn install(app: &Rc<RefCell<App>>, ui: &crate::MainWindow) {
    APP.with(|a| *a.borrow_mut() = Some(Rc::downgrade(app)));
    MAIN.set(ptr(ui.window()));
    let _ = i_slint_backend_winit::DRAW_TROUBLE_HOOK.set(on_trouble);
    let _ = i_slint_backend_winit::MAY_RECREATE_HOOK.set(may_recreate);
    // Test aid: BUBBLE_TEST_FAIL_DRAW=<n> fails the main window's next n frames (counted
    // once its first frame is up), =always fails every one. Nothing is hooked when unset.
    if let Ok(v) = std::env::var("BUBBLE_TEST_FAIL_DRAW") {
        let n = if v.eq_ignore_ascii_case("always") {
            Some(-1)
        } else {
            v.trim().parse::<i64>().ok().filter(|n| *n > 0)
        };
        if let Some(n) = n {
            FAIL_LEFT.store(n, Ordering::Relaxed);
            let _ = i_slint_backend_winit::FAIL_DRAW_HOOK.set(fail_draw);
            log_info(&format!("test aid: BUBBLE_TEST_FAIL_DRAW={v}"));
        }
    }
}

/// The backend asks, before each frame, whether to report it as failed.
fn fail_draw(window: &slint::Window) -> bool {
    if MAIN.get() != ptr(window) {
        return false;
    }
    let left = FAIL_LEFT.load(Ordering::Relaxed);
    if left < 0 {
        return true;
    }
    if left == 0 {
        return false;
    }
    FAIL_LEFT.store(left - 1, Ordering::Relaxed);
    true
}

/// Asked before a window's graphics are rebuilt: not while a menu is open on the main
/// window (the menu's own message loop would be cut off, and the flag for it left set,
/// which makes the hot key hook decline every key).
fn may_recreate(window: &slint::Window) -> bool {
    MAIN.get() != ptr(window)
        || !(window::MENU_OPEN.load(Ordering::Relaxed) || menu_mode_now(window::hwnd(window)))
}

/// Whether Windows says a menu is open on the window's thread (it knows at once, where
/// `MENU_OPEN` only changes when the menu loop's messages arrive).
#[cfg(windows)]
fn menu_mode_now(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GUI_INMENUMODE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE, GUITHREADINFO, GetGUIThreadInfo,
        GetWindowThreadProcessId,
    };
    // SAFETY: reads which thread owns the window and that thread's state; neither waits.
    unsafe {
        let thread = GetWindowThreadProcessId(hwnd as _, std::ptr::null_mut());
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        thread != 0
            && GetGUIThreadInfo(thread, &mut info) != 0
            && info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE) != 0
    }
}

#[cfg(not(windows))]
fn menu_mode_now(_hwnd: isize) -> bool {
    false
}

/// From the backend, in the middle of drawing or of the event loop's turn: the app is
/// not touched here, only a moment later.
fn on_trouble(window: &slint::Window, what: DrawTrouble) {
    let which = ptr(window);
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(app) = APP.with(|a| a.borrow().as_ref().and_then(Weak::upgrade)) else {
            return;
        };
        let _ = with(&app, move |a| a.display_trouble(which, what));
    });
}

impl App {
    pub(super) fn display_trouble(&mut self, which: usize, what: DrawTrouble) {
        let main = MAIN.get() == which;
        match what {
            DrawTrouble::Recreated if main => {
                log_info("main window rebuilt after a drawing failure");
                // The tool windows are owned by the main window, and went with the old
                // one: close them (their slots, the hot key slots, the blocked state).
                self.close_tools(None);
                if let Some(ui) = self.ui.upgrade() {
                    // A new window has a new handle, and none of the hooks the old one had.
                    window::on_session_end(
                        &ui,
                        self.core.saver_for_session_end(),
                        self.core.holder_for_session_end(),
                    );
                    window::keep_menus_out_of_the_way(&ui);
                    // A menu loop that was open ended with the old window.
                    window::MENU_OPEN.store(false, Ordering::Relaxed);
                    self.key_gate
                        .window
                        .store(window::hwnd(ui.window()), Ordering::Relaxed);
                    window::round_corners(ui.window());
                    window::set_icon(ui.window());
                    // Its title bar in Bubble's appearance again (the menu bar keeps its).
                    window::theme_title_bar_of(ui.window());
                    window::set_enabled(ui.window(), true);
                    ui.set_blocked(false);
                    // The hot key hook only acts while a Bubble window is in front.
                    window::focus(ui.window());
                    window::sync_pointer(&ui);
                }
                self.publish_tools();
            }
            DrawTrouble::Recreated => {
                log_info("tool window rebuilt after a drawing failure");
                // Owner, corners and icon again (the owner is the main window).
                if let Some(ui) = self.ui.upgrade() {
                    let is = |w: &slint::Window| ptr(w) == which;
                    if let Some(s) = self.setup.as_ref().filter(|s| is(s.win.window())) {
                        window::finish_fixed_tool(&s.win, &ui);
                    } else if let Some(s) = self.settings.as_ref().filter(|s| is(s.win.window())) {
                        window::finish_fixed_tool(&s.win, &ui);
                    } else if let Some(s) =
                        self.session_settings.as_ref().filter(|s| is(s.win.window()))
                    {
                        window::finish_fixed_tool(&s.win, &ui);
                    } else if let Some(l) =
                        self.playout_log.as_ref().filter(|l| is(l.win.window()))
                    {
                        window::finish_tool(&l.win, &ui);
                    } else if let Some(b) = self.speed_bars.iter().find(|b| is(b.win.window())) {
                        window::finish_fixed_tool(&b.win, &ui);
                    }
                }
                self.publish_tools();
            }
            DrawTrouble::GaveUp if main => {
                log_info("main window cannot draw; Bubble keeps running (audio, hot keys, MIDI)");
                self.core.hold_error(SHORT, FULL.into());
                // A window that was never created again has no handle: don't leave the
                // old, dead one with the hot key hook (0 when the window is not there).
                if let Some(ui) = self.ui.upgrade() {
                    self.key_gate
                        .window
                        .store(window::hwnd(ui.window()), Ordering::Relaxed);
                }
            }
            DrawTrouble::GaveUp => self.close_tool_that_cannot_draw(which),
            DrawTrouble::Recovered if main => {
                log_info("main window draws again");
                // The note is no longer true; drop it if it has not been shown yet.
                if let Some((short, full)) = self.core.prompts.held.as_mut()
                    && full.contains(FULL)
                {
                    // Only the display entry goes; other problems held with it stay.
                    let rest = full.replace(FULL, "");
                    let rest = rest.trim_matches('\n').replace("\n\n\n\n", "\n\n");
                    if rest.is_empty() {
                        self.core.prompts.held = None;
                    } else {
                        *short = short.lines().filter(|l| *l != SHORT).collect::<Vec<_>>().join("\n");
                        if short.is_empty() {
                            *short = "A problem was found (details when nothing is playing)".into();
                        }
                        *full = rest;
                    }
                }
            }
            DrawTrouble::Recovered => {}
        }
    }

    /// A tool window that can't draw is closed, and the main window turned back on.
    fn close_tool_that_cannot_draw(&mut self, which: usize) {
        if self.close_tools(Some(which)) {
            self.core.hold_error(
                "A window could not be drawn and was closed",
                "A window could not be drawn and was closed. The main window is available as usual."
                    .into(),
            );
        }
    }

    /// Closes the open tool window with this handle, or all of them (`None`), clears
    /// their slots and the hot keys' list, and turns the main window back on. Returns
    /// whether any was closed.
    fn close_tools(&mut self, which: Option<usize>) -> bool {
        let is = |w: &slint::Window| which.is_none_or(|x| ptr(w) == x);
        let mut closed = false;
        if self.setup.as_ref().is_some_and(|s| is(s.win.window())) {
            log_info("Cart Setup cannot draw; closing it");
            self.give_up_setup(self.setup_seq);
            closed = true;
        }
        if self.settings.as_ref().is_some_and(|s| is(s.win.window())) {
            if let Some(s) = &self.settings {
                let _ = s.win.hide();
            }
            self.close_tool(false);
            closed = true;
        }
        if self.session_settings.as_ref().is_some_and(|s| is(s.win.window())) {
            if let Some(s) = &self.session_settings {
                let _ = s.win.hide();
            }
            self.close_tool(true);
            closed = true;
        }
        if self.playout_log.as_ref().is_some_and(|l| is(l.win.window())) {
            if let Some(l) = self.playout_log.take() {
                let _ = l.win.hide();
            }
            closed = true;
        }
        while let Some(i) = self.speed_bars.iter().position(|b| is(b.win.window())) {
            let b = self.speed_bars.remove(i);
            let _ = b.win.hide();
            closed = true;
        }
        if !closed {
            return false;
        }
        log_info("closed a tool window that could not be drawn");
        if let Some(ui) = self.ui.upgrade() {
            window::set_enabled(ui.window(), true);
            window::focus(ui.window());
            ui.set_blocked(false);
            window::sync_pointer(&ui);
        }
        self.publish_tools();
        true
    }
}
