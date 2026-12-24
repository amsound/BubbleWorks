//! Native alerts: NSAlert on macOS, TaskDialog on Windows (the plain message box when
//! TaskDialog is not available), so Bubble's questions look like the system's own.
//!
//! Alerts never block inside the UI callback that asked for one: a nested modal loop
//! there re-enters winit on macOS (the 2026-10-18 crash, see `bubble_core::dialogs`).
//! On macOS the alert runs from the main dispatch queue, outside winit's event
//! handling; on Windows it runs on its own thread, owned by the main window. The
//! answer is picked up on a later frame with [`Alerts::poll`].

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

/// One alert. Button text is the platform's own wording (title case on a Mac,
/// sentence case on Windows).
#[derive(Clone, Debug, Default)]
pub struct Alert {
    /// The question or what happened, in bold.
    pub title: String,
    /// What it means, under the title (may be empty).
    pub info: String,
    /// The first is the default (Return). One titled "Cancel" also answers Esc.
    pub buttons: Vec<String>,
    /// This button deletes or discards (red on a Mac).
    #[cfg_attr(windows, allow(dead_code))]
    pub destructive: Option<usize>,
    /// Something went wrong (the caution badge / error icon).
    pub error: bool,
    /// Windows: the buttons other than Cancel are command links (a choice of actions).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub links: bool,
    /// Windows: Bubble's logo instead of a warning sign (it is not a warning).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub logo: bool,
}

/// The alert being shown, if any, and its answer when it comes.
pub struct Alerts {
    tx: Sender<usize>,
    rx: Receiver<usize>,
    open: bool,
    /// An alert that could not be shown is tried again from then, not every frame.
    not_before: Option<std::time::Instant>,
    /// The last alert could not be shown and waits to be tried again.
    failing: bool,
    /// The open alert, to take it down again.
    shown: Option<Arc<platform::Shown>>,
    present: Present,
}

/// Puts an alert on screen: the system's own, or a stand-in in tests.
type Present = Box<dyn Fn(Alert, &slint::Window, Arc<platform::Shown>, Done)>;

/// The answer of an alert taken down with [`Alerts::withdraw`]: nobody answered it.
const WITHDRAWN: usize = usize::MAX - 1;

/// The answer when an alert could not be shown at all: no button was chosen, so its
/// prompt stays and is shown again later. Answering a button instead could make a
/// choice nobody made (Discard on the recovery alert deletes the autosave).
const NOT_SHOWN: usize = usize::MAX;

/// Set while alerts cannot be shown, so the log says so once, not every 2 s.
static FAILING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Logs why an alert could not be shown, the first time in a row.
#[cfg_attr(not(windows), allow(dead_code))]
fn log_not_shown(why: &str) {
    if !FAILING.swap(true, std::sync::atomic::Ordering::Relaxed) {
        bubble_core::log::info(&format!("an alert could not be shown ({why}); trying again every 2 s"));
    }
}

impl Alerts {
    pub fn new() -> Self {
        Self::with(Box::new(platform::show))
    }

    /// For tests: alerts go to `seen`, none is shown, and none is answered.
    #[cfg(test)]
    pub fn unseen(seen: impl Fn(Alert) + 'static) -> Self {
        Self::with(Box::new(move |alert, _, _, _| seen(alert)))
    }

    /// For tests: alerts go up on a pretend screen.
    #[cfg(test)]
    pub fn on(screen: &Screen) -> Self {
        let up = screen.0.clone();
        Self::with(Box::new(move |alert, _, shown, done| {
            let before = up.borrow_mut().replace((alert.title, shown, done));
            assert!(before.is_none(), "two alerts at once");
        }))
    }

    fn with(present: Present) -> Self {
        let (tx, rx) = channel();
        Alerts {
            tx,
            rx,
            open: false,
            not_before: None,
            failing: false,
            shown: None,
            present,
        }
    }

