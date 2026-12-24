// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// CADisplayLink based frame throttle, shared between macOS and the other Apple
// platforms (iOS, etc.). The display link target, the throttle and the tick
// logic are identical; only the way the `CADisplayLink` is obtained differs, so
// that part lives in the platform-specific `try_create` below.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use i_slint_core as corelib;
use i_slint_core::platform::WindowAdapter as _;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::CADisplayLink;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSWindowOcclusionState;

use crate::winitwindowadapter::WinitWindowAdapter;

struct DisplayLinkTargetIvars {
    // Bubble: how often the link has called, for `Watch`.
    ticks: std::cell::Cell<u64>,
    window_adapter: Weak<WinitWindowAdapter>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayLinkTargetIvars]
    struct DisplayLinkTarget;

    unsafe impl NSObjectProtocol for DisplayLinkTarget {}

    impl DisplayLinkTarget {
        #[unsafe(method(tick:))]
        fn tick(&self, display_link: &CADisplayLink) {
            self.ivars().ticks.set(self.ivars().ticks.get().wrapping_add(1));
            let Some(adapter) = self.ivars().window_adapter.upgrade() else {
                // The window is gone, so there is nothing for this display link to drive.
                return;
            };
            corelib::window::WindowInner::from_pub(adapter.window())
                .context()
                .update_timers_and_animations();
            // Call draw() directly rather than request_redraw(), because
            // during modal tracking loops (e.g. context menus) winit's
            // event loop is blocked and would never process RedrawRequested.
            if let Err(e) = adapter.draw() {
                i_slint_core::debug_log!("Error rendering during modal loop: {e}");
                display_link.setPaused(true);
                return;
            }
            if !adapter.window().has_active_animations() && !adapter.pending_redraw() {
                display_link.setPaused(true);
            }
        }
    }
);

impl DisplayLinkTarget {
    fn new(mtm: MainThreadMarker, window_adapter: Weak<WinitWindowAdapter>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DisplayLinkTargetIvars { ticks: Default::default(), window_adapter });
        unsafe { msg_send![super(this), init] }
    }
}

struct CADisplayLinkFrameThrottle {
    // The display link retains its target per Apple docs, so storing both here
    // without a back-reference from target to display link avoids a retain cycle.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    target: Retained<DisplayLinkTarget>,
    // Bubble: shared with `watch`, which may put a new link in its place.
    display_link: Rc<RefCell<Retained<CADisplayLink>>>,
    #[cfg(target_os = "macos")]
    watch: watch::Watch,
}

impl Drop for CADisplayLinkFrameThrottle {
    fn drop(&mut self) {
        self.display_link.borrow().invalidate();
    }
}

impl super::FrameThrottle for CADisplayLinkFrameThrottle {
    fn request_throttled_redraw(&self, winit_window: &winit::window::Window) {
        let link = self.display_link.borrow();
        request_screen_frame_rate(&link, winit_window);
        link.setPaused(false);
        #[cfg(target_os = "macos")]
        self.watch.redraw_requested(&self.target, &self.display_link);
    }
}

/// Bubble (B-129): a window's display link can stop calling for good: one made while the
/// screen was off never called once the screen was on again. The redraw it was asked for
/// then stays pending, no later request does anything, and the window shows its last frame
/// while the app runs on. So while a redraw is pending the link is watched. If it has not
/// called for a while the frame is drawn without it, and if the window is on screen a new
/// link takes its place.
#[cfg(target_os = "macos")]
mod watch {
    use super::*;
    use crate::link_watch::{Look, State};
    use i_slint_core::timers::{Timer, TimerMode};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    pub(super) struct Watch {
        timer: Rc<Timer>,
        state: Rc<RefCell<State>>,
    }

    fn heard(state: &RefCell<State>, ticks: u64) {
        if state.borrow_mut().heard(ticks) {
            crate::draw_failure::log("a window's display link calls again");
        }
    }

    impl Watch {
        pub(super) fn redraw_requested(
            &self,
            target: &Retained<DisplayLinkTarget>,
            link: &Rc<RefCell<Retained<CADisplayLink>>>,
        ) {
            if self.timer.running() {
                return;
            }
            let state = self.state.clone();
            heard(&state, target.ivars().ticks.get());
            let every = state.borrow().first_look();
            let (target, link) = (target.clone(), link.clone());
            let timer = Rc::downgrade(&self.timer);
            self.timer.start(TimerMode::Repeated, every, move || {
                let Some(timer) = timer.upgrade() else { return };
                match look(&state, &target, &link) {
                    Some(next) if next != timer.interval() => timer.set_interval(next),
                    Some(_) => {}
                    None => timer.stop(),
                }
            });
        }
    }

