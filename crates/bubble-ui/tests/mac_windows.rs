//! macOS: many windows opened and closed compile their shader programs once and leave no
//! memory behind (B-133), and look the same as windows that share nothing. The windows are
//! made and drawn but never shown. A program of its own (`harness = false`), as macOS wants
//! windows on the main thread.
//!
//! What it proves is strict on every Mac: programs compiled once, and the same pixels. A
//! virtual Mac (as in CI) may draw in software, or not be able to make such windows at all,
//! so the same scenes are first drawn in another process with nothing shared, as before the
//! fix. If that fails on a virtual Mac, the fault is not in the sharing: the test says loudly
//! that it proved nothing, and passes. On a real Mac it fails.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use i_slint_backend_winit::{femtovg_draw_profile, let_go_of_kept_graphics, live};
    use slint::platform::WindowEvent;
    use slint::winit_030::winit::event_loop::EventLoop;
    use slint::winit_030::winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
    use slint::winit_030::{EventLoopBuilder, WinitWindowAccessor};
    use slint::{ComponentHandle, PhysicalSize, Rgba8Pixel, SharedPixelBuffer};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    slint::slint! {
        // Something of each kind Bubble draws, so that most programs are used.
        export component Scene inherits Window {
            in property <color> tint: #4080e0;
            in property <bool> gradient;
            in property <string> words: "Tile setup";
            preferred-width: 420px;
            preferred-height: 300px;
            background: gradient ? @linear-gradient(120deg, #003c5a, #c83c5a) : #202020;
            // Then an image: the programs are also first used in another order.
            if gradient: Image {
                x: 60px; y: 200px; width: 48px; height: 48px;
                source: @image-url("../ui/icons/fluent/speaker_2_24_regular.svg");
            }
            Rectangle {
                x: 10px; y: 10px; width: parent.width - 20px; height: 40px;
                border-radius: 8px; border-width: 1px; border-color: white;
                background: @linear-gradient(90deg, tint, black);
            }
            Rectangle {
                x: 10px; y: 60px; width: 60px; height: 60px; border-radius: 30px;
                background: @conic-gradient(tint 0deg, white 180deg, tint 360deg);
            }
            Rectangle {
                x: 80px; y: 60px; width: 60px; height: 60px;
                background: @radial-gradient(circle, white, tint);
                drop-shadow-blur: 9px; drop-shadow-color: tint; drop-shadow-offset-y: 4px;
            }
            Rectangle {
                x: 150px; y: 60px; width: 60px; height: 60px; border-radius: 12px; clip: true;
                Rectangle { x: 20px; y: 20px; width: 80px; height: 80px; background: tint; }
            }
            Rectangle {
                x: 220px; y: 60px; width: 60px; height: 60px; opacity: 0.5;
                Rectangle { width: 40px; height: 40px; x: 0px; y: 0px; background: white; }
                Rectangle { width: 40px; height: 40px; x: 20px; y: 20px; background: tint; }
            }
            Path {
                x: 290px; y: 60px; width: 60px; height: 60px;
                viewbox-width: 10; viewbox-height: 10;
                commands: "M 0 0 L 10 3 L 2 10 L 6 1 Z"; fill: tint; stroke: white; stroke-width: 1px;
            }
            Text { x: 10px; y: 140px; text: words; color: tint; font-size: 24px; }
            Text {
                x: 10px; y: 180px; text: words; font-size: 40px;
                color: @linear-gradient(90deg, white, tint);
            }
            Image {
                x: parent.width - 40px; y: parent.height - 40px; width: 24px; height: 24px;
                source: @image-url("../ui/icons/fluent/speaker_2_24_regular.svg"); colorize: tint;
            }
        }
    }

    type Pixels = SharedPixelBuffer<Rgba8Pixel>;

    /// Bytes in use on the heap: where macOS keeps what it made of the programs.
    fn heap() -> f64 {
        #[repr(C)]
        #[derive(Default)]
        struct Statistics {
            blocks_in_use: u32,
            size_in_use: usize,
            max_size_in_use: usize,
            size_allocated: usize,
        }
        unsafe extern "C" {
            fn malloc_zone_statistics(zone: *mut std::ffi::c_void, stats: *mut Statistics);
        }
        let mut s = Statistics::default();
        // SAFETY: fills in the struct; no zone means all of them.
        unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut s) };
        s.size_in_use as f64
    }

    fn compiled() -> u32 {
        femtovg_draw_profile::programs_compiled()
    }

    /// Lets the event loop go round, for windows made and closed.
    async fn turn() {
        let (send, get) = std::sync::mpsc::channel();
        slint::Timer::single_shot(Duration::from_millis(1), move || send.send(()).unwrap());
        std::future::poll_fn(move |cx| {
            if get.try_recv().is_ok() {
                return std::task::Poll::Ready(());
            }
            let waker = cx.waker().clone();
            slint::Timer::single_shot(Duration::from_millis(1), move || waker.wake());
            std::task::Poll::Pending
        })
        .await;
    }

    /// How a window is to look.
    #[derive(Clone, Copy, Debug)]
    struct Look {
        size: (u32, u32),
        scale: f32,
        tint: (u8, u8, u8),
        words: &'static str,
        /// A background that is a gradient: drawn first, so with another program first.
        gradient: bool,
    }

    const A: Look = Look { size: (840, 600), scale: 2.0, tint: (64, 128, 224), words: "Tile setup", gradient: false };
    const B: Look = Look { size: (500, 410), scale: 1.0, tint: (224, 96, 32), words: "Speed 1.00", gradient: false };
    const C: Look = Look { size: (640, 420), gradient: true, ..A };
    const D: Look = Look { size: (380, 700), scale: 1.0, ..C };

    /// Set in the process that draws with nothing shared.
    static CONTROL: AtomicBool = AtomicBool::new(false);
    /// Goes up as windows are made and drawn: a slow Mac may take its time, a stuck one not.
    static STEPS: AtomicU64 = AtomicU64::new(0);

    /// Whether programs were compiled since there were `made`. With nothing shared they
    /// always are, so there it is not asked.
    #[track_caller]
    fn compiled_since(made: u32, want: bool, what: &str) {
        if !CONTROL.load(Relaxed) {
            let n = compiled() - made;
            assert_eq!(n > 0, want, "{what}: {n} programs compiled");
        }
    }

    /// A window, made but not shown.
    async fn open(look: Look) -> Scene {
        let w = Scene::new().unwrap();
        w.window().winit_window().await.unwrap();
        turn().await;
        set(&w, look).await;
        w
    }

    async fn set(w: &Scene, look: Look) {
        let size = PhysicalSize::new(look.size.0, look.size.1);
        w.window().set_size(size);
        let asked = Instant::now();
        while w.window().size() != size {
            assert!(asked.elapsed().as_secs() < 30, "not resized: {:?}", w.window().size());
            turn().await;
        }
        w.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: look.scale });
        w.window().dispatch_event(WindowEvent::Resized { size: size.to_logical(look.scale) });
        let (r, g, b) = look.tint;
        w.set_tint(slint::Color::from_rgb_u8(r, g, b));
        w.set_words(look.words.into());
        w.set_gradient(look.gradient);
    }

    fn draw(w: &Scene) -> Pixels {
        STEPS.fetch_add(1, Relaxed);
        w.window().take_snapshot().unwrap()
    }

    /// Every window with programs of its own, as before.
    fn share(on: bool) {
        // SAFETY: this program has one thread that reads or sets the environment.
        unsafe {
            match on && !CONTROL.load(Relaxed) {
                true => std::env::remove_var("BUBBLE_TEST_FAIL_GL_SHARE"),
                false => std::env::set_var("BUBBLE_TEST_FAIL_GL_SHARE", "1"),
            }
        }
    }

    #[track_caller]
    fn same(is: &Pixels, alone: &Pixels, what: &str) {
        assert_eq!((is.width(), is.height()), (alone.width(), alone.height()), "{what}");
        let off = is.as_slice().iter().zip(alone.as_slice()).filter(|(a, b)| a != b).count();
        assert_eq!(off, 0, "{what}: {off} pixels differ from the window drawn alone");
    }

    /// A window drawn with nothing else open, and nothing shared.
    async fn alone(look: Look) -> Pixels {
        share(false);
        assert_eq!(live::counts().1, 0, "a window is still open");
        let w = open(look).await;
        let p = draw(&w);
        assert_eq!((p.width(), p.height()), look.size);
        let first = p.as_slice()[0];
        assert!(p.as_slice().iter().filter(|c| **c != first).count() > 1000, "blank: {look:?}");
        // Drawn afresh, it looks the same again: else no comparison means anything.
        let again = open(look).await;
        same(&draw(&again), &p, "the same window made and drawn a second time");
        drop(again);
        drop(w);
        turn().await;
        share(true);
        p
    }

    async fn windows_look_the_same_as_alone() {
        let bigger = Look { size: (1100, 640), ..A };
        // As on a screen of another scale.
        let moved = Look { size: (420, 300), scale: 1.0, ..A };
        let (a, b) = (alone(A).await, alone(B).await);
        let (big, small) = (alone(bigger).await, alone(moved).await);
        let (c, d) = (alone(C).await, alone(D).await);
        assert!(a.as_slice() != b.as_slice());

        let first = open(A).await;
        let second = open(B).await;
        for round in 0..3 {
            same(&draw(&first), &a, &format!("the first window, round {round}"));
            same(&draw(&second), &b, &format!("the second window, round {round}"));
        }
        // Windows that begin with a program another has just used.
        let third = open(C).await;
        let fourth = open(D).await;
        for round in 0..3 {
            same(&draw(&third), &c, &format!("the third window, round {round}"));
            same(&draw(&fourth), &d, &format!("the fourth window, round {round}"));
            same(&draw(&first), &a, &format!("the first again, round {round}"));
        }
        drop((third, fourth));
        turn().await;
        set(&first, bigger).await;
        same(&draw(&first), &big, "a window made larger");
        same(&draw(&second), &b, "the other one meanwhile");
        set(&first, moved).await;
        same(&draw(&first), &small, "a window moved to a screen at 100 %");
        same(&draw(&second), &b, "the other one meanwhile");
        set(&first, A).await;
        same(&draw(&first), &a, "a window moved back");

        // The programs outlive the window that made them.
        let made = compiled();
        drop(first);
        turn().await;
        same(&draw(&second), &b, "a window whose neighbour closed");
        let third = open(A).await;
        same(&draw(&third), &a, "a window opened after the first closed");
        same(&draw(&second), &b, "the one before it");
        compiled_since(made, false, "a window after the first closed");

        // As after drawing failures: the next window has nothing to do with these.
        let_go_of_kept_graphics();
        let fresh = open(A).await;
        same(&draw(&fresh), &a, "a window that starts afresh");
        compiled_since(made, true, "a window that starts afresh");
        same(&draw(&second), &b, "an old window beside it");
        same(&draw(&third), &a, "another old window");
        let made = compiled();
        let joins = open(B).await;
        same(&draw(&joins), &b, "a window sharing with the fresh one");
        compiled_since(made, false, "a window sharing with the fresh one");

        // One that cannot share draws as it always did.
        share(false);
        let own = open(C).await;
        same(&draw(&own), &c, "a window that could not share");
        compiled_since(made, true, "a window that could not share");
        same(&draw(&joins), &b, "the others meanwhile");
        share(true);
        let made = compiled();
        let joins = open(A).await;
        same(&draw(&joins), &a, "a window opened after one that could not share");
        compiled_since(made, false, "a window opened after one that could not share");
    }

    async fn many_windows_compile_once_and_leave_nothing() {
        // The main window, open all along.
        let main = open(B).await;
        let b = draw(&main);
        let tool = open(A).await;
        let a = draw(&tool);
        drop(tool);
        let made = compiled();
        const FIRST: usize = 20;
        let most = if CONTROL.load(Relaxed) { 10 } else { FIRST + 100 };
        let mut before = 0.0;
        let mut opened = 0;
        let start = Instant::now();
        // Fewer if each takes long: the programs are counted from the first window on.
        while opened < most && (opened < 10 || start.elapsed().as_secs() < 60) {
            if opened == FIRST {
                turn().await;
                before = heap();
            }
            opened += 1;
            let w = open(A).await;
            same(&draw(&w), &a, "one of many windows");
            same(&draw(&main), &b, "the main window");
            drop(w);
            turn().await;
        }
        compiled_since(made, false, &format!("{opened} more windows"));
        // Only a real Mac's memory is judged: what a virtual one's or a software driver keeps
        // for a window is not known, and is not Bubble's. The count above holds for all.
        if opened == most && !CONTROL.load(Relaxed) {
            let each = (heap() - before) / (opened - FIRST) as f64 / 1024.0;
            println!("{opened} windows, {each:.0} KB of heap left by each");
            assert!(each < MOST_KB || virtual_mac(), "each window leaves {each:.0} KB");
        } else {
            println!("{opened} windows, memory not measured");
        }

        // With the last window closed they are let go of, and compiled again for the next.
        drop(main);
        turn().await;
        assert_eq!(live::counts().1, 0);
        let w = open(A).await;
        same(&draw(&w), &a, "the first window after all were closed");
        compiled_since(made, true, "the first window after all were closed");
    }

    /// Each window left about 400 KB before (M4), and -60 to 40 KB with the fix.
    const MOST_KB: f64 = 100.0;

    /// Whether somebody is logged in on this Mac's screen (not so over SSH to one nobody
    /// uses): without that no window can be made.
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

    /// Whether this Mac runs inside another computer, as in CI.
    fn virtual_mac() -> bool {
        // Test aid: a real Mac treated as a virtual one.
        if std::env::var_os("BUBBLE_TEST_VIRTUAL_MAC").is_some() {
            return true;
        }
        let mut on: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&on);
        // SAFETY: writes at most `size` bytes into `on`.
        let done = unsafe {
            libc::sysctlbyname(
                c"kern.hv_vmm_present".as_ptr(),
                (&raw mut on).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        done == 0 && on != 0
    }

    /// Whether macOS itself can share a program between two contexts, without Bubble's code
    /// or its libraries. Says what draws.
    fn macos_can_share() -> Result<String, String> {
        use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
        #[link(name = "OpenGL", kind = "framework")]
        unsafe extern "C" {
            fn CGLChoosePixelFormat(wanted: *const c_int, found: *mut *mut c_void, n: *mut c_int) -> c_int;
            fn CGLCreateContext(format: *mut c_void, share: *mut c_void, made: *mut *mut c_void) -> c_int;
            fn CGLSetCurrentContext(context: *mut c_void) -> c_int;
            fn glGetString(name: c_uint) -> *const c_char;
            fn glCreateProgram() -> c_uint;
            fn glIsProgram(program: c_uint) -> u8;
        }
        // As glutin asks: offline renderers allowed, the newest profile there is.
        const OFFLINE: c_int = 96;
        const PROFILE: c_int = 99;
        const RENDERER: c_uint = 0x1F01;
        // SAFETY: plain calls with places for their results; what they make is left to the
        // end of this short process.
        unsafe {
            let mut format = std::ptr::null_mut();
            for profile in [0x4100, 0x3200, 0x1000] {
                let mut n = 0;
                CGLChoosePixelFormat([OFFLINE, PROFILE, profile, 0].as_ptr(), &mut format, &mut n);
                if !format.is_null() {
                    break;
                }
            }
            if format.is_null() {
                return Err("macOS has no OpenGL here".into());
            }
            let (mut one, mut two) = (std::ptr::null_mut(), std::ptr::null_mut());
            let e = CGLCreateContext(format, std::ptr::null_mut(), &mut one);
            if e != 0 || CGLSetCurrentContext(one) != 0 {
                return Err(format!("macOS makes no OpenGL context here (error {e})"));
            }
            let name = glGetString(RENDERER);
            if name.is_null() {
                return Err("the OpenGL context does not work".into());
            }
            let name = CStr::from_ptr(name).to_string_lossy().into_owned();
            let program = glCreateProgram();
            let e = CGLCreateContext(format, one, &mut two);
            if e != 0 || CGLSetCurrentContext(two) != 0 || glIsProgram(program) == 0 {
                return Err(format!("macOS does not share between contexts here (error {e}, {name})"));
            }
            CGLSetCurrentContext(std::ptr::null_mut());
            Ok(name)
        }
    }

    /// The test cannot be done here. A fault on a real Mac; on a virtual one it is said, in
    /// CI as a warning on the run's page.
    fn not_tested(why: &str) {
        assert!(virtual_mac(), "{why}");
        let what = "NOT TESTED on this virtual Mac: windows sharing their shader programs (B-133)";
        println!("{what}: {why}");
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            println!("::warning title=Mac windows not tested::{what}: {why}");
        }
    }

    const CONTROL_ARG: &str = "--nothing-shared";

    pub fn main() {
        // Asked for its tests, as `cargo test -- --list` does.
        if std::env::args().any(|a| a == "--list") {
            return;
        }
        if std::env::args().any(|a| a == CONTROL_ARG) {
            CONTROL.store(true, Relaxed);
            match macos_can_share() {
                Ok(name) => println!("drawn by: {name}"),
                Err(why) => {
                    println!("{why}");
                    std::process::exit(1);
                }
            }
            return draw_all();
        }
        if !has_login_session() {
            // A real one: over SSH, with nobody logged in.
            if !virtual_mac() {
                println!("NOTE: not tested without a login session: windows sharing their programs");
                return;
            }
            return not_tested("nobody is logged in on its screen");
        }
        let control = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(CONTROL_ARG)
            .stderr(std::process::Stdio::inherit())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&control.stdout);
        print!("with nothing shared:\n{said}");
        if !control.status.success() {
            let last = said.lines().last().unwrap_or("no word from it");
            return not_tested(&format!(
                "windows that share nothing fail as well ({}; last: {last})",
                control.status
            ));
        }
        println!("with programs shared:");
        draw_all();
    }

    fn draw_all() {
        // Not in the Dock, and never in front.
        let mut builder: EventLoopBuilder = EventLoop::with_user_event();
        builder
            .with_activation_policy(ActivationPolicy::Prohibited)
            .with_activate_ignoring_other_apps(false);
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("femtovg".into())
            .with_winit_event_loop_builder(builder)
            .select()
            .unwrap();
        // Nothing else says so: the window is waited for.
        let _ = i_slint_backend_winit::LOG_HOOK.set(|text| {
            println!("{text}");
            if text.contains("could not be created") {
                std::process::exit(1);
            }
        });
        std::thread::spawn(|| {
            let mut last = 0;
            loop {
                std::thread::sleep(Duration::from_secs(90));
                let steps = STEPS.load(Relaxed);
                if steps == last {
                    println!("stuck: no window made or drawn for 90 s, after {steps}");
                    std::process::exit(1);
                }
                last = steps;
            }
        });
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let all = done.clone();
        slint::spawn_local(async move {
            windows_look_the_same_as_alone().await;
            println!("windows look the same as alone: ok");
            turn().await;
            many_windows_compile_once_and_leave_nothing().await;
            println!("many windows opened and closed: ok");
            all.set(true);
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        assert!(done.get(), "the event loop ended early");
    }
}