    /// Open, or waiting a moment to try again after one could not be shown.
    pub fn is_open(&self) -> bool {
        self.open || self.not_before.is_some_and(|t| std::time::Instant::now() < t)
    }

    /// Shows `alert` over `window`; `wake` is called when it is answered.
    pub fn show(
        &mut self,
        alert: Alert,
        window: &slint::Window,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.open = true;
        let tx = self.tx.clone();
        let done = move |i: usize| {
            let _ = tx.send(i);
            wake();
        };
        let shown = Arc::new(platform::Shown::default());
        self.shown = Some(shown.clone());
        (self.present)(alert, window, shown, Box::new(done));
    }

    /// Takes the open alert down unanswered: what it asked no longer applies. It counts as
    /// open until it has gone. Whether it was asked to go now (false if it already was, or
    /// none is open).
    pub fn withdraw(&mut self) -> bool {
        match self.shown.take() {
            Some(s) if self.open => {
                platform::withdraw(&s);
                true
            }
            _ => false,
        }
    }

    /// The button chosen in the alert that just closed.
    pub fn poll(&mut self) -> Option<usize> {
        let i = self.rx.try_recv().ok()?;
        self.open = false;
        self.shown = None;
        if i == WITHDRAWN {
            return None;
        }
        if i == NOT_SHOWN {
            self.not_before = Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
            self.failing = true;
            return None;
        }
        self.failing = false;
        if FAILING.swap(false, std::sync::atomic::Ordering::Relaxed) {
            bubble_core::log::info("alerts can be shown again");
        }
        Some(i)
    }

    /// The alert that could not be shown is no longer due: the next one is tried at
    /// once (no 2 s wait with keys shut and nothing on screen). The log flag stays, so
    /// a further failure is not logged again.
    pub fn forget_failure(&mut self) {
        self.failing = false;
        self.not_before = None;
    }

    /// An alert is due but could not be shown, and nothing is on screen: hot keys and
    /// the keyboard go on as if no alert were up, rather than going dead unseen.
    pub fn waiting(&self) -> bool {
        self.failing && !self.open
    }
}

type Done = Box<dyn FnOnce(usize) + Send>;

/// For tests: a screen that holds one alert until it is answered or withdrawn, as the
/// system's own does.
#[cfg(test)]
#[derive(Default)]
pub struct Screen(std::rc::Rc<std::cell::RefCell<Option<Up>>>);

/// The alert's title, the mark that withdraws it and where its answer goes.
#[cfg(test)]
type Up = (String, Arc<platform::Shown>, Done);

#[cfg(test)]
impl Screen {
    /// The title of the alert that is up. One withdrawn goes now.
    pub fn title(&self) -> Option<String> {
        let mut up = self.0.borrow_mut();
        if up.as_ref().is_some_and(|(_, shown, _)| shown.is_withdrawn()) {
            let (_, _, done) = up.take()?;
            done(WITHDRAWN);
        }
        up.as_ref().map(|(title, ..)| title.clone())
    }

    /// Presses a button of the alert that is up.
    pub fn answer(&self, button: usize) {
        let (_, _, done) = self.0.borrow_mut().take().expect("no alert is up");
        done(button);
    }
}

