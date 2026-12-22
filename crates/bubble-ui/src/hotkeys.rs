//! Hot keys that never wait for the interface. On Windows a low-level keyboard hook,
//! on a thread of its own, sees each key before the window does. A key bound to a
//! trigger, pressed while any Bubble window is in front (the main window, Cart Setup,
//! a Speed Bar, the Playout Log, Settings or Session Settings) and the keyboard is not
//! wanted for anything else, goes from there to a trigger thread and on to the
//! controller, as MIDI does; the window never sees it. Everything else (typing, Learn,
//! menus, shortcuts, Edit mode's arrows, Cart Setup's own keys Space, I and O) reaches
//! the window as before. Escape is an ordinary key here: it triggers what it is bound to.
//!
//! The interface says what the keyboard is wanted for in a [`KeyGate`], updated on
//! every refresh; the hook only reads it, and passes the key on if it cannot.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64};
use std::sync::{Arc, Mutex};

use slint::winit_030::winit::keyboard::KeyCode;

/// What the interface wants the keyboard for, as of its last refresh.
#[derive(Default)]
pub struct KeyGate {
    /// The main window (its HWND; 0 before it exists).
    pub window: AtomicIsize,
    /// Keys may trigger: a session is shown and nothing has the keyboard (no typing,
    /// Learn, quick edit, rename, dialog or open menu).
    pub live: AtomicBool,
    /// Edit mode: the arrows and Return move the cart cursor and open quick edit.
    pub edit_mode: AtomicBool,
    /// Key names bound to something in the session ("F1", "Escape"…).
    pub bound: Published<Vec<String>>,
    /// Menu shortcuts without Ctrl or Alt: (Shift, key).
    pub shortcuts: Published<Vec<(bool, KeyCode)>>,
    /// Keys may trigger with one of the other windows in front: a session is shown and
    /// nothing else has the keyboard (no Learn, dialog or rename). Quick edit does not
    /// count here: it belongs to the main window, and it is still closing for a moment
    /// after Cart Setup opens from it, which is just when a key must not be lost.
    pub tools_live: AtomicBool,
    /// Bubble's other open windows (Cart Setup, Speed Bars, the Playout Log, Settings,
    /// Session Settings), in fixed slots so the hook reads them without a lock.
    pub tools: [ToolWindow; TOOL_SLOTS],
}

/// Room for every tool window Bubble can have open at once (four Speed Bars and four
/// others), with some to spare.
pub const TOOL_SLOTS: usize = 12;

/// A field in this window has the keyboard: typed letters are text, not hot keys.
pub const TYPING: u8 = 1;
/// The window is Cart Setup, whose own keys (Space, I, O…) stay with it.
pub const CART_SETUP: u8 = 2;

/// One of Bubble's tool windows, for the hook: its HWND and flags in one atomic word
/// (HWND in the high 32 bits, which is all Windows uses of a handle; flags in the low
/// 8), so a slot is always read and written whole and one window's HWND can never be
/// seen with another's flags. 0 is an empty slot.
#[derive(Default)]
pub struct ToolWindow(AtomicU64);

impl ToolWindow {
    fn pack(hwnd: isize, flags: u8) -> u64 {
        match hwnd as u32 {
            0 => 0,
            h => (u64::from(h) << 32) | u64::from(flags),
        }
    }
}

pub use crate::published::Published;

/// This run's count of bound key presses the hook took, and of those a window had to
/// play itself instead (the hook left them to it): logged when Bubble quits, to see how
/// often the hook misses (B-033).
#[cfg_attr(not(windows), allow(dead_code))]
pub static HOOK_PRESSES: AtomicU64 = AtomicU64::new(0);
#[cfg_attr(not(windows), allow(dead_code))]
pub static WINDOW_PRESSES: AtomicU64 = AtomicU64::new(0);

/// Cart Setup's own keys, which it acts on itself and never passes to the hot keys
/// (the same list for the hook and for `setup_hotkey`, so they always agree).
pub fn setup_own_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Space
            | KeyCode::KeyI
            | KeyCode::KeyO
            | KeyCode::KeyP
            | KeyCode::ArrowLeft
            | KeyCode::ArrowRight
            | KeyCode::Enter
            | KeyCode::NumpadEnter
    )
}

impl KeyGate {
    /// Sets the open tool windows: (HWND, flags), the rest of the slots emptied. Each
    /// slot is one atomic word, so the hook never pairs one window's HWND with another's
    /// flags, even if a window leaves a slot and comes back.
    pub fn set_tools(&self, list: &[(isize, u8)]) {
        for (i, slot) in self.tools.iter().enumerate() {
            let (hwnd, flags) = list.get(i).copied().unwrap_or((0, 0));
            let new = ToolWindow::pack(hwnd, flags);
            if slot.0.load(SeqCst) != new {
                slot.0.store(new, SeqCst);
            }
        }
    }

    /// Adds one tool window to the first empty slot (Cart Setup, the moment it exists,
    /// before the app has taken it in and published the full list).
    pub fn add_tool(&self, hwnd: isize, flags: u8) {
        if hwnd as u32 == 0 || self.tool_flags(hwnd).is_some() {
            return;
        }
        let new = ToolWindow::pack(hwnd, flags);
        for slot in &self.tools {
            if slot.0.compare_exchange(0, new, SeqCst, SeqCst).is_ok() {
                return;
            }
        }
    }

    /// The flags of the tool window with this HWND, if it is one of Bubble's.
    pub fn tool_flags(&self, hwnd: isize) -> Option<u8> {
        let h = hwnd as u32;
        if h == 0 {
            return None;
        }
        self.tools.iter().find_map(|s| {
            let v = s.0.load(SeqCst);
            ((v >> 32) as u32 == h).then_some(v as u8)
        })
    }

    /// Sets the bound keys, if they changed.
    pub fn set_bound(&self, mut names: Vec<String>) {
        names.sort();
        names.dedup();
        if let Ok(mut b) = self.bound.lock()
            && *b != names
        {
            *b = names;
        }
    }
}