    /// One look at the link: when to look next, or `None` when nothing is pending.
    fn look(
        state: &RefCell<State>,
        target: &Retained<DisplayLinkTarget>,
        link: &RefCell<Retained<CADisplayLink>>,
    ) -> Option<Duration> {
        let adapter = target.ivars().window_adapter.upgrade()?;
        heard(state, target.ivars().ticks.get());
        let hidden =
            matches!(adapter.visibility(), crate::winitwindowadapter::WindowVisibility::Hidden);
        let look = state.borrow_mut().look(hidden, adapter.pending_redraw());
        match look {
            Look::Rest => return None,
            Look::Again(after) => return Some(after),
            Look::Stopped => {}
        }
        let window = adapter.winit_window()?;
        let visible = crate::macos::ns_view(&window)
            .and_then(|v| v.window())
            .is_some_and(|w| w.occlusionState().contains(NSWindowOcclusionState::Visible));
        let stopped = state.borrow_mut().stopped(visible, Instant::now());
        if stopped.new_link {
            let new = new_link(target, &window);
            if stopped.first {
                crate::draw_failure::log(if new.is_some() {
                    "a window's display link stopped calling: drawn without it, and given a new one"
                } else {
                    "a window's display link stopped calling: drawn without it (no new one to be had)"
                });
            }
            if let Some(new) = new {
                new.setPaused(false);
                link.replace(new).invalidate();
            }
        }
        // Through winit, as the timer throttle does: a timer's callback must not draw.
        window.request_redraw();
        Some(stopped.again)
    }
}

/// macOS already drives the link at the display's rate, so there is nothing to ask for.
#[cfg(target_os = "macos")]
fn request_screen_frame_rate(_display_link: &CADisplayLink, _winit_window: &winit::window::Window) {
}

/// Ask for the screen's full refresh rate, which iOS otherwise limits to 60Hz.
///
/// On iPhone the request is granted only when the bundle sets
/// `CADisableMinimumFrameDurationOnPhone`; see the iOS platform guide under `docs/astro`.
/// The minimum leaves the system room to halve the rate when it needs to.
#[cfg(ios_and_friends)]
fn request_screen_frame_rate(display_link: &CADisplayLink, winit_window: &winit::window::Window) {
    use objc2::sel;
    use objc2_quartz_core::CAFrameRateRange;

    // -[CADisplayLink setPreferredFrameRateRange:] is only available on iOS 15.0+,
    // while the platform guide's template still deploys back to 13.0.
    if !display_link.respondsToSelector(sel!(setPreferredFrameRateRange:)) {
        return;
    }

    // Ask on every redraw rather than once at creation, so that a window moving to
    // a screen with a different rate picks the new one up.
    let Some(millihertz) =
        winit_window.current_monitor().and_then(|monitor| monitor.refresh_rate_millihertz())
    else {
        return;
    };
    let max = millihertz as f32 / 1000.;
    // A 60Hz screen has nothing to unlock, and asking would only widen the range
    // downwards, leaving the system free to settle at 30.
    if max <= 60. {
        return;
    }
    display_link.setPreferredFrameRateRange(CAFrameRateRange::new(max / 2., max, max));
}

/// Register `display_link` on the main run loop and wrap it into a throttle that
/// starts out paused (the tick is driven on demand via `request_throttled_redraw`).
fn into_throttle(
    target: Retained<DisplayLinkTarget>,
    display_link: Retained<CADisplayLink>,
) -> Box<dyn super::FrameThrottle> {
    schedule(&display_link);

    Box::new(CADisplayLinkFrameThrottle {
        target,
        display_link: Rc::new(RefCell::new(display_link)),
        #[cfg(target_os = "macos")]
        watch: Default::default(),
    })
}

/// Puts the link on the main run loop, paused.
fn schedule(display_link: &CADisplayLink) {
    // Use NSRunLoopCommonModes so the callback fires during modal tracking loops
    // (context menus, window resize, scrolling, etc.)
    unsafe {
        display_link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
    }

    display_link.setPaused(true);
}

/// Bubble: a new link for the window, on the run loop and paused (`watch`).
#[cfg(target_os = "macos")]
fn new_link(
    target: &Retained<DisplayLinkTarget>,
    winit_window: &winit::window::Window,
) -> Option<Retained<CADisplayLink>> {
    let ns_view = crate::macos::ns_view(winit_window)?;
    let link = unsafe { ns_view.displayLinkWithTarget_selector(target, objc2::sel!(tick:)) };
    schedule(&link);
    Some(link)
}

#[cfg(target_os = "macos")]
pub(super) fn try_create(
    window_adapter: Weak<WinitWindowAdapter>,
    winit_window: &winit::window::Window,
) -> Option<Box<dyn super::FrameThrottle>> {
    use objc2::runtime::AnyClass;
    use objc2::sel;

    // -[NSView displayLinkWithTarget:selector:] is only available on macOS
    // 14.0+. The CADisplayLink class itself is reachable on older macOS via
    // QuartzCore, so check for the selector instead of the class.
    if !AnyClass::get(c"NSView")?.responds_to(sel!(displayLinkWithTarget:selector:)) {
        return None;
    }

    let mtm = MainThreadMarker::new().expect("frame throttle must be created on main thread");

    let ns_view = crate::macos::ns_view(winit_window)?;

    let target = DisplayLinkTarget::new(mtm, window_adapter);
    let display_link = unsafe { ns_view.displayLinkWithTarget_selector(&target, sel!(tick:)) };

    Some(into_throttle(target, display_link))
}

#[cfg(ios_and_friends)]
pub(super) fn try_create(
    window_adapter: Weak<WinitWindowAdapter>,
    _winit_window: &winit::window::Window,
) -> Option<Box<dyn super::FrameThrottle>> {
    use objc2::sel;

    let mtm = MainThreadMarker::new().expect("frame throttle must be created on main thread");

    let target = DisplayLinkTarget::new(mtm, window_adapter);
    let display_link =
        unsafe { CADisplayLink::displayLinkWithTarget_selector(&target, sel!(tick:)) };

    Some(into_throttle(target, display_link))
}