#[cfg(target_os = "macos")]
pub mod platform {
    use super::{Alert, Done};
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use objc2::rc::Retained;
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSImage, NSModalResponseAbort,
    };
    use objc2_foundation::{NSData, NSString};

    /// Bubble's icon, for alerts shown before the app is bundled (a bundled app's
    /// alerts use its own icon anyway).
    static ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon-256.png"));

    /// An alert on its way or on screen.
    #[derive(Default)]
    pub struct Shown {
        withdrawn: AtomicBool,
    }

    thread_local! {
        /// The alert now running its own event loop (main thread only).
        static RUNNING: RefCell<Option<Arc<Shown>>> = const { RefCell::new(None) };
    }

    #[cfg(test)]
    impl Shown {
        pub fn is_withdrawn(&self) -> bool {
            self.withdrawn.load(Ordering::Relaxed)
        }
    }

    /// Main thread. An alert not on screen yet sees the mark before it runs.
    pub fn withdraw(shown: &Arc<Shown>) {
        shown.withdrawn.store(true, Ordering::Relaxed);
        let running = RUNNING.with_borrow(|r| r.as_ref().is_some_and(|r| Arc::ptr_eq(r, shown)));
        if running && let Some(mtm) = MainThreadMarker::new() {
            // Ends the alert's loop from a timer, where stopModal would wait for an event.
            NSApplication::sharedApplication(mtm).abortModal();
        }
    }

    pub fn show(alert: Alert, _window: &slint::Window, shown: Arc<Shown>, done: Done) {
        dispatch2::DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return done(super::NOT_SHOWN);
            };
            if shown.withdrawn.load(Ordering::Relaxed) {
                return done(super::WITHDRAWN);
            }
            let a = made(&alert, mtm);
            RUNNING.set(Some(shown.clone()));
            let r = a.runModal();
            RUNNING.set(None);
            if r == NSModalResponseAbort {
                a.window().orderOut(None);
                return done(super::WITHDRAWN);
            }
            let i = (r - NSAlertFirstButtonReturn).max(0) as usize;
            done(i.min(alert.buttons.len().saturating_sub(1)));
        });
    }

    /// The system's alert, not yet on screen.
    pub fn made(alert: &Alert, mtm: MainThreadMarker) -> Retained<NSAlert> {
        let a = NSAlert::new(mtm);
        a.setMessageText(&NSString::from_str(&alert.title));
        a.setInformativeText(&NSString::from_str(&alert.info));
        a.setAlertStyle(if alert.error {
            NSAlertStyle::Critical
        } else {
            NSAlertStyle::Warning
        });
        let data = NSData::with_bytes(ICON);
        let icon: Option<Retained<NSImage>> = NSImage::initWithData(NSImage::alloc(), &data);
        unsafe { a.setIcon(icon.as_deref()) };
        for (i, b) in alert.buttons.iter().enumerate() {
            let button = a.addButtonWithTitle(&NSString::from_str(b));
            if alert.destructive == Some(i) {
                button.setHasDestructiveAction(true);
            }
        }
        a
    }
}