/// Starts the hook and trigger threads (Windows; elsewhere keys go through the window).
pub fn start(
    gate: Arc<KeyGate>,
    ctrl: Arc<Mutex<bubble_control::Controller>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
) {
    #[cfg(windows)]
    imp::start(gate, ctrl, repaint);
    #[cfg(not(windows))]
    let _ = (gate, ctrl, repaint);
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::mpsc::{Sender, channel};
    use std::sync::TryLockError;

    use bubble_control::{Controller, InputEvent};
    use slint::winit_030::winit::keyboard::PhysicalKey;
    use slint::winit_030::winit::platform::scancode::PhysicalKeyExtScancode;
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GUI_INMENUMODE, GUI_POPUPMENUMODE,
        GUI_SYSTEMMENUMODE, GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetMessageW,
        GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG,
        SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL,
    };

    struct Hook {
        gate: Arc<KeyGate>,
        send: Mutex<Sender<InputEvent>>,
        /// Keys whose press the hook took: their release is taken too.
        down: Mutex<HashSet<KeyCode>>,
        /// Keys whose press the hook left to the window, and when it last saw them: their
        /// auto-repeats and release stay with the window too, so a key the window
        /// already played is never taken as a fresh press by the hook mid-hold.
        passed: Mutex<HashMap<KeyCode, Instant>>,
        /// So a dead trigger thread is logged once, not on every key.
        send_failed_logged: std::sync::atomic::AtomicBool,
        /// So a panic in the hook is logged once, not on every key.
        take_panic_logged: std::sync::atomic::AtomicBool,
    }

    impl Hook {
        /// True the first time a send fails, and never again: the caller logs then.
        fn first_send_failure(&self) -> bool {
            !self.send_failed_logged.swap(true, Relaxed)
        }
    }

    static HOOK: OnceLock<Hook> = OnceLock::new();

    pub fn start(
        gate: Arc<KeyGate>,
        ctrl: Arc<Mutex<Controller>>,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) {
        let (tx, rx) = channel::<InputEvent>();
        if HOOK
            .set(Hook {
                gate,
                send: Mutex::new(tx),
                down: Mutex::new(HashSet::new()),
                passed: Mutex::new(HashMap::new()),
                send_failed_logged: std::sync::atomic::AtomicBool::new(false),
                take_panic_logged: std::sync::atomic::AtomicBool::new(false),
            })
            .is_err()
        {
            return;
        }
        let triggers = std::thread::Builder::new()
            .name("bubble-hotkeys".into())
            .spawn(move || {
                // SAFETY: raises this thread's own priority.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
                let probe = std::env::var_os("BUBBLE_PROBE").is_some();
                trigger_loop(rx, |ev| {
                    // As for MIDI: a panic elsewhere must not silence the keys for good.
                    let mut c = bubble_core::app::timed(&ctrl);
                    let used = c.handle_input(ev);
                    drop(c);
                    if probe {
                        bubble_core::log::info(&format!(
                            "probe: hot key thread: {ev:?}, used {used}"
                        ));
                    }
                    repaint();
                });
            });
        if let Err(e) = triggers {
            bubble_core::log::info(&format!("hot keys go through the window: {e}"));
            return;
        }
        let hook = std::thread::Builder::new()
            .name("bubble-key-hook".into())
            .spawn(|| {
                // SAFETY: raises this thread's own priority; Windows drops a hook
                // that answers too slowly.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
                // SAFETY: a hook procedure valid for the whole run, in this module.
                let h = unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(proc),
                        GetModuleHandleW(std::ptr::null()),
                        0,
                    )
                };
                if h.is_null() {
                    bubble_core::log::info("no keyboard hook: hot keys go through the window");
                    return;
                }
                bubble_core::log::info("hot keys: on their own thread");
                // The hook is called through this thread's messages.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: this thread's own message loop.
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            });
        if let Err(e) = hook {
            bubble_core::log::info(&format!("hot keys go through the window: {e}"));
        }
    }

    /// The trigger thread's loop: each key is handled on its own under catch_unwind, so
    /// that if one panics this thread lives on, or the hook would go on taking bound keys
    /// that nothing handles for the rest of the show. Returns, once the sender is gone,
    /// how many keys panicked. (The hook has already answered by then, so a key whose
    /// handling panics is not given back to the window.)
    fn trigger_loop(rx: std::sync::mpsc::Receiver<InputEvent>, mut handle: impl FnMut(&InputEvent)) -> u32 {
        let mut panics = 0u32;
        for ev in rx {
            let handled =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&ev)));
            if handled.is_err() {
                panics += 1;
                // Once is enough; a panic per key press would flood the log.
                if panics == 1 {
                    bubble_core::log::info(&format!(
                        "hot key thread: a key panicked, carrying on: {ev:?}"
                    ));
                }
            }
        }
        panics
    }

    /// What `take` asks of Windows; a stand-in in the tests.
    trait Os {
        /// The window in front (0 for none).
        fn foreground(&self) -> isize;
        /// Whether a menu has the keyboard.
        fn menu_open(&self, fg: isize) -> bool;
        /// Whether a key (a VK_ code) is down.
        fn held(&self, vk: u16) -> bool;
        /// Whether the window belongs to this process. A closed tool window's handle stays
        /// in its slot until the next publish, and Windows may give it to another program
        /// meanwhile: such a window is not Bubble's.
        fn ours(&self, hwnd: isize) -> bool;
    }

    struct Windows;

    impl Os for Windows {
        fn foreground(&self) -> isize {
            // SAFETY: reads which window is in front.
            unsafe { GetForegroundWindow() as isize }
        }
        fn menu_open(&self, fg: isize) -> bool {
            crate::window::MENU_OPEN.load(Relaxed) || in_menu(fg)
        }
        fn held(&self, vk: u16) -> bool {
            held(vk)
        }
        fn ours(&self, hwnd: isize) -> bool {
            // SAFETY: reads which process owns the window; it neither locks nor waits on
            // the window's thread. A window that no longer exists gives 0 (not ours).
            unsafe {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd as _, &mut pid) != 0
                    && pid == windows_sys::Win32::System::Threading::GetCurrentProcessId()
            }
        }
    }

    fn held(vk: u16) -> bool {
        // SAFETY: reads the key's state.
        (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
    }

    /// Whether a menu (a menu bar's, a context menu or the window menu) is open on the
    /// window's thread: it has the keyboard then. Asked of Windows, which knows at once,
    /// so it covers every Bubble window; `MENU_OPEN` only hears about the main window's.
    fn in_menu(hwnd: isize) -> bool {
        // SAFETY: reads which thread owns the window, and that thread's state; neither
        // waits on the thread.
        unsafe {
            let thread = GetWindowThreadProcessId(hwnd as _, std::ptr::null_mut());
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            thread != 0
                && GetGUIThreadInfo(thread, &mut info) != 0
                && info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE) != 0
        }
    }

    /// Which Bubble window is in front, if one is.
    enum Front {
        Main,
        /// A tool window, with its flags (`TYPING`, `CART_SETUP`).
        Tool(u8),
    }

    /// Whether the main or tool window in front keeps this key for itself.
    fn keep(gate: &KeyGate, front: &Front, code: KeyCode) -> bool {
        match front {
            // The main window: Edit mode's arrows and Return move the cart cursor and
            // open quick edit.
            Front::Main => {
                !gate.live.load(Relaxed)
                    || (gate.edit_mode.load(Relaxed)
                        && matches!(
                            code,
                            KeyCode::ArrowLeft
                                | KeyCode::ArrowRight
                                | KeyCode::ArrowUp
                                | KeyCode::ArrowDown
                                | KeyCode::Enter
                                | KeyCode::NumpadEnter
                        ))
            }
            // A tool window keeps what is typed in its fields (Escape included: it only
            // ends the edit) and, for Cart Setup, its own keys. Escape is otherwise an
            // ordinary key, like any other bound one. Cart Setup still plays a bound key
            // that reaches it, through `setup_hotkey`.
            Front::Tool(flags) => {
                !gate.tools_live.load(Relaxed)
                    || flags & TYPING != 0
                    || (flags & CART_SETUP != 0 && setup_own_key(code))
            }
        }
    }

    /// Whether the hook takes this key: true sends it to the trigger thread and keeps
    /// it from the window.
    fn take(h: &Hook, code: KeyCode, up: bool) -> bool {
        guarded_take(&Windows, h, code, up)
    }

    /// `take_with`, with a panic caught: one must never unwind out of the hook procedure
    /// (an `extern "system"` function), which would abort Bubble. The key then falls
    /// through to the window; a press the hook had already taken keeps its entry, so its
    /// release is still delivered (a poisoned `down` is read past, see `take_with`).
    fn guarded_take(os: &impl Os, h: &Hook, code: KeyCode, up: bool) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| take_with(os, h, code, up)))
            .unwrap_or_else(|_| {
                if !h.take_panic_logged.swap(true, Relaxed) {
                    bubble_core::log::info(&format!(
                        "hot key hook: a key panicked, passing it on: {code:?}"
                    ));
                }
                false
            })
    }

    /// Longer than any auto-repeat gap (Windows: at most 1 s before the first repeat):
    /// a key left to the window and not seen for this long is pressed afresh (its
    /// release went missing, as Windows may skip a hook that is slow to answer).
    const PASSED_STALE: Duration = Duration::from_millis(1500);

    fn take_with(os: &impl Os, h: &Hook, code: KeyCode, up: bool) -> bool {
        take_at(os, h, code, up, Instant::now())
    }

    /// `take_with` at a given moment (so tests can step past `PASSED_STALE`).
    fn take_at(os: &impl Os, h: &Hook, code: KeyCode, up: bool, now: Instant) -> bool {
        // A key whose press went to the window keeps going there until it is released:
        // otherwise, with the gate changed mid-hold (a field left, a dialog closed), its
        // next auto-repeat would be taken here as a new press and play the cart again.
        let mut passed = match h.passed.try_lock() {
            Ok(p) => p,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return take_key(os, h, code, up),
        };
        // A key whose press the hook took is never the window's: its release must reach
        // the triggers whatever is in front by then.
        let ours = match h.down.try_lock() {
            Ok(d) => d.contains(&code),
            Err(TryLockError::Poisoned(p)) => p.into_inner().contains(&code),
            Err(TryLockError::WouldBlock) => true,
        };
        if up {
            if passed.remove(&code).is_some() && !ours {
                return false;
            }
            return take_key(os, h, code, up);
        }
        if !ours && let Some(seen) = passed.get_mut(&code) {
            if now.duration_since(*seen) < PASSED_STALE {
                *seen = now;
                return false;
            }
            passed.remove(&code);
        }
        let taken = take_key(os, h, code, up);
        if !taken && !ours {
            passed.insert(code, now);
        }
        taken
    }

    fn take_key(os: &impl Os, h: &Hook, code: KeyCode, up: bool) -> bool {
        let gate = &h.gate;
        // A poisoned lock (a panic while it was held) must not strand a held key: carry on
        // with what it holds. Only a lock held right now is a reason not to wait.
        let mut down = match h.down.try_lock() {
            Ok(d) => d,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        // Whether the key reached the trigger thread. If not (its receiver is gone), the
        // hook must not swallow the key: it goes on to the window instead.
        let send = |pressed: bool, repeat: bool, shift: bool| -> bool {
            let Some(name) = crate::keys::code_name(code) else {
                return true;
            };
            let modifiers = if shift {
                vec!["Shift".to_string()]
            } else {
                Vec::new()
            };
            let tx = h.send.lock().unwrap_or_else(|p| p.into_inner());
            let sent = tx
                .send(InputEvent::Key {
                    code: name,
                    modifiers,
                    pressed,
                    repeat,
                })
                .is_ok();
            if !sent && h.first_send_failure() {
                bubble_core::log::info("hot keys: trigger thread is gone, keys go through the window");
            }
            sent
        };
        let fg = os.foreground();
        let main = gate.window.load(Relaxed);
        let front = if fg != 0 && fg == main {
            Some(Front::Main)
        } else {
            gate.tool_flags(fg)
                .filter(|_| os.ours(fg))
                .map(Front::Tool)
        };
        if up {
            // A press the hook took: its release goes the same way, even if Bubble is
            // no longer in front (a held cart must let go). It is kept from the window
            // too, so Cart Setup never sees a release whose press it did not.
            if down.remove(&code) {
                let sent = send(false, false, false);
                return front.is_some() && sent;
            }
            return false;
        }
        let Some(front) = front else {
            return false;
        };
        // A menu has the keyboard while it is open (Esc closes it).
        if os.menu_open(fg) {
            return false;
        }
        if os.held(VK_CONTROL) || os.held(VK_MENU) || os.held(VK_LWIN) || os.held(VK_RWIN) {
            return false;
        }
        if keep(gate, &front, code) {
            return false;
        }
        let shift = os.held(VK_SHIFT);
        let Some(name) = crate::keys::code_name(code) else {
            return false;
        };
        // Snapshots, complete whenever read: a refresh in progress never hides a binding.
        let bound = gate.bound.load().is_some_and(|b| b.contains(&name));
        let shortcut = gate
            .shortcuts
            .load()
            .is_none_or(|s| s.contains(&(shift, code)));
        if !bound || shortcut {
            return false;
        }
        let repeat = !down.insert(code);
        if !send(true, repeat, shift) {
            // Not delivered: forget the press so its release is not taken either.
            down.remove(&code);
            return false;
        }
        if !repeat {
            super::HOOK_PRESSES.fetch_add(1, Relaxed);
        }
        true
    }

    unsafe extern "system" fn proc(n: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if n == HC_ACTION as i32
            && let Some(h) = HOOK.get()
        {
            // SAFETY: for HC_ACTION, lparam points at the key's KBDLLHOOKSTRUCT.
            let k = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let scan = if k.flags & LLKHF_EXTENDED != 0 {
                0xE000 | k.scanCode
            } else {
                k.scanCode
            };
            if let PhysicalKey::Code(code) = PhysicalKey::from_scancode(scan)
                && take(h, code, k.flags & LLKHF_UP != 0)
            {
                return 1;
            }
        }
        // SAFETY: passes the key on to the next hook, as a hook must.
        unsafe { CallNextHookEx(std::ptr::null_mut(), n, wparam, lparam) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
        use std::sync::mpsc::Receiver;
        use std::time::Duration;

        const MAIN: isize = 100;
        const TOOL: isize = 200;
        const SETUP: isize = 300;
        const TYPER: isize = 400;
        const SETUP_TYPING: isize = 500;
        /// Some other program's window.
        const OTHER: isize = 999;

        /// A stand-in for Windows: which window is in front, whether a menu is open and
        /// which keys are down.
        #[derive(Default)]
        struct Fake {
            fg: AtomicIsize,
            menu: AtomicBool,
            keys: Mutex<Vec<u16>>,
            /// `held` panics, as if something in the hook had.
            boom: AtomicBool,
            /// Windows that now belong to another process (a handle Windows reused).
            foreign: Mutex<Vec<isize>>,
        }

        impl Os for Fake {
            fn foreground(&self) -> isize {
                self.fg.load(Ordering::SeqCst)
            }
            fn menu_open(&self, _fg: isize) -> bool {
                self.menu.load(Ordering::SeqCst)
            }
            fn held(&self, vk: u16) -> bool {
                if self.boom.load(Ordering::SeqCst) {
                    panic!("the hook panicked (on purpose, in a test)");
                }
                self.keys.lock().unwrap().contains(&vk)
            }
            fn ours(&self, hwnd: isize) -> bool {
                !self.foreign.lock().unwrap().contains(&hwnd)
            }
        }

        impl Fake {
            fn front(&self, hwnd: isize) {
                self.fg.store(hwnd, Ordering::SeqCst);
            }
            fn hold(&self, vk: u16) {
                self.keys.lock().unwrap().push(vk);
            }
            fn let_go(&self, vk: u16) {
                self.keys.lock().unwrap().retain(|k| *k != vk);
            }
        }

        fn names(list: &[&str]) -> Vec<String> {
            list.iter().map(|s| s.to_string()).collect()
        }

        fn key(code: &str, pressed: bool, repeat: bool) -> InputEvent {
            InputEvent::Key { code: code.into(), modifiers: Vec::new(), pressed, repeat }
        }

        /// The hook, its gate, a fake Windows and the receiving end of the trigger channel.
        struct Rig {
            gate: Arc<KeyGate>,
            os: Fake,
            hook: Hook,
            rx: Option<Receiver<InputEvent>>,
        }

        fn hook_for(gate: &Arc<KeyGate>) -> (Hook, Receiver<InputEvent>) {
            let (tx, rx) = channel();
            let hook = Hook {
                gate: gate.clone(),
                send: Mutex::new(tx),
                down: Mutex::new(HashSet::new()),
                passed: Mutex::new(HashMap::new()),
                send_failed_logged: AtomicBool::new(false),
                take_panic_logged: AtomicBool::new(false),
            };
            (hook, rx)
        }

        impl Rig {
            /// The main window in front, a live session, Cart Setup, a Speed Bar-like plain
            /// tool window and two typing ones open, and these keys bound.
            fn new() -> Rig {
                let gate = Arc::new(KeyGate::default());
                gate.window.store(MAIN, SeqCst);
                gate.live.store(true, SeqCst);
                gate.tools_live.store(true, SeqCst);
                gate.set_bound(names(&[
                    "KeyA", "F1", "Space", "KeyI", "KeyO", "KeyP", "Left", "Right", "Up",
                    "Down", "Enter", "Escape",
                ]));
                gate.set_tools(&[
                    (TOOL, 0),
                    (SETUP, CART_SETUP),
                    (TYPER, TYPING),
                    (SETUP_TYPING, CART_SETUP | TYPING),
                ]);
                let (hook, rx) = hook_for(&gate);
                let os = Fake::default();
                os.front(MAIN);
                Rig { gate, os, hook, rx: Some(rx) }
            }
            fn press(&self, c: KeyCode) -> bool {
                take_with(&self.os, &self.hook, c, false)
            }
            fn release(&self, c: KeyCode) -> bool {
                take_with(&self.os, &self.hook, c, true)
            }
            fn events(&self) -> Vec<InputEvent> {
                self.rx.as_ref().map(|r| r.try_iter().collect()).unwrap_or_default()
            }
            fn down(&self) -> usize {
                self.hook.down.lock().unwrap().len()
            }
        }

        /// `BUBBLE_REPEAT=N` (default 1) runs each concurrency test below N times in a row,
        /// to soak them on a PC: `$env:BUBBLE_REPEAT = 200; cargo test -p bubble-ui`.
        fn repeat(once: fn()) {
            let n = std::env::var("BUBBLE_REPEAT")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(1);
            for i in 1..=n {
                if n > 1 {
                    eprintln!("BUBBLE_REPEAT: run {i} of {n}");
                }
                once();
            }
        }

        /// Runs `f` on a thread and fails, rather than hangs, if it has not finished.
        fn within(secs: u64, f: impl FnOnce() + Send + 'static) {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                f();
                let _ = tx.send(());
            });
            rx.recv_timeout(Duration::from_secs(secs))
                .expect("did not finish: a deadlock, or a panic on the thread");
        }

        // 1. The keep/route decision.

        #[test]
        fn main_window_routes_a_bound_key() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false)]);
        }

        #[test]
        fn main_window_escape_is_routed_when_bound() {
            // Escape is an ordinary key: nothing special in any window.
            let r = Rig::new();
            assert!(r.press(KeyCode::Escape));
            assert_eq!(r.events(), vec![key("Escape", true, false)]);
        }

        #[test]
        fn an_unbound_escape_is_left_to_the_window_everywhere() {
            let r = Rig::new();
            r.gate.set_bound(names(&["KeyA"]));
            for fg in [MAIN, TOOL, SETUP, TYPER, SETUP_TYPING] {
                r.os.front(fg);
                assert!(!r.press(KeyCode::Escape), "window {fg}");
            }
            assert!(r.events().is_empty());
        }

        #[test]
        fn main_window_not_live_keeps_every_key() {
            let r = Rig::new();
            r.gate.live.store(false, SeqCst);
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.press(KeyCode::F1));
            assert!(r.events().is_empty());
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn main_window_edit_mode_keeps_arrows_and_return_only() {
            let r = Rig::new();
            r.gate.edit_mode.store(true, SeqCst);
            for c in [
                KeyCode::ArrowLeft,
                KeyCode::ArrowRight,
                KeyCode::ArrowUp,
                KeyCode::ArrowDown,
                KeyCode::Enter,
                KeyCode::NumpadEnter,
            ] {
                assert!(!r.press(c), "{c:?} must stay with the window in Edit mode");
                assert!(!r.release(c));
            }
            assert!(r.events().is_empty());
            assert!(r.press(KeyCode::KeyA), "letters still trigger in Edit mode");
            r.gate.edit_mode.store(false, SeqCst);
            assert!(r.press(KeyCode::ArrowLeft), "outside Edit mode an arrow can be bound");
        }

        #[test]
        fn unbound_keys_pass_through() {
            let r = Rig::new();
            assert!(!r.press(KeyCode::KeyZ));
            assert!(!r.press(KeyCode::F2));
            assert!(r.events().is_empty());
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn nothing_in_front_or_a_foreign_window_passes_through() {
            let r = Rig::new();
            for fg in [0, OTHER] {
                r.os.front(fg);
                assert!(!r.press(KeyCode::KeyA));
            }
            // The main window not yet created (HWND 0) and nothing in front is not a match.
            r.gate.window.store(0, SeqCst);
            r.os.front(0);
            assert!(!r.press(KeyCode::KeyA));
            assert!(r.events().is_empty());
        }

        #[test]
        fn a_slot_whose_window_now_belongs_to_another_process_is_not_bubble() {
            let r = Rig::new();
            r.os.front(TOOL);
            assert!(r.press(KeyCode::KeyA), "while it is Bubble's, the key is routed");
            assert!(r.release(KeyCode::KeyA));
            let sent = r.events().len();
            // The tool window closed and Windows gave its handle to another program.
            r.os.foreign.lock().unwrap().push(TOOL);
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyA));
            assert!(!r.press(KeyCode::F1));
            assert!(r.events().is_empty() && sent == 2);
            assert_eq!(r.down(), 0);
            // The other tool windows are still Bubble's.
            r.os.front(SETUP);
            assert!(r.press(KeyCode::KeyA));
        }

        #[test]
        fn an_open_menu_keeps_the_keyboard() {
            let r = Rig::new();
            r.os.menu.store(true, SeqCst);
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyA));
            r.os.front(TOOL);
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyA));
            assert!(r.events().is_empty());
            r.os.menu.store(false, SeqCst);
            assert!(r.press(KeyCode::KeyA));
        }

        #[test]
        fn ctrl_alt_and_windows_keys_pass_through() {
            for vk in [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN] {
                let r = Rig::new();
                r.os.hold(vk);
                assert!(!r.press(KeyCode::KeyA), "vk {vk:#x} held");
                assert!(!r.release(KeyCode::KeyA));
                assert!(r.events().is_empty());
                r.os.let_go(vk);
                assert!(r.press(KeyCode::KeyA));
            }
        }

        #[test]
        fn menu_shortcuts_pass_through_and_shift_is_sent_as_a_modifier() {
            let r = Rig::new();
            r.gate.shortcuts.lock().unwrap().push((false, KeyCode::F1));
            r.gate.shortcuts.lock().unwrap().push((true, KeyCode::KeyA));
            assert!(!r.press(KeyCode::F1), "plain F1 is a menu shortcut");
            assert!(!r.release(KeyCode::F1));
            // Shift+F1 is not that shortcut: it triggers, with Shift.
            r.os.hold(VK_SHIFT);
            assert!(r.press(KeyCode::F1));
            assert_eq!(
                r.events(),
                vec![InputEvent::Key {
                    code: "F1".into(),
                    modifiers: vec!["Shift".into()],
                    pressed: true,
                    repeat: false
                }]
            );
            // Shift+A is a shortcut.
            assert!(!r.press(KeyCode::KeyA));
            assert!(r.events().is_empty());
        }

        #[test]
        fn tool_window_routes_bound_keys_and_passes_unbound_ones() {
            let r = Rig::new();
            r.os.front(TOOL);
            assert!(r.press(KeyCode::KeyA));
            assert!(r.press(KeyCode::Space), "a plain tool window has no own keys");
            assert!(!r.press(KeyCode::KeyZ));
            assert_eq!(
                r.events(),
                vec![key("KeyA", true, false), key("Space", true, false)]
            );
        }

        #[test]
        fn tool_window_typing_keeps_every_key() {
            let r = Rig::new();
            for fg in [TYPER, SETUP_TYPING] {
                r.os.front(fg);
                assert!(!r.press(KeyCode::KeyA));
                assert!(!r.press(KeyCode::F1));
            }
            assert!(r.events().is_empty());
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn tool_window_not_live_keeps_every_key() {
            let r = Rig::new();
            r.gate.tools_live.store(false, SeqCst);
            for fg in [TOOL, SETUP] {
                r.os.front(fg);
                assert!(!r.press(KeyCode::KeyA));
                assert!(!r.release(KeyCode::KeyA));
            }
            assert!(r.events().is_empty());
            // The main window is not governed by tools_live.
            r.os.front(MAIN);
            assert!(r.press(KeyCode::KeyA));
        }

        #[test]
        fn a_bound_escape_triggers_from_tool_windows_but_is_kept_while_typing() {
            let r = Rig::new();
            // Main and tool windows that are not typing (Cart Setup too: Escape is not
            // one of its own keys): the key goes to the trigger thread.
            for fg in [MAIN, TOOL, SETUP] {
                r.os.front(fg);
                assert!(r.press(KeyCode::Escape), "window {fg}");
                assert!(r.release(KeyCode::Escape), "window {fg}");
            }
            assert_eq!(r.events().len(), 6);
            // A field has the keyboard: Escape stays with it.
            for fg in [TYPER, SETUP_TYPING] {
                r.os.front(fg);
                assert!(!r.press(KeyCode::Escape), "window {fg}");
            }
            assert!(r.events().is_empty());
        }

        #[test]
        fn cart_setup_keeps_its_own_keys_and_routes_the_rest() {
            let r = Rig::new();
            r.os.front(SETUP);
            for c in [
                KeyCode::Space,
                KeyCode::KeyI,
                KeyCode::KeyO,
                KeyCode::KeyP,
                KeyCode::ArrowLeft,
                KeyCode::ArrowRight,
                KeyCode::Enter,
                KeyCode::NumpadEnter,
            ] {
                assert!(!r.press(c), "{c:?} is Cart Setup's own");
            }
            assert!(r.events().is_empty());
            // Not on the list: Up, Down, F1, A, Escape trigger from Cart Setup.
            for c in [
                KeyCode::ArrowUp,
                KeyCode::ArrowDown,
                KeyCode::F1,
                KeyCode::KeyA,
                KeyCode::Escape,
            ] {
                assert!(r.press(c), "{c:?} should reach the carts");
            }
            assert_eq!(r.events().len(), 5);
        }

        #[test]
        fn keep_is_a_pure_function_of_the_gate_front_and_key() {
            let g = KeyGate::default();
            g.live.store(true, SeqCst);
            g.tools_live.store(true, SeqCst);
            assert!(!keep(&g, &Front::Main, KeyCode::KeyA));
            assert!(!keep(&g, &Front::Tool(0), KeyCode::KeyA));
            assert!(keep(&g, &Front::Tool(TYPING), KeyCode::KeyA));
            assert!(keep(&g, &Front::Tool(CART_SETUP | TYPING), KeyCode::KeyA));
            assert!(!keep(&g, &Front::Tool(0), KeyCode::Escape));
            assert!(!keep(&g, &Front::Tool(CART_SETUP), KeyCode::Escape));
            assert!(keep(&g, &Front::Tool(TYPING), KeyCode::Escape));
            assert!(keep(&g, &Front::Tool(CART_SETUP | TYPING), KeyCode::Escape));
            assert!(keep(&g, &Front::Tool(CART_SETUP), KeyCode::Space));
            assert!(!keep(&g, &Front::Tool(0), KeyCode::Space));
            g.tools_live.store(false, SeqCst);
            assert!(keep(&g, &Front::Tool(0), KeyCode::KeyA));
            assert!(!keep(&g, &Front::Main, KeyCode::KeyA));
            g.live.store(false, SeqCst);
            assert!(keep(&g, &Front::Main, KeyCode::KeyA));
        }

        // 2. A press the hook took always gets its release.

        #[test]
        fn release_follows_when_another_program_comes_to_the_front() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            r.os.front(OTHER);
            // Delivered to the triggers (the cart lets go), but not kept from the other
            // program, which never saw the press.
            assert!(!r.release(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false), key("KeyA", false, false)]);
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn release_follows_when_focus_moves_to_another_bubble_window() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            r.os.front(SETUP);
            assert!(r.release(KeyCode::KeyA), "kept from Cart Setup, which saw no press");
            assert_eq!(r.events(), vec![key("KeyA", true, false), key("KeyA", false, false)]);
        }

        #[test]
        fn release_ignores_what_changed_since_the_press() {
            #[allow(clippy::type_complexity)]
            let state: [(&str, fn(&Rig)); 5] = [
                ("not live", |r| r.gate.live.store(false, SeqCst)),
                ("tools not live", |r| r.gate.tools_live.store(false, SeqCst)),
                ("menu open", |r| r.os.menu.store(true, SeqCst)),
                ("ctrl held", |r| r.os.hold(VK_CONTROL)),
                ("key no longer bound", |r| r.gate.set_bound(Vec::new())),
            ];
            for (what, change) in state {
                let r = Rig::new();
                assert!(r.press(KeyCode::KeyA));
                change(&r);
                assert!(r.release(KeyCode::KeyA), "{what}");
                assert_eq!(
                    r.events(),
                    vec![key("KeyA", true, false), key("KeyA", false, false)],
                    "{what}"
                );
                assert_eq!(r.down(), 0, "{what}");
            }
        }

        #[test]
        fn release_goes_to_the_triggers_when_the_window_starts_typing() {
            let r = Rig::new();
            r.os.front(TOOL);
            assert!(r.press(KeyCode::KeyA));
            // The tool window gains a field with the keyboard while the key is down.
            r.gate.set_tools(&[(TOOL, TYPING)]);
            assert!(r.release(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false), key("KeyA", false, false)]);
        }

        #[test]
        fn release_of_a_key_the_hook_did_not_take_is_left_alone() {
            let r = Rig::new();
            // Pressed while a menu was open: the window has it, and gets the release.
            r.os.menu.store(true, SeqCst);
            assert!(!r.press(KeyCode::KeyA));
            r.os.menu.store(false, SeqCst);
            assert!(!r.release(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyZ));
            assert!(r.events().is_empty());
        }

        #[test]
        fn auto_repeat_is_sent_once_as_a_press_and_after_that_flagged_as_repeat() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            assert!(r.press(KeyCode::KeyA));
            assert!(r.press(KeyCode::KeyA));
            assert_eq!(
                r.events(),
                vec![key("KeyA", true, false), key("KeyA", true, true), key("KeyA", true, true)]
            );
            assert!(r.release(KeyCode::KeyA));
            // A stray second release is not sent again.
            assert!(!r.release(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", false, false)]);
            // A new press after the release is a fresh press, not a repeat.
            assert!(r.press(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false)]);
        }

        #[test]
        fn a_window_switch_while_held_neither_retriggers_nor_loses_the_release() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            // Focus moves to a typing window: the auto-repeat goes to the window, as text.
            r.os.front(TYPER);
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.press(KeyCode::KeyA));
            // And back to a window that routes: the repeat is a repeat, not a new press.
            r.os.front(MAIN);
            assert!(r.press(KeyCode::KeyA));
            assert!(r.release(KeyCode::KeyA));
            let ev = r.events();
            let fresh = ev
                .iter()
                .filter(|e| matches!(e, InputEvent::Key { pressed: true, repeat: false, .. }))
                .count();
            assert_eq!(fresh, 1, "one trigger only: {ev:?}");
            assert_eq!(
                ev.last(),
                Some(&key("KeyA", false, false)),
                "the hold ends: {ev:?}"
            );
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn two_keys_held_are_released_independently() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            assert!(r.press(KeyCode::F1));
            assert_eq!(r.down(), 2);
            r.os.front(OTHER);
            assert!(!r.release(KeyCode::F1));
            assert_eq!(r.down(), 1);
            assert!(!r.release(KeyCode::KeyA));
            assert_eq!(r.down(), 0);
            assert_eq!(r.events().iter().filter(|e| matches!(e, InputEvent::Key { pressed: false, .. })).count(), 2);
        }

        #[test]
        fn a_press_left_to_the_window_keeps_its_repeats_and_release_there() {
            // Pressed while a field had the keyboard: the window has it. The field is
            // left mid-hold; the repeats must not become a fresh trigger here.
            let r = Rig::new();
            r.os.front(TYPER);
            assert!(!r.press(KeyCode::KeyA));
            r.os.front(TOOL);
            assert!(!r.press(KeyCode::KeyA), "a repeat of the window's press");
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyA));
            assert!(r.events().is_empty());
            // Released: the next press is a fresh one, and routed.
            assert!(r.press(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false)]);
        }

        #[test]
        fn a_held_key_the_hook_took_still_releases_after_passing_a_typing_window() {
            // The hook took the press; its repeats over a typing window go to the window,
            // but the key stays the hook's, so the release still reaches the triggers.
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            r.os.front(TYPER);
            assert!(!r.press(KeyCode::KeyA));
            assert!(r.release(KeyCode::KeyA));
            assert_eq!(r.events(), vec![key("KeyA", true, false), key("KeyA", false, false)]);
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn a_key_left_to_the_window_and_not_seen_for_a_while_is_pressed_afresh() {
            // Its release went missing (Windows skipped the hook): after PASSED_STALE the
            // next press is a new one, routed as usual, not a repeat for the window.
            let r = Rig::new();
            let t0 = Instant::now();
            r.os.front(TYPER);
            assert!(!take_at(&r.os, &r.hook, KeyCode::KeyA, false, t0));
            r.os.front(TOOL);
            let soon = t0 + PASSED_STALE / 2;
            assert!(!take_at(&r.os, &r.hook, KeyCode::KeyA, false, soon), "still a repeat");
            let later = soon + PASSED_STALE + Duration::from_millis(1);
            assert!(take_at(&r.os, &r.hook, KeyCode::KeyA, false, later));
            assert_eq!(r.events(), vec![key("KeyA", true, false)]);
        }

        // 3. A panic while handling a key.

        #[test]
        fn trigger_loop_survives_a_panicking_key_and_later_keys_still_work() {
            let (tx, rx) = channel();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let s2 = seen.clone();
            let t = std::thread::spawn(move || {
                trigger_loop(rx, move |ev| {
                    // As the real handler locks the controller: past a poisoned lock.
                    let mut g = s2.lock().unwrap_or_else(|p| p.into_inner());
                    g.push(ev.clone());
                    if matches!(ev, InputEvent::Key { code, pressed: true, .. } if code == "KeyA") {
                        panic!("a key panicked (on purpose, in a test)");
                    }
                })
            });
            for e in [
                key("KeyA", true, false),
                key("KeyB", true, false),
                key("KeyA", true, false),
                key("KeyB", false, false),
                key("KeyA", false, false),
            ] {
                tx.send(e).unwrap();
            }
            drop(tx);
            assert_eq!(t.join().expect("the thread must not die"), 2);
            let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(seen.len(), 5, "every key reached the handler: {seen:?}");
            assert_eq!(seen[4], key("KeyA", false, false));
        }

        #[test]
        fn trigger_loop_with_no_panics_reports_none() {
            let (tx, rx) = channel();
            tx.send(key("KeyA", true, false)).unwrap();
            drop(tx);
            assert_eq!(trigger_loop(rx, |_| {}), 0);
        }

        #[test]
        fn hook_and_trigger_thread_together_after_a_panic() {
            let mut r = Rig::new();
            let rx = r.rx.take().unwrap();
            let handled = Arc::new(Mutex::new(Vec::new()));
            let h2 = handled.clone();
            let t = std::thread::spawn(move || {
                trigger_loop(rx, move |ev| {
                    let mut g = h2.lock().unwrap_or_else(|p| p.into_inner());
                    g.push(ev.clone());
                    if matches!(ev, InputEvent::Key { code, pressed: true, .. } if code == "KeyA") {
                        panic!("a key panicked (on purpose, in a test)");
                    }
                })
            });
            // The hook has answered before the thread handles the key, so it cannot hand
            // a panicking key back to the window (see the report): only that the hold
            // still ends and that later keys still work is checked.
            let _ = r.press(KeyCode::KeyA);
            assert!(r.press(KeyCode::F1));
            assert!(r.release(KeyCode::KeyA));
            assert!(r.release(KeyCode::F1));
            assert!(r.press(KeyCode::F1));
            drop(r);
            assert_eq!(t.join().expect("the thread must not die"), 1);
            let handled = handled.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(
                *handled,
                vec![
                    key("KeyA", true, false),
                    key("F1", true, false),
                    key("KeyA", false, false),
                    key("F1", false, false),
                    key("F1", true, false),
                ]
            );
        }

        // 4. The trigger thread is gone.

        #[test]
        fn a_failed_send_lets_the_key_through_and_forgets_the_press() {
            let mut r = Rig::new();
            r.rx = None; // the receiver is dropped: the trigger thread has died
            assert!(!r.press(KeyCode::KeyA), "the key must fall through to the window");
            assert_eq!(r.down(), 0, "no press remembered, so no release is taken either");
            assert!(!r.release(KeyCode::KeyA));
            // Keys the hook would not take anyway are unaffected.
            assert!(!r.press(KeyCode::KeyZ));
        }

        #[test]
        fn a_send_that_fails_after_a_press_still_lets_the_release_through() {
            let mut r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            r.rx = None;
            assert!(!r.release(KeyCode::KeyA), "undelivered, so left to the window");
            assert_eq!(r.down(), 0);
        }

        #[test]
        fn a_dead_trigger_thread_is_noted_once() {
            let mut r = Rig::new();
            r.rx = None;
            assert!(!r.hook.send_failed_logged.load(Ordering::SeqCst));
            assert!(!r.press(KeyCode::KeyA));
            assert!(r.hook.send_failed_logged.load(Ordering::SeqCst));
            assert!(!r.press(KeyCode::F1));
            // `first_send_failure` is what decides to log: true only the first time.
            let (h, _rx) = hook_for(&r.gate);
            assert!(h.first_send_failure());
            assert!(!h.first_send_failure());
            assert!(!h.first_send_failure());
        }

        // 5. Concurrency.

        /// A flags value that belongs to a window, so a mix-up shows.
        fn flags_of(h: isize) -> u8 {
            (h as u8) & (TYPING | CART_SETUP)
        }

        #[test]
        fn publishing_tools_never_pairs_a_window_with_another_ones_flags() {
            repeat(publishing_tools_never_pairs_a_window_with_another_ones_flags_once);
        }

        fn publishing_tools_never_pairs_a_window_with_another_ones_flags_once() {
            const PUBLISHES: isize = 150_000;
            let gate = Arc::new(KeyGate::default());
            gate.window.store(1, SeqCst);
            gate.live.store(true, SeqCst);
            gate.tools_live.store(true, SeqCst);
            gate.set_bound(names(&["KeyA"]));
            let latest = Arc::new(AtomicIsize::new(1000));
            let stop = Arc::new(AtomicBool::new(false));
            let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut readers = Vec::new();
            for _ in 0..2 {
                let (gate, latest, stop, seen) = (gate.clone(), latest.clone(), stop.clone(), seen.clone());
                readers.push(std::thread::spawn(move || {
                    let (hook, rx) = hook_for(&gate);
                    let os = Fake::default();
                    while !stop.load(Ordering::SeqCst) {
                        let n = latest.load(Ordering::SeqCst);
                        for h in n - 2..n + 4 {
                            if let Some(f) = gate.tool_flags(h) {
                                assert_eq!(f, flags_of(h), "window {h} paired with another's flags");
                                seen.fetch_add(1, Ordering::Relaxed);
                            }
                            // And through the whole decision: a typing window never
                            // has its letters taken.
                            os.front(h);
                            let took = take_with(&os, &hook, KeyCode::KeyA, false);
                            if flags_of(h) & TYPING != 0 {
                                assert!(!took, "typed letter taken in window {h}");
                            }
                            // Released either way: each round is a separate press.
                            take_with(&os, &hook, KeyCode::KeyA, true);
                            rx.try_iter().for_each(drop);
                        }
                    }
                }));
            }
            // Windows opening and closing: every publish puts new HWNDs in every slot.
            for n in 0..PUBLISHES {
                let list: Vec<(isize, u8)> =
                    (0..4).map(|i| (2000 + n + i, flags_of(2000 + n + i))).collect();
                gate.set_tools(&list);
                latest.store(2000 + n, Ordering::SeqCst);
                if n % 16 == 0 {
                    std::thread::yield_now();
                }
            }
            // On a busy two-core PC a reader may only get going now: give it up to 10 s to
            // look at least once before stopping, so the test never fails by scheduling.
            let began = std::time::Instant::now();
            while seen.load(Ordering::Relaxed) == 0 && began.elapsed().as_secs() < 10 {
                std::thread::yield_now();
            }
            stop.store(true, Ordering::SeqCst);
            for r in readers {
                r.join().expect("a reader saw a torn slot");
            }
            assert!(seen.load(Ordering::Relaxed) > 0, "the readers never ran");
        }

        #[test]
        fn republishing_typing_never_makes_a_window_vanish_or_change_the_others() {
            repeat(republishing_typing_never_makes_a_window_vanish_or_change_the_others_once);
        }

        fn republishing_typing_never_makes_a_window_vanish_or_change_the_others_once() {
            const A: isize = 11;
            const B: isize = 12;
            const C: isize = 13;
            let gate = Arc::new(KeyGate::default());
            gate.window.store(1, SeqCst);
            gate.live.store(true, SeqCst);
            gate.tools_live.store(true, SeqCst);
            gate.set_bound(names(&["KeyA"]));
            gate.set_tools(&[(A, CART_SETUP), (B, 0), (C, TYPING)]);
            let stop = Arc::new(AtomicBool::new(false));
            let reader = {
                let (gate, stop) = (gate.clone(), stop.clone());
                std::thread::spawn(move || {
                    let (hook, rx) = hook_for(&gate);
                    let os = Fake::default();
                    while !stop.load(Ordering::SeqCst) {
                        let a = gate.tool_flags(A).expect("A vanished during a republish");
                        assert!(a == CART_SETUP || a == CART_SETUP | TYPING, "A: {a}");
                        assert_eq!(gate.tool_flags(B), Some(0));
                        assert_eq!(gate.tool_flags(C), Some(TYPING));
                        // A key to the plain window is never lost, to the typing one never taken.
                        os.front(B);
                        assert!(take_with(&os, &hook, KeyCode::KeyA, false));
                        assert!(take_with(&os, &hook, KeyCode::KeyA, true));
                        os.front(C);
                        assert!(!take_with(&os, &hook, KeyCode::KeyA, false));
                        assert!(!take_with(&os, &hook, KeyCode::KeyA, true));
                        rx.try_iter().for_each(drop);
                    }
                })
            };
            for n in 0..200_000u32 {
                let typing = if n % 2 == 0 { TYPING } else { 0 };
                gate.set_tools(&[(A, CART_SETUP | typing), (B, 0), (C, TYPING)]);
            }
            stop.store(true, Ordering::SeqCst);
            reader.join().expect("the reader saw a gap or a mix-up");
        }

        #[test]
        fn the_hook_never_waits_and_a_refresh_in_progress_hides_nothing() {
            let r = Rig::new();
            // The interface is in the middle of refreshing the bound keys and the menu
            // shortcuts (guards held, edits not yet published): the hook reads the
            // last complete sets and the key still triggers.
            let mut bound = r.gate.bound.lock().unwrap();
            bound.clear();
            let mut sc = r.gate.shortcuts.lock().unwrap();
            sc.push((false, KeyCode::KeyA));
            assert!(r.press(KeyCode::KeyA));
            assert!(r.release(KeyCode::KeyA));
            drop((bound, sc));
            // Published now: KeyA unbound, so it passes through.
            assert!(!r.press(KeyCode::KeyA));
            assert!(!r.release(KeyCode::KeyA));
            r.events();
            // `down` held by someone else: neither press nor release waits.
            r.gate.set_bound(names(&["KeyA", "F1"]));
            r.gate.shortcuts.lock().unwrap().clear();
            assert!(r.press(KeyCode::KeyA));
            let down_guard = r.hook.down.lock().unwrap();
            assert!(!r.press(KeyCode::F1));
            assert!(!r.release(KeyCode::KeyA));
            drop(down_guard);
            assert!(r.release(KeyCode::KeyA), "released once the lock is free");
        }

        #[test]
        fn a_bound_key_never_falls_through_while_the_sets_are_refreshed() {
            repeat(a_bound_key_never_falls_through_while_the_sets_are_refreshed_once);
        }

        fn a_bound_key_never_falls_through_while_the_sets_are_refreshed_once() {
            let r = Rig::new();
            let gate = r.gate.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let writer = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut n = 0u32;
                    while !stop.load(Ordering::SeqCst) {
                        // Contents change every time (KeyA stays bound, never a shortcut).
                        gate.set_bound(names(&["KeyA", if n.is_multiple_of(2) { "F1" } else { "F2" }]));
                        let mut sc = gate.shortcuts.lock().unwrap();
                        sc.clear();
                        sc.push((n.is_multiple_of(2), KeyCode::F3));
                        sc.push((true, KeyCode::KeyA));
                        drop(sc);
                        n += 1;
                    }
                })
            };
            for i in 0..300_000u32 {
                r.os.front(if i % 2 == 0 { MAIN } else { TOOL });
                assert!(r.press(KeyCode::KeyA), "fell through on press {i}");
                assert!(r.release(KeyCode::KeyA), "release {i}");
                r.events();
            }
            stop.store(true, Ordering::SeqCst);
            writer.join().unwrap();
        }

        #[test]
        fn published_snapshots_are_always_complete() {
            repeat(published_snapshots_are_always_complete_once);
        }

        fn published_snapshots_are_always_complete_once() {
            let p = Arc::new(Published::<Vec<u32>>::default());
            let stop = Arc::new(AtomicBool::new(false));
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    let (p, stop) = (p.clone(), stop.clone());
                    std::thread::spawn(move || {
                        let mut n = 0u64;
                        while !stop.load(Ordering::SeqCst) {
                            let v = p.load().expect("a reader never has to give up here");
                            assert!(v.windows(2).all(|w| w[0] == w[1]), "torn: {v:?}");
                            n += 1;
                        }
                        n
                    })
                })
                .collect();
            for i in 0..100_000u32 {
                *p.lock().unwrap() = vec![i; 1 + (i % 7) as usize];
            }
            stop.store(true, Ordering::SeqCst);
            for r in readers {
                assert!(r.join().unwrap() > 0);
            }
        }

        // A panic inside the hook itself.

        #[test]
        fn a_panic_in_the_hook_falls_through_and_the_held_key_is_still_released() {
            let r = Rig::new();
            assert!(r.press(KeyCode::KeyA));
            // The next key panics while the hook holds its lock on the held keys
            // (poisoning it): it falls through, nothing unwinds out.
            r.os.boom.store(true, Ordering::SeqCst);
            assert!(!guarded_take(&r.os, &r.hook, KeyCode::F1, false));
            assert!(r.hook.take_panic_logged.load(Ordering::SeqCst));
            assert!(r.hook.down.is_poisoned());
            r.os.boom.store(false, Ordering::SeqCst);
            // The held cart still lets go, and keys go on working past the poison.
            assert!(guarded_take(&r.os, &r.hook, KeyCode::KeyA, true));
            assert!(guarded_take(&r.os, &r.hook, KeyCode::F1, false));
            assert!(guarded_take(&r.os, &r.hook, KeyCode::F1, true));
            assert_eq!(
                r.events(),
                vec![
                    key("KeyA", true, false),
                    key("KeyA", false, false),
                    key("F1", true, false),
                    key("F1", false, false)
                ]
            );
        }

        #[test]
        fn hammering_every_writer_while_the_hook_reads_does_not_deadlock() {
            repeat(hammering_every_writer_while_the_hook_reads_does_not_deadlock_once);
        }

        fn hammering_every_writer_while_the_hook_reads_does_not_deadlock_once() {
            within(120, || {
                let r = Rig::new();
                let gate = r.gate.clone();
                let stop = Arc::new(AtomicBool::new(false));
                let mut writers = Vec::new();
                {
                    let (g, s) = (gate.clone(), stop.clone());
                    writers.push(std::thread::spawn(move || {
                        let mut n = 0u32;
                        while !s.load(Ordering::SeqCst) {
                            g.set_bound(names(if n.is_multiple_of(2) { &["KeyA", "F1"] } else { &["KeyA"] }));
                            n += 1;
                        }
                    }));
                }
                {
                    let (g, s) = (gate.clone(), stop.clone());
                    writers.push(std::thread::spawn(move || {
                        let mut n = 0u32;
                        while !s.load(Ordering::SeqCst) {
                            let mut sc = g.shortcuts.lock().unwrap();
                            sc.clear();
                            sc.push((n.is_multiple_of(2), KeyCode::F2));
                            drop(sc);
                            g.set_tools(&[(TOOL, 0), (SETUP, CART_SETUP | ((n % 2) as u8 * TYPING))]);
                            g.add_tool(777, 0);
                            n += 1;
                        }
                    }));
                }
                let mut routed = 0u32;
                for i in 0..200_000u32 {
                    r.os.front(if i % 2 == 0 { MAIN } else { TOOL });
                    let c = if i % 3 == 0 { KeyCode::F1 } else { KeyCode::KeyA };
                    if r.press(c) {
                        routed += 1;
                    }
                    r.release(c);
                    r.events();
                }
                stop.store(true, Ordering::SeqCst);
                for w in writers {
                    w.join().unwrap();
                }
                assert!(routed > 0);
                assert_eq!(r.down(), 0, "every hold ended");
            });
        }

        /// Once a known race: with the same HWND leaving a slot and coming back, a read
        /// of the HWND, then the flags, then the HWND again could not tell that the flags
        /// in between were another window's (A read with B's flags). A slot is now one
        /// atomic word, so it cannot happen.
        #[test]
        fn torn_read_when_a_window_leaves_a_slot_and_comes_back() {
            repeat(torn_read_when_a_window_leaves_a_slot_and_comes_back_once);
        }

        fn torn_read_when_a_window_leaves_a_slot_and_comes_back_once() {
            const A: isize = 21;
            const B: isize = 22;
            let gate = Arc::new(KeyGate::default());
            gate.set_tools(&[(A, 1)]);
            let stop = Arc::new(AtomicBool::new(false));
            let writer = {
                let (gate, stop) = (gate.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        gate.set_tools(&[(B, 2)]);
                        gate.set_tools(&[(A, 1)]);
                    }
                })
            };
            let mut torn = 0u64;
            for _ in 0..5_000_000u64 {
                if gate.tool_flags(A) == Some(2) {
                    torn += 1;
                }
            }
            stop.store(true, Ordering::SeqCst);
            writer.join().unwrap();
            assert_eq!(torn, 0, "A was read with B's flags {torn} times");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(gate: &KeyGate) -> Vec<(isize, u8)> {
        gate.tools
            .iter()
            .map(|s| {
                let v = s.0.load(SeqCst);
                ((v >> 32) as isize, v as u8)
            })
            .collect()
    }

    #[test]
    fn setup_own_keys_are_exactly_the_documented_list() {
        let own = [
            KeyCode::Space,
            KeyCode::KeyI,
            KeyCode::KeyO,
            KeyCode::KeyP,
            KeyCode::ArrowLeft,
            KeyCode::ArrowRight,
            KeyCode::Enter,
            KeyCode::NumpadEnter,
        ];
        for c in own {
            assert!(setup_own_key(c), "{c:?}");
        }
        for c in [
            KeyCode::KeyA,
            KeyCode::F1,
            KeyCode::ArrowUp,
            KeyCode::ArrowDown,
            KeyCode::Tab,
            KeyCode::Escape,
        ] {
            assert!(!setup_own_key(c), "{c:?}");
        }
    }

    #[test]
    fn set_tools_fills_replaces_and_empties_slots() {
        let g = KeyGate::default();
        g.set_tools(&[(10, TYPING), (20, CART_SETUP)]);
        assert_eq!(g.tool_flags(10), Some(TYPING));
        assert_eq!(g.tool_flags(20), Some(CART_SETUP));
        assert_eq!(g.tool_flags(30), None);
        // A flag change in place keeps the window.
        g.set_tools(&[(10, 0), (20, CART_SETUP)]);
        assert_eq!(g.tool_flags(10), Some(0));
        // A window closing empties its slot, and flags do not linger for the next one.
        g.set_tools(&[(20, CART_SETUP)]);
        assert_eq!(g.tool_flags(10), None);
        assert_eq!(g.tool_flags(20), Some(CART_SETUP));
        g.set_tools(&[(20, CART_SETUP), (40, 0)]);
        assert_eq!(g.tool_flags(40), Some(0));
        g.set_tools(&[]);
        assert!(tools(&g).iter().all(|&s| s == (0, 0)));
    }

    #[test]
    fn set_tools_ignores_windows_beyond_the_slots() {
        let g = KeyGate::default();
        let list: Vec<(isize, u8)> = (1..=(TOOL_SLOTS as isize + 3)).map(|h| (h, 0)).collect();
        g.set_tools(&list);
        assert_eq!(g.tool_flags(TOOL_SLOTS as isize), Some(0));
        assert_eq!(g.tool_flags(TOOL_SLOTS as isize + 1), None);
    }

    #[test]
    fn tool_flags_never_matches_hwnd_zero() {
        let g = KeyGate::default();
        assert_eq!(g.tool_flags(0), None);
        g.set_tools(&[(5, TYPING)]);
        assert_eq!(g.tool_flags(0), None);
    }

    #[test]
    fn add_tool_fills_the_first_empty_slot_once() {
        let g = KeyGate::default();
        g.add_tool(0, TYPING);
        assert_eq!(g.tool_flags(0), None);
        g.add_tool(7, CART_SETUP);
        g.add_tool(7, TYPING); // already there: left as it is
        assert_eq!(g.tool_flags(7), Some(CART_SETUP));
        assert_eq!(tools(&g).iter().filter(|s| s.0 == 7).count(), 1);
        for h in 100..100 + TOOL_SLOTS as isize {
            g.add_tool(h, 0);
        }
        // Full: the extra one is dropped, nothing overwritten.
        assert_eq!(g.tool_flags(7), Some(CART_SETUP));
        assert_eq!(g.tool_flags(100 + TOOL_SLOTS as isize - 1), None);
    }

    #[test]
    fn set_bound_sorts_dedups_and_replaces() {
        let g = KeyGate::default();
        g.set_bound(vec!["F2".into(), "F1".into(), "F2".into()]);
        assert_eq!(*g.bound.lock().unwrap(), vec!["F1".to_string(), "F2".to_string()]);
        g.set_bound(vec!["KeyA".into()]);
        assert_eq!(*g.bound.lock().unwrap(), vec!["KeyA".to_string()]);
    }
}
