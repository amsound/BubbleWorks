//! The system colour picker for a cart's "other colour".
//!
//! macOS: the shared Colours panel (NSColorPanel), a floating panel that stays open;
//! its colour is read on each refresh while it is up, so the cart follows it live.
//! Windows: the Colour dialog (ChooseColor) on its own thread, owned by the main
//! window, as the alerts are; its answer arrives on a later refresh.

pub type Rgb = (u8, u8, u8);

/// A colour picked so far, and whether the picker has closed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picked {
    pub rgb: Option<Rgb>,
    pub closed: bool,
}

/// The Colours panel as Bubble last knew it.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    /// Nothing wants it: not opened, or what it was opened from has closed.
    Away,
    Open,
    /// It went from the screen by itself, as with its close button. macOS also takes it away
    /// while another app is in front: if it comes back, it was that.
    Shut,
}

#[cfg(target_os = "macos")]
pub struct Picker {
    mark: Mark,
    last: Option<Rgb>,
    /// The colour before anything was picked, for Cancel.
    before: Option<Rgb>,
    /// Closed by a key (`dismiss`), and whether that was Cancel; `poll` has not said so yet.
    dismissed: Option<bool>,
}

#[cfg(target_os = "macos")]
impl Picker {
    pub fn new() -> Self {
        Picker {
            mark: Mark::Away,
            last: None,
            before: None,
            dismissed: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.mark == Mark::Open
    }

    /// Whether the panel itself has the keyboard. The system is asked, whatever Bubble thought.
    pub fn in_front(&self) -> bool {
        panel::in_front()
    }

    /// Shows the Colours panel set to `rgb`.
    pub fn open(&mut self, rgb: Rgb, _window: &slint::Window) {
        if !panel::show(rgb) {
            return;
        }
        self.mark = Mark::Open;
        self.last = Some(rgb);
        self.before = Some(rgb);
        self.dismissed = None;
    }

    /// The panel's colour when it changed, and whether the panel was closed.
    pub fn poll(&mut self) -> Option<Picked> {
        let look = panel::look()?;
        match self.mark {
            Mark::Away => {
                // Put away while another app was in front, and macOS brought it back.
                if look.visible {
                    panel::hide();
                }
                return None;
            }
            Mark::Shut if !look.visible => return None,
            Mark::Shut | Mark::Open => self.mark = Mark::Open,
        }
        // Not on screen while another app is in front: it comes back with Bubble.
        let closed = !look.visible && (look.active || self.dismissed.is_some());
        let mut rgb = look.rgb;
        if closed {
            self.mark = Mark::Shut;
            // The Colour dialog's Cancel leaves the colour alone: here it is put back.
            if self.dismissed.take() == Some(true) {
                rgb = self.before;
            }
        }
        let changed = rgb.is_some() && rgb != self.last;
        if changed {
            self.last = rgb;
        }
        (changed || closed).then_some(Picked {
            rgb: rgb.filter(|_| changed),
            closed,
        })
    }

    /// Hides the panel, as its close button does; `poll` then says so. With `cancel` the
    /// colour is put back as it was.
    pub fn dismiss(&mut self, cancel: bool) {
        panel::hide();
        if self.mark != Mark::Away {
            self.mark = Mark::Open;
            self.dismissed = Some(cancel);
        }
    }

    /// Hides the panel (quick edit or Tile setup closed).
    pub fn close(&mut self) {
        if self.mark != Mark::Away {
            panel::hide();
        }
        self.mark = Mark::Away;
        self.dismissed = None;
    }
}

/// The shared Colours panel itself.
#[cfg(target_os = "macos")]
mod panel {
    use super::Rgb;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSColor, NSColorPanel, NSColorSpace};

    /// Whether it could be shown.
    pub fn show(rgb: Rgb) -> bool {
        #[cfg(test)]
        if super::PRETEND.get().is_some() {
            super::PRETEND.set(Some(super::Pretend { visible: true, front: true, away: false, rgb }));
            return true;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };
        let panel = NSColorPanel::sharedColorPanel(mtm);
        panel.setShowsAlpha(false);
        let c = |v: u8| v as f64 / 255.0;
        panel.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
            c(rgb.0),
            c(rgb.1),
            c(rgb.2),
            1.0,
        ));
        panel.makeKeyAndOrderFront(None);
        true
    }

    pub fn in_front() -> bool {
        #[cfg(test)]
        if let Some(p) = super::PRETEND.get() {
            return p.visible && p.front;
        }
        MainThreadMarker::new().is_some_and(|mtm| {
            NSColorPanel::sharedColorPanelExists(mtm)
                && NSColorPanel::sharedColorPanel(mtm).isKeyWindow()
        })
    }

    pub struct Look {
        pub visible: bool,
        /// Whether Bubble is the app in front; macOS hides the panel while it is not.
        pub active: bool,
        pub rgb: Option<Rgb>,
    }

    /// The panel now, if there has been one.
    pub fn look() -> Option<Look> {
        #[cfg(test)]
        if let Some(p) = super::PRETEND.get() {
            return Some(Look { visible: p.visible, active: !p.away, rgb: Some(p.rgb) });
        }
        let mtm = MainThreadMarker::new()?;
        if !NSColorPanel::sharedColorPanelExists(mtm) {
            return None;
        }
        let panel = NSColorPanel::sharedColorPanel(mtm);
        let rgb = panel
            .color()
            .colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
            .map(|c| {
                let v = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
                (
                    v(c.redComponent()),
                    v(c.greenComponent()),
                    v(c.blueComponent()),
                )
            });
        Some(Look {
            visible: panel.isVisible(),
            active: NSApplication::sharedApplication(mtm).isActive(),
            rgb,
        })
    }

    pub fn hide() {
        #[cfg(test)]
        if let Some(p) = super::PRETEND.get() {
            super::PRETEND.set(Some(super::Pretend { visible: false, front: false, ..p }));
            return;
        }
        if let Some(mtm) = MainThreadMarker::new()
            && NSColorPanel::sharedColorPanelExists(mtm)
        {
            NSColorPanel::sharedColorPanel(mtm).orderOut(None);
        }
    }
}

