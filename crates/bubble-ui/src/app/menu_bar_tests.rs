//! The Mac's own menu bar while Bubble's menus change (B-137): the real one of a process with
//! no window, read back from the system. macOS draws the app's name bold by a mark in the
//! first menu's title. The weight itself cannot be read, but the mark is lost only when that
//! menu is given a title or is taken out of the bar, and both can be seen.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use bubble_control::Controller;
use bubble_core::Intent;
use bubble_core::menu::Cmd;
use i_slint_backend_winit::MenuBarAlone;
use i_slint_core::InternalToken;
use i_slint_core::window::WindowAdapterInternal;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem};
use slint::platform::software_renderer::{RepaintBufferType, SoftwareRenderer};
use slint::platform::{Platform, Renderer, WindowAdapter};
use slint::private_unstable_api::re_exports::{MenuVTable, VRc};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::App;
use super::setup_tests::{app_on, tick_until};
use crate::{MainWindow, own_process, window};

thread_local! {
    /// The main window's menus, as given to its window for the system's menu bar.
    static MENUS: RefCell<Option<VRc<MenuVTable>>> = const { RefCell::new(None) };
}

/// A window that is never made, on a system with a menu bar of its own.
struct Unmade {
    window: slint::Window,
    renderer: SoftwareRenderer,
}

impl WindowAdapter for Unmade {
    fn window(&self) -> &slint::Window {
        &self.window
    }
    fn size(&self) -> slint::PhysicalSize {
        slint::PhysicalSize::new(1200, 760)
    }
    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
    fn internal(&self, _: InternalToken) -> Option<&dyn WindowAdapterInternal> {
        Some(self)
    }
}

impl WindowAdapterInternal for Unmade {
    fn supports_native_menu_bar(&self) -> bool {
        true
    }
    fn setup_menubar(&self, menus: VRc<MenuVTable>) {
        MENUS.set(Some(menus));
    }
}

struct WithMenuBar;

impl Platform for WithMenuBar {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(Rc::new_cyclic(|me: &Weak<Unmade>| Unmade {
            window: slint::Window::new(me.clone()),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer),
        }))
    }
}

/// An item of the bar, or of a menu in it: which one it is, and how it is.
#[derive(Clone, Debug, PartialEq)]
struct Native {
    item: usize,
    title: String,
    enabled: bool,
    ticked: bool,
}

fn items(menu: &NSMenu, into: &mut Vec<Native>) {
    for item in (0..menu.numberOfItems()).filter_map(|i| menu.itemAtIndex(i)) {
        into.push(Native {
            item: Retained::as_ptr(&item) as usize,
            title: item.title().to_string(),
            enabled: item.isEnabled(),
            ticked: item.state() != 0,
        });
        if let Some(sub) = item.submenu() {
            items(&sub, into);
        }
    }
}

fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    NSApplication::sharedApplication(mtm).mainMenu().expect("no menu bar")
}

struct Bar {
    app: App,
    ui: MainWindow,
    bar: MenuBarAlone,
    mtm: MainThreadMarker,
    _dir: tempfile::TempDir,
    clicked: Rc<RefCell<Vec<i32>>>,
}

impl Bar {
    fn new() -> Self {
        let mtm = MainThreadMarker::new().expect("not the main thread");
        let (mut app, ui, dir) = app_on(Box::new(WithMenuBar));
        let at = dir.path().join("Show.bubble");
        bubble_project::io::save(&mut Controller::new_project("Show"), &at).unwrap();
        app.started = true;
        app.apply_intents(vec![Intent::Open(at)]);
        tick_until(&mut app, "the session", |a| a.lock().path().is_some() && !a.core.session_loading());
        // Opening it made a backup, which has come into the list.
        tick_until(&mut app, "its backup", |a| !a.core.backup_versions.is_empty());
        // Bubble has filled its menus by now, as it has when its window is made.
        let bar = MenuBarAlone::new(MENUS.take().expect("the window was given no menus"));
        // Before Bubble has looked at the bar for the first time.
        let first = main_menu(mtm).itemAtIndex(0).expect("an empty bar");
        first.submenu().unwrap().setTitle(&objc2_foundation::NSString::from_str(MARK));
        let clicked = Rc::new(RefCell::new(Vec::new()));
        let c = clicked.clone();
        ui.on_menu_activated(move |id| c.borrow_mut().push(id));
        let mut b = Bar { app, ui, bar, mtm, _dir: dir, clicked };
        b.versions(&[11, 10]);
        b.settle();
        b
    }