#[cfg(windows)]
mod platform {
    use super::{Alert, Done};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows_sys::core::HRESULT;
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryW,
    };
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TDM_CLICK_BUTTON,
        TDN_CREATED, TDN_DESTROYED, TD_ERROR_ICON, TD_WARNING_ICON, TDCBF_CANCEL_BUTTON,
        TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW, TDF_USE_COMMAND_LINKS,
        TDF_USE_HICON_MAIN,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, IDCANCEL, IDNO, IDOK, IDYES, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW,
        MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_YESNOCANCEL, MessageBoxW, PostMessageW,
        SM_CXICON,
    };

    /// The first button's id; the others follow it.
    const FIRST: i32 = 100;

    type TaskDialogIndirect =
        unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut i32) -> i32;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An alert on its way or on screen.
    #[derive(Default)]
    pub struct Shown {
        withdrawn: AtomicBool,
        /// The task dialog's window once it is made (0 before, and for a message box).
        hwnd: AtomicIsize,
    }

    #[cfg(test)]
    impl Shown {
        pub fn is_withdrawn(&self) -> bool {
            self.withdrawn.load(Ordering::SeqCst)
        }
    }

    /// From any thread. The dialog looks at the mark as it is made, so one still on its
    /// way goes too. The plain message box stays until it is answered.
    pub fn withdraw(shown: &Arc<Shown>) {
        shown.withdrawn.store(true, Ordering::SeqCst);
        press_first(shown.hwnd.load(Ordering::SeqCst) as HWND);
    }

    /// Closes the dialog by its first button; `run` then reports it as withdrawn.
    fn press_first(hwnd: HWND) {
        if !hwnd.is_null() {
            // SAFETY: a message with plain numbers; a window gone meanwhile just fails.
            unsafe { PostMessageW(hwnd, TDM_CLICK_BUTTON as u32, FIRST as usize, 0) };
        }
    }

    unsafe extern "system" fn callback(
        hwnd: HWND,
        msg: TASKDIALOG_NOTIFICATIONS,
        _w: WPARAM,
        _l: LPARAM,
        data: isize,
    ) -> HRESULT {
        // SAFETY: `run` passes its own `Shown`, which outlives the dialog.
        let shown = unsafe { &*(data as *const Shown) };
        if msg == TDN_CREATED {
            shown.hwnd.store(hwnd as isize, Ordering::SeqCst);
            if shown.withdrawn.load(Ordering::SeqCst) {
                press_first(hwnd);
            }
        } else if msg == TDN_DESTROYED {
            shown.hwnd.store(0, Ordering::SeqCst);
        }
        0
    }

    pub fn show(alert: Alert, window: &slint::Window, shown: Arc<Shown>, done: Done) {
        let hwnd = match window.window_handle().window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        };
        // Shared with the thread: if it can't start, the alert is not answered (its
        // prompt is shown again a little later).
        let done = std::sync::Arc::new(std::sync::Mutex::new(Some(done)));
        let theirs = done.clone();
        let started = std::thread::Builder::new()
            .name("bubble-alert".into())
            .spawn(move || {
                let answer = run(&alert, hwnd as HWND, &shown);
                if let Some(d) = theirs.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    d(answer);
                }
            });
        if let Err(e) = started {
            super::log_not_shown(&format!("its thread could not start: {e}"));
            if let Some(d) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                d(super::NOT_SHOWN);
            }
        }
    }

    /// TaskDialog lives in Common Controls 6, which the .exe's manifest asks for. Without
    /// it, the plain message box (its buttons named in the text).
    fn run(alert: &Alert, parent: HWND, shown: &Shown) -> usize {
        let cancel = alert.buttons.iter().position(|b| b == "Cancel");
        let task: Option<TaskDialogIndirect> = unsafe {
            let lib = LoadLibraryW(wide("comctl32.dll").as_ptr());
            if lib.is_null() {
                None
            } else {
                GetProcAddress(lib, c"TaskDialogIndirect".as_ptr().cast())
                    .map(|f| std::mem::transmute::<_, TaskDialogIndirect>(f))
            }
        };
        let withdrawn = || shown.withdrawn.load(Ordering::SeqCst);
        let Some(task) = task else {
            if withdrawn() {
                return super::WITHDRAWN;
            }
            return message_box(alert, parent, cancel);
        };
        let texts: Vec<Vec<u16>> = alert.buttons.iter().map(|b| wide(b)).collect();
        let buttons: Vec<TASKDIALOG_BUTTON> = texts
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != cancel)
            .map(|(i, t)| TASKDIALOG_BUTTON {
                nButtonID: FIRST + i as i32,
                pszButtonText: t.as_ptr(),
            })
            .collect();
        let title = wide("BubbleWorks");
        let main = wide(&alert.title);
        let content = wide(&alert.info);
        let mut c: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
        c.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        c.hwndParent = parent;
        c.dwFlags = TDF_POSITION_RELATIVE_TO_WINDOW
            | if alert.links {
                TDF_USE_COMMAND_LINKS
            } else {
                0
            }
            | if cancel.is_some() {
                TDF_ALLOW_DIALOG_CANCELLATION
            } else {
                0
            };
        c.dwCommonButtons = if cancel.is_some() {
            TDCBF_CANCEL_BUTTON
        } else {
            0
        };
        c.pszWindowTitle = title.as_ptr();
        c.Anonymous1.pszMainIcon = if alert.error {
            TD_ERROR_ICON
        } else {
            TD_WARNING_ICON
        };
        if alert.logo {
            // Resource 1 of the .exe (build.rs), at the size the screen's scale asks for.
            let size = unsafe { GetSystemMetrics(SM_CXICON) };
            let icon = unsafe {
                LoadImageW(
                    GetModuleHandleW(std::ptr::null()),
                    1 as _,
                    IMAGE_ICON,
                    size,
                    size,
                    LR_DEFAULTCOLOR,
                )
            };
            if !icon.is_null() {
                c.Anonymous1.hMainIcon = icon as _;
                c.dwFlags |= TDF_USE_HICON_MAIN;
            }
        }
        c.pszMainInstruction = main.as_ptr();
        if !alert.info.is_empty() {
            c.pszContent = content.as_ptr();
        }
        c.cButtons = buttons.len() as u32;
        c.pButtons = buttons.as_ptr();
        c.nDefaultButton = if Some(0) == cancel { IDCANCEL } else { FIRST };
        c.pfCallback = Some(callback);
        c.lpCallbackData = std::ptr::from_ref(shown) as isize;
        let mut pressed = 0i32;
        let ok = unsafe { task(&c, &mut pressed, std::ptr::null_mut(), std::ptr::null_mut()) };
        if withdrawn() {
            return super::WITHDRAWN;
        }
        if ok < 0 {
            return message_box(alert, parent, cancel);
        }
        if pressed == IDCANCEL {
            cancel.unwrap_or(alert.buttons.len().saturating_sub(1))
        } else {
            (pressed - FIRST).clamp(0, alert.buttons.len() as i32 - 1) as usize
        }
    }

    fn message_box(alert: &Alert, parent: HWND, cancel: Option<usize>) -> usize {
        let n = alert.buttons.len();
        let names = alert.buttons.join(" · ");
        let text = wide(&format!("{}\n\n{}\n\n({names})", alert.title, alert.info));
        let caption = wide("BubbleWorks");
        // Cancel is the box's Cancel; the others take OK, or Yes then No, in order.
        let (kind, mut free): (u32, Vec<i32>) = match (n, cancel.is_some()) {
            (0 | 1, _) => (MB_OK, vec![IDOK]),
            (2, true) => (MB_OKCANCEL, vec![IDOK]),
            (2, false) => (MB_OKCANCEL, vec![IDOK, IDCANCEL]),
            _ => (MB_YESNOCANCEL, vec![IDYES, IDNO, IDCANCEL]),
        };
        free.reverse();
        let ids: Vec<i32> = (0..n)
            .map(|i| {
                if Some(i) == cancel {
                    IDCANCEL
                } else {
                    free.pop().unwrap_or(0)
                }
            })
            .collect();
        let icon = if alert.error {
            MB_ICONERROR
        } else {
            MB_ICONWARNING
        };
        let r = unsafe { MessageBoxW(parent, text.as_ptr(), caption.as_ptr(), kind | icon) };
        // 0: the box could not be shown (out of memory or handles). No button was
        // chosen; answering one could make a choice nobody made.
        if r == 0 {
            super::log_not_shown("the message box failed");
            return super::NOT_SHOWN;
        }
        ids.iter()
            .position(|&id| id == r)
            .or(cancel)
            .unwrap_or(n.saturating_sub(1))
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::{Alert, Done};

    /// Elsewhere rfd's message box, on its own thread.
    #[derive(Default)]
    pub struct Shown;

    #[cfg(test)]
    impl Shown {
        pub fn is_withdrawn(&self) -> bool {
            false
        }
    }

    /// rfd cannot take its box down: it stays until it is answered.
    pub fn withdraw(_: &std::sync::Arc<Shown>) {}

    pub fn show(
        alert: Alert,
        _window: &slint::Window,
        _shown: std::sync::Arc<Shown>,
        done: Done,
    ) {
        std::thread::spawn(move || {
            let n = alert.buttons.len();
            let r = rfd::MessageDialog::new()
                .set_title(&alert.title)
                .set_description(&alert.info)
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();
            done(if r == rfd::MessageDialogResult::Ok {
                0
            } else {
                n.saturating_sub(1)
            });
        });
    }
}