/// For tests: a panel that is never shown, in place of the system's.
#[cfg(all(test, target_os = "macos"))]
#[derive(Clone, Copy, Default)]
pub struct Pretend {
    pub visible: bool,
    /// It has the keyboard.
    pub front: bool,
    /// Another app is in front.
    pub away: bool,
    pub rgb: Rgb,
}

#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub static PRETEND: std::cell::Cell<Option<Pretend>> = const { std::cell::Cell::new(None) };
}

#[cfg(not(target_os = "macos"))]
pub struct Picker {
    open: bool,
    tx: std::sync::mpsc::Sender<Option<Rgb>>,
    rx: std::sync::mpsc::Receiver<Option<Rgb>>,
}

#[cfg(not(target_os = "macos"))]
impl Picker {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Picker {
            open: false,
            tx,
            rx,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Never asked: the dialog has its keys to itself.
    pub fn in_front(&self) -> bool {
        false
    }

    /// The Windows dialog closes itself.
    pub fn dismiss(&mut self, _cancel: bool) {}

    /// Shows the Colour dialog set to `rgb`.
    pub fn open(&mut self, rgb: Rgb, window: &slint::Window) {
        if self.open {
            return;
        }
        self.open = true;
        // The dialog is modal and takes the mouse: Cart Setup's swatch opens it on the
        // press, whose release the window would then never see (the next click went
        // back to the swatch and opened the dialog again).
        crate::window::end_press(window);
        // That release is sent from inside the press's own handler, where Slint undoes
        // it when the handler returns: the app cancels the press again when the dialog
        // closes (the pointer leaving the window; see where `poll` is used).
        let tx = self.tx.clone();
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let owner = match window.window_handle().window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
                _ => 0,
            };
            // Kept here: if the thread can't start, the dialog counts as cancelled.
            let failed = tx.clone();
            let started = std::thread::Builder::new()
                .name("bubble-colour".into())
                .spawn(move || {
                    let _ = tx.send(choose_colour(rgb, owner));
                });
            if let Err(e) = started {
                bubble_core::log::info(&format!("could not start the Colour dialog: {e}"));
                let _ = failed.send(None);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (rgb, window);
            let _ = tx.send(None);
        }
    }

    pub fn poll(&mut self) -> Option<Picked> {
        let rgb = self.rx.try_recv().ok()?;
        self.open = false;
        Some(Picked { rgb, closed: true })
    }

    /// The Windows dialog is modal to Bubble; it closes itself.
    pub fn close(&mut self) {}
}

/// ChooseColor, with the cart's colour selected and the custom colours kept for the
/// rest of the session.
#[cfg(windows)]
fn choose_colour(rgb: Rgb, owner: isize) -> Option<Rgb> {
    use std::sync::Mutex;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CC_ANYCOLOR, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW,
    };
    static CUSTOM: Mutex<[u32; 16]> = Mutex::new([0x00ff_ffff; 16]);
    let mut custom = CUSTOM.lock().unwrap_or_else(|e| e.into_inner());
    let mut cc: CHOOSECOLORW = unsafe { std::mem::zeroed() };
    cc.lStructSize = std::mem::size_of::<CHOOSECOLORW>() as u32;
    cc.hwndOwner = owner as _;
    // COLORREF is 0x00BBGGRR.
    cc.rgbResult = rgb.0 as u32 | (rgb.1 as u32) << 8 | (rgb.2 as u32) << 16;
    cc.lpCustColors = custom.as_mut_ptr();
    cc.Flags = CC_RGBINIT | CC_FULLOPEN | CC_ANYCOLOR;
    if unsafe { ChooseColorW(&mut cc) } == 0 {
        return None;
    }
    let c = cc.rgbResult;
    Some((
        (c & 0xff) as u8,
        (c >> 8 & 0xff) as u8,
        (c >> 16 & 0xff) as u8,
    ))
}