    /// Bubble's menus change, and the bar after them once it may. Bubble looks at the bar at
    /// each update (`patch_app_menu`).
    fn settle(&mut self) {
        self.app.tick();
        self.bar.update();
        self.app.tick();
        std::thread::sleep(Duration::from_millis(120));
        self.bar.update();
        self.app.tick();
    }

    fn versions(&mut self, hours: &[i8]) {
        let version = |h: &i8| (file(*h), jiff::civil::date(2026, 1, 5).at(*h, 0, 0, 0));
        self.app.core.backup_versions = hours.iter().map(version).collect();
    }

    fn first(&self) -> Retained<NSMenuItem> {
        main_menu(self.mtm).itemAtIndex(0).expect("an empty bar")
    }

    fn all(&self) -> Vec<Native> {
        let mut all = Vec::new();
        items(&main_menu(self.mtm), &mut all);
        all
    }

    /// The hours in the bar's backup list, in its order.
    fn backups(&self) -> Vec<String> {
        let hour = |n: &Native| n.title.get(..5).filter(|t| t.ends_with(":00")).map(String::from);
        self.all().iter().filter_map(hour).collect()
    }

    /// What `clicked` was, last.
    fn command(&self) -> Option<Cmd> {
        let id = self.clicked.borrow_mut().pop()?;
        self.app.menu_cmds.get(id as usize).cloned()
    }
}

fn file(hour: i8) -> PathBuf {
    PathBuf::from(format!("made at {hour}"))
}

/// Stands for macOS' mark in the first menu's title: whatever sets a title there wipes it out.
const MARK: &str = "the mark for the bold name";

#[test]
fn the_app_menu_stays_as_it_is_while_bubbles_menus_change() {
    own_process::main_thread::run("the app menu stays");
}

pub fn app_menu_stays() {
    let mut b = Bar::new();
    let start = window::native_menu_bar().unwrap();
    assert_eq!(start.titles.first().unwrap(), "BubbleWorks");
    assert_eq!(start.titles.last().unwrap(), "Window");
    assert!(start.titles.len() > 3 && start.app_menu_first && start.empty.is_empty(), "{start:?}");
    let same = |b: &Bar, what: &str| {
        let now = window::native_menu_bar().unwrap();
        assert_eq!(now.app_item, start.app_item, "{what}: the app menu was replaced");
        assert_eq!(b.first().submenu().unwrap().title().to_string(), MARK, "{what}: bold lost");
        assert_eq!(now.titles, start.titles, "{what}");
        assert!(now.empty.is_empty(), "{what}: {:?}", now.empty);
    };

    // Edit mode: items go on and off and get a mark, each the item it was.
    let before = b.all();
    b.app.edit_mode = !b.app.edit_mode;
    b.app.tick();
    b.bar.update();
    b.app.tick();
    let after = b.all();
    same(&b, "edit mode");
    assert_ne!(before, after, "nothing changed in the bar");
    let which = |v: &[Native]| v.iter().map(|n| n.item).collect::<Vec<_>>();
    assert_eq!(which(&before), which(&after), "items were replaced for a mark");

    // A new backup, as many rows and then one more.
    assert_eq!(b.backups(), ["11:00", "10:00"]);
    b.versions(&[12, 11]);
    b.settle();
    same(&b, "a new backup");
    assert_eq!(b.backups(), ["12:00", "11:00"]);
    b.versions(&[13, 12, 11]);
    b.settle();
    same(&b, "one more backup");
    assert_eq!(b.backups(), ["13:00", "12:00", "11:00"]);

    // Every menu of Bubble's own made again: one gone, then back.
    let menus = b.ui.get_menus();
    let fewer: Vec<_> = menus.iter().skip(1).collect();
    b.ui.set_menus(ModelRc::new(VecModel::from(fewer)));
    b.settle();
    let now = window::native_menu_bar().unwrap();
    assert_eq!(now.titles.len(), start.titles.len() - 1, "{:?}", now.titles);
    assert_eq!((now.app_item, now.app_menu_first), (start.app_item, true), "{:?}", now.titles);
    assert_eq!(now.titles.last().unwrap(), "Window");
    b.ui.set_menus(menus);
    b.settle();
    same(&b, "all menus made again");
}

