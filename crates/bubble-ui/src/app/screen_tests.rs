//! The screen back on (B-266), with the app itself on Slint's in-memory windows: nothing is
//! shown. In a process of its own.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bubble_control::Controller;
use bubble_core::Intent;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter};
use slint::{ComponentHandle, Rgb8Pixel};

use super::setup_tests::{app_on, tick_until, wav};
use crate::{awake, own_process};

type Job = Box<dyn FnOnce() + Send>;

/// Windows that say whether they were asked to draw, and an event loop turned by hand.
#[derive(Clone, Default)]
struct Pretend {
    windows: Rc<RefCell<Vec<Rc<MinimalSoftwareWindow>>>>,
    jobs: Arc<Mutex<VecDeque<Job>>>,
}

struct Proxy(Arc<Mutex<VecDeque<Job>>>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, job: Job) -> Result<(), slint::EventLoopError> {
        self.0.lock().unwrap().push_back(job);
        Ok(())
    }
}

impl Platform for Pretend {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        w.set_size(slint::PhysicalSize::new(1000, 700));
        self.windows.borrow_mut().push(w.clone());
        Ok(w)
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.jobs.clone())))
    }
}

impl Pretend {
    fn turn(&self) {
        loop {
            let job = self.jobs.lock().unwrap().pop_front();
            let Some(job) = job else { break };
            job();
        }
        slint::platform::update_timers_and_animations();
    }

    /// Draws the windows that ask for it: whether each did.
    fn draw(&self) -> Vec<bool> {
        let draw = |w: &Rc<MinimalSoftwareWindow>| {
            let size = w.size();
            let width = size.width as usize;
            let mut out = vec![Rgb8Pixel::default(); width * size.height as usize];
            w.draw_if_needed(|r| {
                r.render(&mut out, width);
            })
        };
        self.windows.borrow().iter().map(draw).collect()
    }

    /// Goes on for `time`: how many times each window was drawn.
    fn drawn_in(&self, time: Duration) -> Vec<u32> {
        let mut drawn = vec![0; self.windows.borrow().len()];
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.turn();
            for (n, d) in drawn.iter_mut().zip(self.draw()) {
                *n += u32::from(d);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drawn
    }

    /// Until no window has anything left to draw.
    fn settle(&self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.drawn_in(Duration::from_millis(200)).iter().any(|n| *n > 0) {
            assert!(Instant::now() < until, "the windows never stopped drawing");
        }
    }
}

#[test]
fn every_open_window_is_drawn_again_when_the_screen_comes_back_on() {
    if !own_process::is_here() {
        return;
    }
    let pretend = Pretend::default();
    let (mut app, ui, dir) = app_on(Box::new(pretend.clone()));
    let at = dir.path().join("Show.bubble");
    bubble_project::io::save(&mut Controller::new_project("Show"), &at).unwrap();
    app.started = true;
    app.apply_intents(vec![Intent::Open(at)]);
    tick_until(&mut app, "the session", |a| a.lock().path().is_some() && !a.core.session_loading());
    let file = dir.path().join("a.wav");
    wav(&file, 4800);
    app.apply_intents(vec![Intent::AssignFiles(0, 0, 0, vec![file])]);
    app.core.settle(Duration::from_secs(10));
    let id = app.lock().project().carts().next().expect("the tile").1.cart.id;
    let app = Rc::new(RefCell::new(app));
    app.borrow_mut().me = Rc::downgrade(&app);
    super::wire(&ui, &app);
    ui.show().unwrap();
    app.borrow_mut().open_playout_log();
    app.borrow_mut().open_speed_bar(id);

    for tool in ["Settings", "Tile setup"] {
        if tool == "Settings" {
            app.borrow_mut().open_settings(None);
        } else {
            app.borrow_mut().close_tool(false);
            pretend.windows.borrow_mut().pop();
            app.borrow_mut().open_setup(id);
            assert!(app.borrow().setup.is_some());
        }
        assert_eq!(pretend.windows.borrow().len(), 4, "the main window, log, Speed Bar, {tool}");
        app.borrow_mut().tick();
        pretend.settle();

        // The screen stays on, dims, comes back from that, and goes off: nothing is drawn.
        let off = AtomicBool::new(false);
        for state in [1, 2, 1, 0] {
            awake::screen_event(state, &off);
        }
        assert_eq!(pretend.drawn_in(Duration::from_millis(200)), [0; 4], "{tool}");

        // Back on, while the app is busy: it is not waited for.
        {
            let _busy = app.borrow_mut();
            awake::screen_event(1, &off);
            pretend.turn();
        }
        pretend.turn();
        assert_eq!(pretend.draw(), [true; 4], "at once, with {tool}");
        // And again, should that have been too early for the screen.
        let until = Instant::now() + Duration::from_secs(20);
        let mut again = [0; 4];
        while again.iter().any(|n| *n < 3) {
            assert!(Instant::now() < until, "with {tool}, drawn again only {again:?} times");
            for (n, d) in again.iter_mut().zip(pretend.drawn_in(Duration::from_millis(50))) {
                *n += d;
            }
        }
        // Then no more.
        pretend.settle();
    }
}