/// Does something while the main run loop tracks the pointer, as with a menu held open.
fn with_a_menu_held_open(f: impl FnOnce()) {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    let mode = objc2_foundation::NSString::from_str("NSEventTrackingRunLoopMode");
    let f = Rc::new(RefCell::new(Some(f)));
    let (g, done) = (f.clone(), Rc::new(std::cell::Cell::new(false)));
    let d = done.clone();
    let block = RcBlock::new(move |_: *mut AnyObject| {
        if let Some(f) = g.borrow_mut().take() {
            f();
        }
        d.set(true);
    });
    // SAFETY: a timer and the main run loop, on the main thread, with their declared types.
    unsafe {
        let class = |n| AnyClass::get(n).unwrap();
        let timer: Retained<AnyObject> = msg_send![class(c"NSTimer"),
            timerWithTimeInterval: 0.001f64, repeats: false, block: &*block];
        let main: Retained<AnyObject> = msg_send![class(c"NSRunLoop"), mainRunLoop];
        let () = msg_send![&*main, addTimer: &*timer, forMode: &*mode];
        for _ in 0..100 {
            let soon: Retained<AnyObject> =
                msg_send![class(c"NSDate"), dateWithTimeIntervalSinceNow: 0.1f64];
            let _: bool = msg_send![&*main, runMode: &*mode, beforeDate: &*soon];
            if done.get() {
                return;
            }
        }
    }
    panic!("the run loop never ran");
}

#[test]
fn a_menu_held_open_keeps_its_rows_and_a_click_does_what_it_said() {
    own_process::main_thread::run("a menu held open");
}

pub fn held_open() {
    let mut b = Bar::new();
    let title = |b: &Bar, hour: &str| b.all().iter().find(|n| n.title.starts_with(hour)).unwrap().title.clone();
    let (eleven, ten) = (title(&b, "11:00"), title(&b, "10:00"));
    let before = b.all();
    with_a_menu_held_open(|| {
        b.versions(&[12, 11]);
        for _ in 0..4 {
            b.app.tick();
            b.bar.update();
            std::thread::sleep(Duration::from_millis(60));
        }
        assert_eq!(b.all(), before, "the open menu changed");
        // 11:00 is one row down by now, and 10:00 is gone: that click does nothing.
        b.bar.click(&eleven);
        assert_eq!(b.command(), Some(Cmd::RestoreBackup(file(11))));
        b.bar.click(&ten);
        assert_eq!(b.command(), None);
    });
    // Just closed, a click may still be on its way.
    b.bar.update();
    assert_eq!(b.all(), before);
    b.settle();
    assert_eq!(b.backups(), ["12:00", "11:00"]);
}

#[test]
fn the_bar_goes_with_its_window_and_comes_back_with_the_next() {
    own_process::main_thread::run("the bar without its window");
}

/// The main window's graphics failed, and it is made again: macOS must not show the old menus
/// meanwhile, as their items point to what went with the window.
pub fn without_its_window() {
    let b = Bar::new();
    let Bar { app: _app, ui: _ui, bar, mtm, .. } = b;
    let app = NSApplication::sharedApplication(mtm);
    let menus = |app: &NSApplication| app.mainMenu().map(|m| m.numberOfItems());
    assert!(menus(&app).unwrap() > 3);
    // Another bar is up: that one stays.
    let shown = main_menu(mtm);
    let other = NSMenu::new(mtm);
    app.setMainMenu(Some(&other));
    bar.take_down();
    assert_eq!(app.mainMenu(), Some(other));
    app.setMainMenu(Some(&shown));
    bar.take_down();
    // Not none: Slint would then give the next window in front a bar of its own.
    assert_eq!(menus(&app), Some(0), "the old menus are still shown");
    let menus_of_app = bar.let_go();
    let _bar = MenuBarAlone::new(menus_of_app);
    assert!(menus(&app).unwrap() > 3, "the new window has no menus");
}

#[test]
fn the_bar_goes_off_in_place_under_settings() {
    own_process::main_thread::run("the bar under Settings");
}

/// The real bar: what is off is dimmed there too, the app menu's Settings… and About with it,
/// in the same items; macOS' own stay on; and a field typed in has Copy, though no tile is
/// chosen (macOS keeps ⌘C from the window even while its item is off).
pub fn under_settings() {
    let mut b = Bar::new();
    let before = b.all();
    b.app.open_settings(None);
    b.settle();
    let under = b.all();
    let which = |v: &[Native]| v.iter().map(|n| (n.item, n.title.clone())).collect::<Vec<_>>();
    assert_eq!(which(&under), which(&before), "items were replaced");
    let on = |v: &[Native], title: &str| {
        v.iter().find(|n| n.title == title).unwrap_or_else(|| panic!("no {title}")).enabled
    };
    for title in ["Save", "Add Page", "New Session…", "Settings…", "About BubbleWorks", "Stop All Now"] {
        assert!(!on(&under, title), "{title} is on");
    }
    for title in ["Services", "Hide Others", "Minimize"] {
        assert_eq!(on(&under, title), on(&before, title), "{title}");
    }
    assert!(!on(&before, "Copy Tile") && !on(&under, "Copy Tile"));
    let win = b.app.settings.as_ref().unwrap().win.clone_strong();
    window::TEST_KEY.set(Some(std::ptr::from_ref(win.window()) as usize));
    win.global::<crate::TextCommand>().set_typing(true);
    b.settle();
    assert!(on(&b.all(), "Copy Tile"), "no Copy in a field");
    window::TEST_KEY.set(None);
    b.app.close_tool(false);
    b.settle();
    assert_eq!(b.all(), before);

    // Last, as macOS adds items of its own to the Edit menu when the bar is asked about a key.
    b.app.open_settings(None);
    b.settle();
    assert!(!on(&b.all(), "Stop All Now"));
    // ⌘. is in no menu, nor what is sent to a question in its place.
    let period = press(".", ".", NSEventModifierFlags::Command, false);
    let bar = main_menu(b.mtm);
    assert!(!bar.performKeyEquivalent(&period));
    assert!(!bar.performKeyEquivalent(&window::escape(&period).unwrap()));
    // ⌘Q does nothing now, and once Settings has closed it is Bubble's own Quit.
    let quit = Rc::new(std::cell::Cell::new(0));
    let q = quit.clone();
    window::on_quit(move || q.set(q.get() + 1));
    let quits = press_at(12, "q", "q", NSEventModifierFlags::Command, false);
    assert!(bar.performKeyEquivalent(&quits));
    assert_eq!(quit.get(), 0);
    // ⇧⌘A is, and is Stop All Now.
    let mods = NSEventModifierFlags::Command | NSEventModifierFlags::Shift;
    assert!(bar.performKeyEquivalent(&press_at(0, "a", "a", mods, false)));
    b.app.close_tool(false);
    b.settle();
    assert!(main_menu(b.mtm).performKeyEquivalent(&quits));
    assert_eq!(quit.get(), 1);
    b.clicked.borrow_mut().clear();
    b.bar.click("Stop All Now");
    assert_eq!(b.command(), Some(Cmd::StopAllNow));
}

#[test]
fn keys_and_buttons_go_by_the_window_in_front() {
    own_process::main_thread::run("keys and buttons");
}

/// A key press; `chars` and `plain` are what it types with ⌘ and without.
fn press(chars: &str, plain: &str, mods: NSEventModifierFlags, repeat: bool) -> Retained<NSEvent> {
    // The key code of the full stop on a US keyboard.
    press_at(47, chars, plain, mods, repeat)
}

/// The same, for the key at `code`.
fn press_at(code: u16, chars: &str, plain: &str, mods: NSEventModifierFlags, repeat: bool) -> Retained<NSEvent> {
    use objc2_foundation::{NSPoint, NSString};
    let (chars, plain) = (NSString::from_str(chars), NSString::from_str(plain));
    NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        objc2_app_kit::NSEventType::KeyDown, NSPoint::new(0.0, 0.0), mods, 0.0, 0, None, &chars, &plain, repeat, code,
    ).unwrap()
}

/// Which keys are asked about before the menu bar has them, with their repeats, and a title
/// bar turned off and on.
pub fn keys_and_buttons() {
    use NSEventModifierFlags as M;
    use crate::window::{KeyGoes::{self, Cancel, On, Taken, ToWindow}, MenuKey};
    use objc2::MainThreadOnly;
    use objc2_app_kit::{NSBackingStoreType, NSWindow, NSWindowButton, NSWindowStyleMask};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let mtm = MainThreadMarker::new().unwrap();
    let held = std::cell::Cell::new(None);
    let goes = |ev: Retained<NSEvent>, answer: KeyGoes| -> (KeyGoes, Option<MenuKey>) {
        let asked = std::cell::Cell::new(None);
        let goes = window::menu_key_goes(&ev, &held, &|k| {
            asked.set(Some(k));
            answer
        });
        (goes, asked.get())
    };
    let (cmd, shifted) = (M::Command, M::Command | M::Shift);
    assert_eq!(goes(press("w", "w", cmd, false), Taken), (Taken, Some((false, 'w'))));
    // Held on after the window has gone: never left to the menu.
    assert_eq!(goes(press("w", "w", cmd, true), On), (Taken, None));
    assert_eq!(goes(press("d", "d", cmd, false), ToWindow).0, ToWindow);
    assert_eq!(goes(press(".", ".", cmd, false), Cancel).0, Cancel);
    assert_eq!(goes(press(".", ".", cmd, true), On), (Taken, None), "a held key would stop all");
    assert_eq!(goes(press(".", ".", cmd, false), On).0, On);
    assert_eq!(goes(press(".", ".", cmd, true), Taken).0, On);
    // Escape is asked about when pressed alone, and is no menu's: left alone when it is On.
    let esc = |repeat| window::escape(&press("\u{1b}", "\u{1b}", M::empty(), repeat)).unwrap();
    assert_eq!(goes(esc(false), On), (On, Some(window::ESCAPE)));
    assert_eq!(goes(esc(true), Taken), (On, None));
    assert_eq!(goes(esc(false), Taken).0, Taken);
    assert_eq!(goes(esc(true), On), (Taken, None), "held on after the panel has gone");
    assert_eq!(goes(press("a", "a", M::empty(), false), Taken), (On, None));
    let key = |chars, plain, mods| goes(press(chars, plain, mods, false), On).1;
    assert_eq!(key("W", "W", cmd | M::CapsLock), Some((false, 'w')));
    assert_eq!(key("s", "S", shifted), Some((true, 's')));
    // A French keyboard's full stop, a US one's ⇧⌘. (hidden files in a panel), and a
    // Russian one's ⌘W.
    assert_eq!(key(".", ".", shifted), Some((false, '.')));
    assert_eq!(key(".", ">", shifted), Some((true, '.')));
    assert_eq!(key("w", "\u{446}", cmd), Some((false, 'w')));
    assert_eq!(key(".", ".", M::empty()), None);
    assert_eq!(key("w", "w", cmd | M::Option), None);

    // Never shown.
    let _app = NSApplication::sharedApplication(mtm);
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let at = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 200.0));
    // SAFETY: a plain window, kept by us alone.
    let win = unsafe {
        let win = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm), at, style, NSBackingStoreType::Buffered, true,
        );
        win.setReleasedWhenClosed(false);
        win
    };
    let on = |win: &NSWindow| {
        let b = [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton];
        (b.map(|b| win.standardWindowButton(b).unwrap().isEnabled()), win.isMovable())
    };
    assert_eq!(on(&win), ([true; 3], true));
    window::set_title_bar_enabled(&win, false);
    assert_eq!(on(&win), ([false; 3], false));
    window::set_title_bar_enabled(&win, true);
    assert_eq!(on(&win), ([true; 3], true));
}

#[test]
fn command_period_is_a_questions_cancel() {
    own_process::main_thread::run("a question's Cancel");
}

/// The real question asked before quitting, made but never shown: what ⌘. is sent on as
/// presses its Cancel, and nothing else.
pub fn question_cancel() {
    use crate::alerts::{Alert, platform};
    let mtm = MainThreadMarker::new().unwrap();
    let _app = NSApplication::sharedApplication(mtm);
    let alert = Alert {
        title: "Save changes before quitting?".into(),
        buttons: vec!["Save".into(), "Cancel".into(), "Don\u{2019}t Save".into()],
        ..Default::default()
    };
    let a = platform::made(&alert, mtm);
    a.layout();
    let pressed = Rc::new(RefCell::new(Vec::new()));
    let target = Pressed::new(pressed.clone(), mtm);
    for b in a.buttons().iter() {
        // SAFETY: the target answers `pressed:` and outlives the alert.
        unsafe {
            b.setTarget(Some(&target));
            b.setAction(Some(objc2::sel!(pressed:)));
        }
    }
    let period = press(".", ".", NSEventModifierFlags::Command, false);
    window::give_key(&a.window(), &window::escape(&period).unwrap());
    assert_eq!(*pressed.borrow(), ["Cancel"]);
}

objc2::define_class!(
    /// Notes which button was pressed.
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = Rc<RefCell<Vec<String>>>]
    struct Pressed;

    impl Pressed {
        #[unsafe(method(pressed:))]
        fn pressed(&self, button: &objc2_app_kit::NSButton) {
            use objc2::DefinedClass;
            self.ivars().borrow_mut().push(button.title().to_string());
        }
    }
);

impl Pressed {
    fn new(into: Rc<RefCell<Vec<String>>>, mtm: MainThreadMarker) -> Retained<Self> {
        use objc2::MainThreadOnly;
        let this = Self::alloc(mtm).set_ivars(into);
        // SAFETY: NSObject's init, on a freshly allocated object.
        unsafe { objc2::msg_send![super(this), init] }
    }
}
