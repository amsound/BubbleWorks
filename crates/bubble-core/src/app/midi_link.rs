//! MIDI inputs: listing them, opening and closing each port, and the device watch
//! that lets a controller unplugged and plugged back in reconnect by itself.
//!
//! Nothing here waits on a MIDI driver on the interface thread. The ports are listed
//! on a helper thread, and each port is opened, and closed, on a short-lived thread of
//! its own that hands it back as soon as it is done: a driver that hangs on one port
//! then holds only that one, and the others open (and keep working) as usual. A port
//! whose thread has not answered after `GIVE_UP` is given up alone: whatever that
//! thread opens is silenced, it is closed if the thread ever answers, and that port
//! is not tried again until then (at most one call outstanding per port).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use crate::midi::{self, Closing, Heard, Look, MidiInputs, Port, list_ports, reconnect_plan};

use super::Core;

/// A port whose thread (opening or closing it) has not answered after this long is
/// taken as stuck: a driver that never answers.
const GIVE_UP: Duration = Duration::from_secs(30);
/// A MIDI device switched on and listed that could not be opened is tried again after
/// this long, up to `TRIES` tries in all.
const RETRY_AFTER: Duration = Duration::from_secs(3);
const TRIES: u8 = 3;

/// A MIDI port to open, and how far along.
#[derive(Debug, Clone)]
pub(crate) struct MidiTry {
    pub(crate) port: Port,
    /// Opened by the device watch rather than by a Rescan or a switch, and whether the
    /// device was seen before: the log says "reconnected", "connected" or "opened".
    pub(crate) auto: bool,
    pub(crate) seen: bool,
    /// This is try number…
    pub(crate) tries: u8,
    /// Not before.
    pub(crate) due: Instant,
}

/// A port being opened on a thread of its own.
pub(crate) struct Opening {
    pub(crate) ticket: u64,
    pub(crate) what: MidiTry,
    pub(crate) since: Instant,
    /// Cleared to silence whatever the thread opens (cancelled, or given up).
    pub(crate) job: Arc<AtomicBool>,
    /// Given up: the thread has not answered in `GIVE_UP`.
    pub(crate) stuck: bool,
    /// Cancelled because the device went (removed, or no longer listed): never
    /// revived or kept; a fresh opening is made instead.
    pub(crate) gone: bool,
}

/// A port being closed on a thread of its own.
pub(crate) struct ClosingPort {
    pub(crate) ticket: u64,
    pub(crate) port: Port,
    pub(crate) since: Instant,
    /// Said in the log as stuck.
    pub(crate) stuck: bool,
}

/// What a port's thread hands back.
pub(crate) enum PortDone {
    Opened(u64, MidiInputs),
    /// The thread opening it panicked (midir asserts, say mid-replug): nothing opened.
    Panicked(u64),
    Closed(u64),
}

/// A listing for a Rescan: when it began and what it found.
type Listed = (Instant, Result<Vec<Port>, String>);

pub(crate) struct MidiState {
    /// A Rescan's listing on a helper thread, when it began, and whether it was said
    /// in the log to be slow.
    pub(crate) listing: Option<(Receiver<Listed>, Instant, bool)>,
    /// A Rescan was asked for while one was listing: done once that one is back (two
    /// at once fought over the same ports, and one device stayed closed).
    pub(crate) again: bool,
    /// The MIDI inputs listed when last listed, and when that listing began: the
    /// device watch compares what it finds with these.
    pub(crate) listed: (Instant, Vec<Port>),
    /// What the MIDI device watch hears ([`midi::watch_ports`]).
    pub(crate) watch: Option<Receiver<Heard>>,
    /// The newest list from the watch, held while a Rescan is listing.
    pub(crate) heard: Option<(Instant, Vec<Port>)>,
    /// Devices the system said were removed (device key, and when), not yet set
    /// against a list: all are kept, however many lists come meanwhile.
    pub(crate) removed: Vec<(Instant, String)>,
    /// Open ports the last look did not list: closed if the next does not either.
    pub(crate) missed: Vec<Port>,
    /// Devices switched on and listed that could not be opened, to try again.
    pub(crate) retry: Vec<MidiTry>,
    pub(crate) opening: Vec<Opening>,
    pub(crate) closing: Vec<ClosingPort>,
    pub(crate) done_tx: Sender<PortDone>,
    done_rx: Receiver<PortDone>,
    next_ticket: u64,
    /// `GIVE_UP`.
    pub(crate) give_up: Duration,
    /// Added to the clock that times ports and listings against `give_up`: tests move
    /// time on with it instead of waiting.
    pub(crate) skew: Duration,
    /// Lists the MIDI inputs ([`list_ports`]; a fixed list in tests, so they never
    /// depend on, or open, the machine's own devices).
    pub(crate) lister: fn() -> Result<Vec<Port>, String>,
    /// Test aid: pretend MIDI devices, listed in Settings but never opened, switched or
    /// kept in the preferences (BUBBLE_TEST_MIDI_PORTS="Pad,Keys"), to see the rows
    /// with none plugged in.
    pub(crate) pretend: Vec<String>,
    /// Test aid: a port's opening thread panics.
    #[cfg(test)]
    pub(crate) open_panics: bool,
}

/// "Name: " for each port listed or kept: how a device's problems begin.
fn shown_names<'a>(listed: &'a [Port], kept: &'a [Port]) -> impl Iterator<Item = String> + 'a {
    listed.iter().chain(kept).map(|p| format!("{}: ", p.name))
}

/// How long since `since`, by the give-up clock moved on by `skew`.
fn age(skew: Duration, since: Instant) -> Duration {
    (Instant::now() + skew).saturating_duration_since(since)
}

impl MidiState {
    pub(crate) fn new() -> Self {
        let (done_tx, done_rx) = channel();
        MidiState {
            listing: None,
            again: false,
            listed: (Instant::now(), Vec::new()),
            watch: None,
            heard: None,
            removed: Vec::new(),
            missed: Vec::new(),
            retry: Vec::new(),
            opening: Vec::new(),
            closing: Vec::new(),
            done_tx,
            done_rx,
            next_ticket: 0,
            give_up: GIVE_UP,
            skew: Duration::ZERO,
            lister: list_ports,
            pretend: std::env::var("BUBBLE_TEST_MIDI_PORTS")
                .map(|names| {
                    names
                        .split(',')
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            #[cfg(test)]
            open_panics: false,
        }
    }

    /// How long since `since`, by the give-up clock.
    pub(crate) fn age(&self, since: Instant) -> Duration {
        age(self.skew, since)
    }

    fn ticket(&mut self) -> u64 {
        self.next_ticket += 1;
        self.next_ticket
    }

    /// A thread for this port is out (opening it, or closing it).
    /// An opening cancelled because its device went does not hold a fresh one up,
    /// unless it is overdue too (then, as for any stuck call, one at a time).
    fn busy(&self, port: &Port) -> bool {
        self.opening.iter().any(|o| {
            &o.what.port == port && !(o.gone && !o.stuck && self.age(o.since) < self.give_up)
        }) || self.closing.iter().any(|c| &c.port == port)
    }

    /// Openings of a device the system said was removed (`removed`: device keys) are
    /// cancelled as gone, given up ones included: a late answer from them is closed.
    fn cancel_removed(&mut self, removed: &[String]) {
        for o in &mut self.opening {
            if removed.contains(&midi::device_key(&o.what.port.id)) {
                o.job.store(false, Relaxed);
                o.gone = true;
            }
        }
    }
}

impl Core {
    /// Lists the MIDI ports on a helper thread, then opens those switched on and not
    /// open, and closes those gone, each on a thread of its own; `poll_midi` takes the
    /// results. Ports open and still listed are kept, so a Rescan never interrupts a
    /// working controller.
    /// Asked while a listing is under way, it does nothing yet: once that one is back
    /// it runs once more (however often it was asked meanwhile).
    pub fn open_midi(&mut self) {
        if self.midi_state.listing.is_some() {
            self.midi_state.again = true;
            return;
        }
        let (tx, rx) = channel();
        let repaint = self.repaint.clone();
        let lister = self.midi_state.lister;
        let started = std::thread::Builder::new()
            .name("bubble-midi-list".into())
            .spawn(move || {
                let t = Instant::now();
                let _ = tx.send((t, lister()));
                repaint();
            });
        // A thread that cannot start leaves MIDI as it is, said in the status, rather
        // than ending Bubble.
        match started {
            Ok(_) => self.midi_state.listing = Some((rx, Instant::now(), false)),
            Err(e) => {
                crate::log::info(&format!("MIDI not listed: {e}"));
                self.hold_error("MIDI could not be opened", format!("MIDI could not be opened: {e}"));
            }
        }
    }

    /// Saves the preferences and lists and opens MIDI again (Rescan).
    pub fn reopen_midi(&mut self) {
        self.save_prefs();
        self.open_midi();
    }

    /// Settings' switch for device `name`. Off: its ports stop at once (silenced here,
    /// closed on threads of their own), and nothing else is touched. On: its ports
    /// listed open, each on a thread of its own.
    pub fn switch_midi(&mut self, name: &str) {
        let real = self.midi_state.listed.1.iter().any(|p| p.name == name);
        if !real && self.midi_state.pretend.iter().any(|n| n == name) {
            crate::log::info(&format!("MIDI test device {name}: a pretend device, not switched"));
            return;
        }
        let seen = |p: &crate::prefs::Prefs| p.midi_seen.iter().any(|s| s == name);
        // A device never seen shows switched off in Settings (it has not been
        // opened): its switch opens it, and from then on it reconnects by itself.
        if !(self.prefs.midi_on(name) && !seen(&self.prefs)) {
            self.prefs.toggle_midi(name);
        }
        // Switched on (also under the settings from before D-76): seen from now on, so
        // its row shows on and it reconnects by itself.
        if self.prefs.midi_on(name) && !seen(&self.prefs) {
            self.prefs.midi_seen.push(name.to_string());
        }
        self.save_prefs();
        if !self.prefs.midi_on(name) {
            crate::log::info(&format!("MIDI device switched off: {name}"));
            // Its problem no longer stands in the status.
            let about = format!("{name}: ");
            self.midi.errors.retain(|e| !e.starts_with(&about));
            let ports: Vec<Port> =
                self.midi.open_list().into_iter().filter(|p| p.name == name).collect();
            let closing = self.midi.take(&ports);
            self.close_ports(closing);
            for o in &self.midi_state.opening {
                if o.what.port.name == name && !o.stuck {
                    o.job.store(false, Relaxed);
                }
            }
            self.midi_state.retry.retain(|r| r.port.name != name);
        } else {
            crate::log::info(&format!("MIDI device switched on: {name}"));
            let listed = self.midi_state.listed.1.clone();
            // An opening cancelled by switching off a moment ago carries on; one
            // cancelled because its device went is not revived (a fresh one opens).
            for o in &self.midi_state.opening {
                if o.what.port.name == name
                    && !o.stuck
                    && !o.gone
                    && listed.contains(&o.what.port)
                {
                    o.job.store(true, Relaxed);
                }
            }
            for port in listed.into_iter().filter(|p| p.name == name) {
                self.open_port(MidiTry {
                    port,
                    auto: false,
                    seen: true,
                    tries: 1,
                    due: Instant::now(),
                });
            }
        }
    }

    /// A Rescan's listing is under way.
    #[cfg(test)]
    pub(crate) fn midi_busy(&self) -> bool {
        self.midi_state.listing.is_some()
    }

    /// Starts the MIDI device watch, which lets a device that is unplugged and plugged
    /// back in (or switched on after Bubble) reconnect by itself (see `poll_midi`).
    pub fn watch_midi(&mut self) {
        if self.midi_state.watch.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let repaint = self.repaint.clone();
        match midi::watch_ports(tx, move || repaint()) {
            Ok(()) => self.midi_state.watch = Some(rx),
            // Rescan still works: the devices are only not followed.
            Err(e) => crate::log::info(&format!("MIDI device watch not started: {e}")),
        }
    }

    /// The device names Settings lists, from the ports listed. With `note`, they are
    /// noted as seen (a Rescan's list): the device watch only lists them, so a device
    /// nobody has chosen is never taken as seen and opened by itself later.
    fn set_midi_ports(&mut self, ports: &[Port], note: bool) {
        let mut names: Vec<String> = ports.iter().map(|p| p.name.clone()).collect();
        if note && self.prefs.note_midi_ports(&names) {
            self.save_prefs();
        }
        // Test aid: pretend devices, added after the devices are noted, so never kept
        // as seen.
        names.extend(self.midi_state.pretend.iter().cloned());
        self.midi_ports = names;
    }

    /// Takes a Rescan's listing, ports opened and closed, and what the device watch
    /// heard; gives up ports stuck in their driver; tries again those that failed
    /// (call every refresh).
    pub fn poll_midi(&mut self) {
        self.take_midi_listed();
        self.take_ports_done();
        self.give_up_stuck_ports();
        if let Some(rx) = &self.midi_state.watch {
            loop {
                match rx.try_recv() {
                    Ok(Heard::List(at, ports)) => self.midi_state.heard = Some((at, ports)),
                    Ok(Heard::Removed(at, key)) => self.midi_state.removed.push((at, key)),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        crate::log::info("MIDI device watch stopped");
                        self.midi_state.watch = None;
                        break;
                    }
                }
            }
        }
        // While a Rescan is listing the watch's list waits: it is compared once that
        // is back. A listing out longer than `give_up` (a hung driver) holds nothing:
        // the watch's own lists carry on reconnecting, and fill Settings if start-up's
        // listing never came back.
        let listing_waits = self
            .midi_state
            .listing
            .as_ref()
            .is_some_and(|(_, since, _)| self.midi_state.age(*since) < self.midi_state.give_up);
        if !listing_waits
            && let Some((at, ports)) = self.midi_state.heard.take()
        {
            self.midi_heard_list(at, ports);
        }
        self.retry_midi();
    }

    fn take_midi_listed(&mut self) {
        let (skew, give_up) = (self.midi_state.skew, self.midi_state.give_up);
        let Some((rx, since, slow_said)) = &mut self.midi_state.listing else {
            return;
        };
        match rx.try_recv() {
            Ok((t, found)) => {
                self.midi_state.listing = None;
                match found {
                    // Overtaken by the watch's newer lists while it hung: not used.
                    Ok(ports) if t < self.midi_state.listed.0 => {
                        crate::log::info(&format!(
                            "MIDI listing came back after {:.0} s, older than the device \
                             watch's: not used (Rescan to list again)",
                            t.elapsed().as_secs_f32()
                        ));
                        drop(ports);
                    }
                    Ok(ports) => {
                        crate::log::info(&format!(
                            "MIDI listed in {:.2} s: {} port(s)",
                            t.elapsed().as_secs_f32(),
                            ports.len()
                        ));
                        self.midi_rescanned(t, ports);
                    }
                    Err(e) => {
                        crate::log::info(&format!("MIDI unavailable: {e}"));
                        self.midi.errors.push(format!("MIDI unavailable: {e}"));
                    }
                }
                if std::mem::take(&mut self.midi_state.again) {
                    self.open_midi();
                }
            }
            Err(TryRecvError::Empty) => {
                // A listing is one call into the driver: nothing to give up but the
                // wait, and a fresh one would hang the same way. Said once.
                if !*slow_said && age(skew, *since) > give_up {
                    *slow_said = true;
                    crate::log::info(&format!(
                        "MIDI listing has taken over {} s (the driver is not answering); \
                         still waiting",
                        give_up.as_secs()
                    ));
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.midi_state.listing = None;
                if std::mem::take(&mut self.midi_state.again) {
                    self.open_midi();
                }
            }
        }
    }

    /// A Rescan's list, begun at `t`: ports open and listed are kept; those not listed
    /// at two looks in a row, or whose device the system said was removed, close; those listed, switched on
    /// and not open open (a device removed and listed again reopens). Devices that
    /// failed to open get their tries afresh.
    fn midi_rescanned(&mut self, t: Instant, ports: Vec<Port>) {
        let (removed, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.midi_state.removed)
            .into_iter()
            .partition(|(at, _)| *at <= t);
        self.midi_state.removed = later;
        let removed: Vec<String> = removed.into_iter().map(|(_, k)| k).collect();
        let mut open = self.midi.open_list();
        open.extend(
            self.midi_state
                .opening
                .iter()
                .filter(|o| o.job.load(Relaxed))
                .map(|o| o.what.port.clone()),
        );
        // Openings of removed devices are cancelled (after they counted as open above,
        // so one listed again is reopened afresh by the plan).
        self.midi_state.cancel_removed(&removed);
        // As a look with nothing before it: all that is listed and on opens. A working
        // port this listing misses is kept until a second look misses it too (WinMM
        // lists by number), unless the system said its device was removed.
        let missed = self.midi_state.missed.clone();
        let plan = reconnect_plan(
            &Look {
                before: &[],
                now: &ports,
                open: &open,
                missed: &missed,
                removed: &removed,
            },
            |n| self.prefs.midi_on(n),
            // Rescan is the operator's: it opens new devices too.
            |_| true,
        );
        for p in &plan.close {
            if plan.open.contains(p) {
                crate::log::info(&format!("MIDI device removed and back: {}, reopening", p.name));
            } else {
                crate::log::info(&format!("MIDI device not listed: {}, closed", p.name));
            }
        }
        // Settings lists what was found, and the ports missed but kept open.
        let mut shown = ports.clone();
        shown.extend(plan.missed.iter().cloned());
        self.set_midi_ports(&shown, true);
        // A listing that worked: earlier problems are history (the opens below say
        // anew what still fails).
        self.midi.errors.clear();
        for p in plan.missed.iter().filter(|p| !self.midi_state.missed.contains(p)) {
            crate::log::info(&format!(
                "MIDI device {} not listed by Rescan: kept open until the next look",
                p.name
            ));
        }
        self.midi_state.missed = plan.missed.clone();
        self.midi_state.retry.clear();
        self.midi_state.listed = (t, ports);
        let closing = self.midi.take(&plan.close);
        self.close_ports(closing);
        for o in &mut self.midi_state.opening {
            if plan.close.contains(&o.what.port) && !o.stuck {
                o.job.store(false, Relaxed);
                o.gone = true;
            }
        }
        for port in plan.open {
            self.open_port(MidiTry {
                port,
                auto: false,
                seen: true,
                tries: 1,
                due: Instant::now(),
            });
        }
    }

    /// Opens a port on a thread of its own, unless it is open or being opened. One
    /// whose thread is still out (being closed, or an opening that was cancelled or
    /// given up) waits for it: tried again once that is back.
    fn open_port(&mut self, what: MidiTry) {
        let open = self.midi.open_list();
        if open.contains(&what.port)
            || self
                .midi_state
                .opening
                .iter()
                .any(|o| o.what.port == what.port && o.job.load(Relaxed))
        {
            return;
        }
        if self.midi_state.busy(&what.port) {
            if !self.midi_state.retry.iter().any(|r| r.port == what.port) {
                self.midi_state.retry.push(what);
            }
            return;
        }
        let ticket = self.midi_state.ticket();
        let job = Arc::new(AtomicBool::new(true));
        let mut more = MidiInputs::alongside(&self.midi);
        let (ctrl, repaint) = (self.ctrl.clone(), self.repaint.clone());
        let (live, tx, port) = (job.clone(), self.midi_state.done_tx.clone(), what.port.clone());
        #[cfg(test)]
        let panics = self.midi_state.open_panics;
        let started = std::thread::Builder::new()
            .name("bubble-midi-port".into())
            .spawn(move || {
                let r = repaint.clone();
                // A panic must still answer, or the port would wait for this thread
                // for the rest of the run.
                let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if panics {
                        panic!("test: a MIDI port's opening panics");
                    }
                    more.add(&ctrl, std::slice::from_ref(&port), &live, move || r());
                    more
                }));
                let done = match opened {
                    Ok(more) => PortDone::Opened(ticket, more),
                    Err(_) => PortDone::Panicked(ticket),
                };
                // Nobody to take it (Bubble closing): closed here.
                if let Err(late) = tx.send(done) {
                    drop(late);
                }
                repaint();
            });
        match started {
            Ok(_) => self.midi_state.opening.push(Opening {
                ticket,
                what,
                since: Instant::now(),
                job,
                stuck: false,
                gone: false,
            }),
            Err(e) => {
                crate::log::info(&format!("MIDI device {} not opened: {e}", what.port.name));
                self.midi_failed(what);
            }
        }
    }

    /// Closes ports, each on a thread of its own (they are silent already).
    fn close_ports(&mut self, ports: Closing) {
        for (port, one) in ports.split() {
            let ticket = self.midi_state.ticket();
            let tx = self.midi_state.done_tx.clone();
            let started = std::thread::Builder::new()
                .name("bubble-midi-close".into())
                .spawn(move || {
                    // A panic closing it still answers, so the port can open again.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(one)))
                        .is_err()
                    {
                        crate::log::info("a MIDI port panicked closing; taken as closed");
                    }
                    let _ = tx.send(PortDone::Closed(ticket));
                });
            // A thread that cannot start closes it here instead (rare).
            if started.is_ok() {
                self.midi_state.closing.push(ClosingPort {
                    ticket,
                    port,
                    since: Instant::now(),
                    stuck: false,
                });
            }
        }
    }

    /// A port that could not be opened: tried again shortly, `TRIES` tries in all.
    fn midi_failed(&mut self, what: MidiTry) {
        let name = &what.port.name;
        if what.tries < TRIES {
            crate::log::info(&format!(
                "MIDI device {name} could not be opened (try {} of {TRIES}): trying again \
                 in {} s",
                what.tries,
                RETRY_AFTER.as_secs()
            ));
            self.midi_state.retry.push(MidiTry {
                tries: what.tries + 1,
                due: Instant::now() + RETRY_AFTER,
                ..what
            });
        } else {
            crate::log::info(&format!(
                "MIDI device {name} is plugged in but could not be opened in {TRIES} tries: \
                 Rescan to try again"
            ));
        }
    }

    /// Takes what the ports' threads hand back.
    fn take_ports_done(&mut self) {
        while let Ok(done) = self.midi_state.done_rx.try_recv() {
            match done {
                PortDone::Closed(ticket) => {
                    if let Some(i) = self.midi_state.closing.iter().position(|c| c.ticket == ticket)
                    {
                        let c = self.midi_state.closing.remove(i);
                        if c.stuck {
                            crate::log::info(&format!("MIDI device {} closed at last", c.port.name));
                        }
                    }
                }
                PortDone::Panicked(ticket) => {
                    let Some(i) = self.midi_state.opening.iter().position(|o| o.ticket == ticket)
                    else {
                        continue;
                    };
                    let o = self.midi_state.opening.remove(i);
                    crate::log::info(&format!(
                        "MIDI device {}: opening failed (a panic in the MIDI library, not a \
                         hang)",
                        o.what.port.name
                    ));
                    if o.job.load(Relaxed) {
                        self.midi_failed(o.what);
                    } else if o.stuck {
                        self.midi_state.retry.push(MidiTry {
                            tries: 1,
                            due: Instant::now(),
                            ..o.what
                        });
                    }
                }
                PortDone::Opened(ticket, mut more) => {
                    let Some(i) = self.midi_state.opening.iter().position(|o| o.ticket == ticket)
                    else {
                        let all = more.take_all();
                        self.close_ports(all);
                        continue;
                    };
                    let o = self.midi_state.opening.remove(i);
                    if self.keep_late(&o) && more.open_list().contains(&o.what.port) {
                        // A driver that always takes this long: nothing else could have
                        // opened the port meanwhile, and no removal was heard, so the
                        // late connection is good.
                        o.job.store(true, Relaxed);
                        crate::log::info(&format!(
                            "MIDI device {} opened at last, after {:.0} s",
                            o.what.port.name,
                            o.since.elapsed().as_secs_f32()
                        ));
                        self.midi.absorb(more, std::slice::from_ref(&o.what.port));
                        continue;
                    }
                    if !o.job.load(Relaxed) {
                        // Cancelled, or given up as stuck: closed, never used.
                        if o.stuck {
                            crate::log::info(&format!(
                                "MIDI device {} answered after {:.0} s, too late: closed",
                                o.what.port.name,
                                o.since.elapsed().as_secs_f32()
                            ));
                            // Free again: tried afresh if it is still wanted.
                            self.midi_state.retry.push(MidiTry {
                                tries: 1,
                                due: Instant::now(),
                                ..o.what
                            });
                        }
                        let all = more.take_all();
                        self.close_ports(all);
                        continue;
                    }
                    for e in &more.errors {
                        crate::log::info(&format!("MIDI problem: {e}"));
                    }
                    let opened = more.open_list().contains(&o.what.port);
                    self.midi.absorb(more, std::slice::from_ref(&o.what.port));
                    if opened {
                        let how = match (o.what.auto, o.what.seen) {
                            (false, _) => "opened",
                            (true, true) => "reconnected",
                            (true, false) => "connected",
                        };
                        crate::log::info(&format!("MIDI device {how}: {}", o.what.port.name));
                    } else {
                        self.midi_failed(o.what);
                    }
                }
            }
        }
    }

    /// Whether a given-up opening that answers at last is kept: its device not removed
    /// meanwhile, still listed and switched on, and the port not open or being opened
    /// otherwise.
    pub(crate) fn keep_late(&self, o: &Opening) -> bool {
        let port = &o.what.port;
        o.stuck
            && !o.gone
            && self.midi_state.listed.1.contains(port)
            && self.prefs.midi_on(&port.name)
            && !self.midi.open_list().contains(port)
            && !self
                .midi_state
                .opening
                .iter()
                .any(|p| p.ticket != o.ticket && &p.what.port == port && p.job.load(Relaxed))
    }

    /// Gives up each port whose thread has been out longer than `give_up`, alone: the
    /// ports open, and those opening on time, carry on. The clock is each port's own,
    /// so a slow machine opening many ports is not taken as stuck.
    fn give_up_stuck_ports(&mut self) {
        let give_up = self.midi_state.give_up;
        let ages: Vec<Duration> =
            self.midi_state.opening.iter().map(|o| self.midi_state.age(o.since)).collect();
        for (o, age) in self.midi_state.opening.iter_mut().zip(ages) {
            if !o.stuck && o.job.load(Relaxed) && age >= give_up {
                o.stuck = true;
                o.job.store(false, Relaxed);
                crate::log::info(&format!(
                    "MIDI device {} has not opened in {} s (the driver is not answering): \
                     given up; the other devices carry on",
                    o.what.port.name,
                    give_up.as_secs()
                ));
            }
        }
        let ages: Vec<Duration> =
            self.midi_state.closing.iter().map(|c| self.midi_state.age(c.since)).collect();
        for (c, age) in self.midi_state.closing.iter_mut().zip(ages) {
            if !c.stuck && age >= give_up {
                c.stuck = true;
                crate::log::info(&format!(
                    "MIDI device {} has not closed in {} s (the driver is not answering); \
                     it opens again once it has",
                    c.port.name,
                    give_up.as_secs()
                ));
            }
        }
    }

    /// A list of MIDI inputs from the device watch, whose listing began `at`, set
    /// against the one before and the removals heard: devices gone are closed and
    /// devices back are opened. A port open and still listed is left alone unless the
    /// system said its device was removed (unplugged and back between two looks); one
    /// missing from a single look is kept open until the next.
    pub(crate) fn midi_heard_list(&mut self, at: Instant, ports: Vec<Port>) {
        // Listed before the last Rescan listed: that one is newer.
        if at < self.midi_state.listed.0 {
            return;
        }
        // Removals heard after this listing began wait for the next list.
        let (removed, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.midi_state.removed)
            .into_iter()
            .partition(|(t, _)| *t <= at);
        self.midi_state.removed = later;
        let removed: Vec<String> = removed.into_iter().map(|(_, k)| k).collect();
        // Ports being opened count as open: never opened twice.
        let mut open = self.midi.open_list();
        open.extend(
            self.midi_state
                .opening
                .iter()
                .filter(|o| o.job.load(Relaxed))
                .map(|o| o.what.port.clone()),
        );
        // Openings of removed devices are cancelled (after they counted as open above,
        // so one listed again is reopened afresh by the plan).
        self.midi_state.cancel_removed(&removed);
        let plan = reconnect_plan(
            &Look {
                before: &self.midi_state.listed.1,
                now: &ports,
                open: &open,
                missed: &self.midi_state.missed,
                removed: &removed,
            },
            |n| self.prefs.midi_on(n),
            |n| self.prefs.midi_seen.iter().any(|s| s == n),
        );
        for p in plan.missed.iter().filter(|p| !self.midi_state.missed.contains(p)) {
            crate::log::info(&format!(
                "MIDI device {} not listed by one look: kept open until the next",
                p.name
            ));
        }
        for p in &plan.close {
            if plan.open.contains(p) {
                crate::log::info(&format!(
                    "MIDI device unplugged and back: {} ({}), reopening",
                    p.name, p.id
                ));
            } else {
                crate::log::info(&format!("MIDI device lost: {} ({})", p.name, p.id));
            }
        }
        for p in plan.gone.iter().filter(|p| !open.contains(p)) {
            if self.prefs.midi_on(&p.name) {
                crate::log::info(&format!("MIDI device gone (it was not open): {}", p.name));
            } else {
                crate::log::info(&format!("MIDI device gone (switched off): {}", p.name));
            }
        }
        for p in plan.came.iter().filter(|p| !self.prefs.midi_on(&p.name)) {
            crate::log::info(&format!("MIDI device found (switched off): {}", p.name));
        }
        for p in &plan.new {
            crate::log::info(&format!("new MIDI device found: {} (opens on Rescan)", p.name));
        }
        // Before the list is noted: a device seen before is reconnected, not new.
        let opening: Vec<MidiTry> = plan
            .open
            .iter()
            .map(|p| MidiTry {
                port: p.clone(),
                auto: true,
                seen: self.prefs.midi_seen.contains(&p.name),
                tries: 1,
                due: Instant::now(),
            })
            .collect();
        // A device to try again that is no longer listed waits to come back instead.
        self.midi_state
            .retry
            .retain(|r| ports.contains(&r.port) && !plan.open.contains(&r.port));
        // MIDI works (the watch listed), and a device no longer listed has no problem
        // to show: only problems of devices listed stay in the status.
        self.midi.errors.retain(|e| shown_names(&ports, &plan.missed).any(|n| e.starts_with(&n)));
        // Settings lists what this look found, and the ports it missed but kept open.
        let mut shown = ports.clone();
        shown.extend(plan.missed.iter().cloned());
        self.set_midi_ports(&shown, false);
        self.midi_state.listed = (at, ports);
        self.midi_state.missed = plan.missed;
        // Dead connections: those open close (silent at once), those still opening
        // are cancelled (closed when their thread answers).
        let closing = self.midi.take(&plan.close);
        self.close_ports(closing);
        for o in &mut self.midi_state.opening {
            if plan.close.contains(&o.what.port) && !o.stuck {
                o.job.store(false, Relaxed);
                o.gone = true;
            }
        }
        for what in opening {
            self.open_port(what);
        }
    }

    /// Tries again, once due, devices that could not be opened (or waited for their
    /// port's thread): those still listed, switched on and not open.
    fn retry_midi(&mut self) {
        let now = Instant::now();
        if !self.midi_state.retry.iter().any(|r| r.due <= now) {
            return;
        }
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.midi_state.retry)
            .into_iter()
            .partition(|r| r.due <= now);
        self.midi_state.retry = wait;
        for r in due {
            if !self.midi_state.listed.1.contains(&r.port) || !self.prefs.midi_on(&r.port.name) {
                continue;
            }
            if self.midi_state.busy(&r.port) {
                // Its thread is still out: wait for it, without spending a try.
                self.midi_state.retry.push(r);
                continue;
            }
            self.open_port(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::core;
    use super::*;

    fn pad() -> Port {
        Port {
            name: "Pad".into(),
            id: "test-pad".into(),
        }
    }

    fn keys() -> Port {
        Port {
            name: "Keys".into(),
            id: "test-keys".into(),
        }
    }

    /// Waits, polling, until `done` holds.
    fn settle(core: &mut Core, what: &str, done: impl Fn(&Core) -> bool) {
        let t = Instant::now();
        while !done(core) {
            assert!(t.elapsed() < Duration::from_secs(20), "{what}");
            core.poll_midi();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A Core whose MIDI lists nothing: tests never touch the machine's own devices.
    fn quiet_core() -> (Core, tempfile::TempDir) {
        let (mut core, dir) = core();
        core.midi_state.lister = || Ok(Vec::new());
        (core, dir)
    }

    /// A port being opened by a thread that never answers (a hung driver), begun `ago`
    /// by the give-up clock (which the test moves on with `skew`).
    fn hung(core: &mut Core, port: Port, ago: Duration) -> (u64, Arc<AtomicBool>) {
        let since = Instant::now() + core.midi_state.skew - ago;
        let ticket = core.midi_state.ticket();
        let job = Arc::new(AtomicBool::new(true));
        core.midi_state.opening.push(Opening {
            ticket,
            what: MidiTry {
                port,
                auto: true,
                seen: true,
                tries: 1,
                due: Instant::now(),
            },
            since,
            job: job.clone(),
            stuck: false,
            gone: false,
        });
        (ticket, job)
    }

    #[test]
    fn midi_asked_to_open_again_mid_open_waits_for_the_first() {
        let (mut core, _dir) = quiet_core();
        settle(&mut core, "MIDI never finished listing", |c| !c.midi_busy());
        core.open_midi();
        let first = core.midi_busy();
        core.open_midi();
        // The second waits: one listing at a time.
        assert!(first && core.midi_state.again);
        // Once the first is back the second starts, and then finishes too.
        settle(&mut core, "the second listing never ran", |c| {
            !c.midi_state.again && !c.midi_busy()
        });
    }

    #[test]
    fn a_midi_list_from_before_the_last_rescan_is_ignored() {
        let (mut core, _dir) = quiet_core();
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        // As if a Rescan had listed Pad.
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        core.midi_ports = vec!["Pad".into()];
        // A look that began before that Rescan did, finding nothing: stale.
        core.midi_heard_list(before, vec![]);
        assert_eq!(core.midi_state.listed.1, vec![pad()]);
        assert_eq!(core.midi_ports, vec!["Pad".to_string()]);
        // A newer look that finds Pad gone: its row shows it not connected.
        core.midi_heard_list(Instant::now(), vec![]);
        assert!(core.midi_state.listed.1.is_empty() && core.midi_ports.is_empty());
        assert!(core.midi_state.opening.is_empty() && core.midi_state.closing.is_empty());
    }

    #[test]
    fn what_the_watch_hears_mid_rescan_waits_and_none_of_it_is_lost() {
        let (mut core, _dir) = quiet_core();
        // A Rescan listing, slowly.
        let (list_tx, list_rx) = channel();
        core.midi_state.listing = Some((list_rx, Instant::now(), false));
        let (watch_tx, watch_rx) = channel();
        core.midi_state.watch = Some(watch_rx);
        // A removal (a quick replug), then two lists.
        watch_tx.send(Heard::Removed(Instant::now(), "test-pad".into())).unwrap();
        watch_tx.send(Heard::List(Instant::now(), vec![])).unwrap();
        watch_tx.send(Heard::List(Instant::now(), vec![pad()])).unwrap();
        core.poll_midi();
        assert!(core.midi_state.heard.is_some() && core.midi_ports.is_empty());
        assert_eq!(core.midi_state.removed.len(), 1);
        // A Rescan meanwhile waits as well.
        core.open_midi();
        assert!(core.midi_state.again);
        list_tx.send((Instant::now(), Ok(vec![]))).unwrap();
        core.poll_midi();
        // The first is back: the second starts, and the heard list waits for it.
        assert!(core.midi_busy() && !core.midi_state.again);
        settle(&mut core, "MIDI never settled", |c| {
            !c.midi_busy() && c.midi_state.heard.is_none()
        });
        // The list was heard before the Rescan listed: the Rescan's own list stands.
        assert!(!core.midi_state.listed.1.contains(&pad()));
    }

    #[test]
    fn a_midi_device_that_will_not_open_is_tried_three_times_in_all() {
        let (mut core, _dir) = quiet_core();
        core.prefs.midi_seen.push("Pad".into());
        core.midi_heard_list(Instant::now(), vec![pad()]);
        // Pad is on and seen before: opened on a thread of its own.
        assert_eq!(core.midi_state.opening.len(), 1);
        assert_eq!(core.midi_ports, vec!["Pad".to_string()]);
        let mut tries = vec![core.midi_state.opening[0].what.tries];
        loop {
            settle(&mut core, "the try never finished", |c| c.midi_state.opening.is_empty());
            // No such device really: nothing opened.
            assert!(core.midi.open_list().is_empty());
            if core.midi_state.retry.is_empty() {
                break;
            }
            // Not tried again at every look, only once due.
            core.midi_heard_list(Instant::now(), vec![pad()]);
            assert!(core.midi_state.opening.is_empty());
            core.midi_state.retry[0].due = Instant::now();
            core.poll_midi();
            assert_eq!(core.midi_state.opening.len(), 1, "the retry did not start");
            tries.push(core.midi_state.opening[0].what.tries);
        }
        assert_eq!(tries, vec![1, 2, 3]);
    }

    #[test]
    fn a_midi_device_to_retry_that_has_gone_is_not_tried() {
        let (mut core, _dir) = quiet_core();
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        core.midi_state.retry.push(MidiTry {
            port: pad(),
            auto: true,
            seen: true,
            tries: 2,
            due: Instant::now() + Duration::from_secs(60),
        });
        core.midi_heard_list(Instant::now(), vec![]);
        assert!(core.midi_state.retry.is_empty());
    }

    #[test]
    fn a_new_midi_device_is_listed_but_waits_for_rescan_or_its_switch() {
        let (mut core, _dir) = quiet_core();
        core.prefs.midi_seen.retain(|n| n != "Pad");
        core.midi_heard_list(Instant::now(), vec![pad()]);
        assert!(core.midi_state.opening.is_empty(), "a new device opened by itself");
        assert_eq!(core.midi_ports, vec!["Pad".to_string()]);
        assert!(!core.prefs.midi_seen.contains(&"Pad".to_string()));
        // Its row shows it switched off; its switch opens it.
        assert_eq!(core.prefs.midi_rows(&core.midi_ports)[0], ("Pad".into(), false, true));
        core.switch_midi("Pad");
        assert!(core.prefs.midi_on("Pad") && core.prefs.midi_seen.contains(&"Pad".to_string()));
        assert_eq!(core.midi_state.opening.len(), 1);
    }

    #[test]
    fn a_port_whose_opening_panics_is_freed_and_tried_again() {
        let (mut core, _dir) = quiet_core();
        core.prefs.midi_seen.push("Pad".into());
        core.midi_state.open_panics = true;
        core.midi_heard_list(Instant::now(), vec![pad()]);
        assert_eq!(core.midi_state.opening.len(), 1);
        settle(&mut core, "the panicking thread never answered", |c| {
            c.midi_state.opening.is_empty()
        });
        // Freed, not left waiting as if the driver hung: tried again as usual.
        assert_eq!(core.midi_state.retry.len(), 1);
        assert_eq!(core.midi_state.retry[0].tries, 2);
        core.midi_state.open_panics = false;
        core.midi_state.retry[0].due = Instant::now();
        core.poll_midi();
        assert_eq!(core.midi_state.opening.len(), 1, "the retry did not start");
    }

    #[test]
    fn a_hung_listing_does_not_hold_the_watch() {
        let (mut core, _dir) = quiet_core();
        core.prefs.midi_seen.push("Pad".into());
        // Start-up's listing, never answering.
        let (_list_tx, list_rx) = channel();
        core.midi_state.listing = Some((list_rx, Instant::now(), false));
        let (watch_tx, watch_rx) = channel();
        core.midi_state.watch = Some(watch_rx);
        watch_tx.send(Heard::List(Instant::now(), vec![pad()])).unwrap();
        core.poll_midi();
        // Fresh: the watch's list waits for it.
        assert!(core.midi_state.heard.is_some() && core.midi_ports.is_empty());
        // Out past the give-up time: the watch's lists carry on without it.
        core.midi_state.skew = core.midi_state.give_up + Duration::from_secs(1);
        core.poll_midi();
        assert_eq!(core.midi_ports, vec!["Pad".to_string()]);
        assert!(core.midi_state.opening.iter().any(|o| o.what.port == pad()));
        assert!(core.midi_busy(), "the listing is still waited for");
    }

    #[test]
    fn a_late_open_is_kept_only_if_nothing_says_the_device_went() {
        let (mut core, _dir) = quiet_core();
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        core.midi_state.skew = core.midi_state.give_up + Duration::from_secs(1);
        let ago = core.midi_state.skew;
        let (ticket, _) = hung(&mut core, pad(), ago);
        core.poll_midi();
        let take = |core: &mut Core| {
            let i = core.midi_state.opening.iter().position(|o| o.ticket == ticket).unwrap();
            core.midi_state.opening.remove(i)
        };
        let o = take(&mut core);
        assert!(o.stuck);
        // Given up, still listed and on, nothing else opening it: kept.
        assert!(core.keep_late(&o));
        // Switched off meanwhile: not kept.
        core.prefs.toggle_midi("Pad");
        assert!(!core.keep_late(&o));
        core.prefs.toggle_midi("Pad");
        // No longer listed: not kept.
        core.midi_state.listed.1.clear();
        assert!(!core.keep_late(&o));
        core.midi_state.listed.1.push(pad());
        // A removal heard during the wait: not kept.
        core.midi_state.opening.push(o);
        core.midi_state.cancel_removed(&[midi::device_key("test-pad")]);
        let o = take(&mut core);
        assert!(!core.keep_late(&o));
    }

    #[test]
    fn a_test_does_not_start_with_what_another_one_switched_off() {
        let _home = quiet_core();
        // As the last save of another test. One running now may write over it: again.
        let mut saved = crate::prefs::Prefs::default();
        saved.toggle_midi("Pad");
        let until = Instant::now() + Duration::from_secs(20);
        while crate::prefs::Prefs::load().midi_on("Pad") {
            assert!(Instant::now() < until, "the preferences were never saved");
            let _ = saved.save();
        }
        let (core, _dir) = quiet_core();
        assert!(core.prefs.midi_on("Pad"), "switched off by another test");
    }

    #[test]
    fn switching_on_opens_afresh_after_a_removal_cancelled_the_opening() {
        let (mut core, _dir) = quiet_core();
        core.prefs.midi_seen.push("Pad".into());
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        let (_, old_job) = hung(&mut core, pad(), Duration::ZERO);
        // Pad is unplugged while it opens: the system says so, and it is not listed.
        core.midi_state.removed.push((Instant::now(), midi::device_key("test-pad")));
        core.midi_heard_list(Instant::now(), vec![]);
        assert!(!old_job.load(Relaxed));
        // Back, and the operator switches it off and on.
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        core.switch_midi("Pad");
        core.switch_midi("Pad");
        assert!(!old_job.load(Relaxed), "an opening for a removed device was revived");
        let live: Vec<_> = core
            .midi_state
            .opening
            .iter()
            .filter(|o| o.what.port == pad() && o.job.load(Relaxed))
            .collect();
        assert_eq!(live.len(), 1, "no fresh opening");
    }

    #[test]
    fn midi_problems_clear_once_they_no_longer_stand() {
        let (mut core, _dir) = quiet_core();
        let errors = |list: &[&str]| list.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        core.midi.errors = errors(&["MIDI unavailable: no client", "Pad: busy", "Keys: busy"]);
        // The watch lists (MIDI works), without Pad (unplugged for good).
        core.midi_heard_list(Instant::now(), vec![keys()]);
        assert_eq!(core.midi.errors, errors(&["Keys: busy"]));
        // Keys switched off: its problem goes too.
        core.prefs.midi_seen.push("Keys".into());
        core.switch_midi("Keys");
        assert!(core.midi.errors.is_empty());
        // A Rescan that lists clears what is left.
        core.midi.errors = errors(&["MIDI unavailable: no client"]);
        let (list_tx, list_rx) = channel();
        core.midi_state.listing = Some((list_rx, Instant::now(), false));
        list_tx.send((Instant::now(), Ok(vec![]))).unwrap();
        core.poll_midi();
        assert!(core.midi.errors.is_empty());
    }

    #[test]
    fn a_pretend_device_is_never_switched_or_kept() {
        let (mut core, _dir) = quiet_core();
        core.midi_state.pretend = vec!["Fake".into()];
        core.midi_heard_list(Instant::now(), vec![]);
        assert_eq!(core.midi_ports, vec!["Fake".to_string()]);
        let before = (core.prefs.midi_seen.clone(), core.prefs.midi_off.clone());
        core.switch_midi("Fake");
        assert_eq!((core.prefs.midi_seen.clone(), core.prefs.midi_off.clone()), before);
        assert!(core.midi_state.opening.is_empty());
    }

    #[test]
    fn under_older_settings_switching_a_new_device_on_marks_it_seen() {
        let (mut core, _dir) = quiet_core();
        // Before D-76: a chosen list, which leaves Pad off.
        core.prefs.midi_inputs = vec!["Keys".into()];
        core.prefs.midi_seen.retain(|n| n != "Pad");
        core.midi_state.listed = (Instant::now(), vec![pad()]);
        assert!(!core.prefs.midi_on("Pad"));
        core.switch_midi("Pad");
        assert!(core.prefs.midi_on("Pad"));
        assert!(core.prefs.midi_seen.contains(&"Pad".to_string()));
        assert_eq!(core.prefs.midi_rows(&["Pad".to_string()])[0], ("Pad".into(), true, true));
        assert_eq!(core.midi_state.opening.len(), 1);
    }

    #[test]
    fn a_switch_touches_only_its_own_device() {
        let (mut core, _dir) = quiet_core();
        core.midi_state.listed = (Instant::now(), vec![pad(), keys()]);
        let (_, pad_job) = hung(&mut core, pad(), Duration::ZERO);
        let (_, keys_job) = hung(&mut core, keys(), Duration::ZERO);
        core.midi_state.retry.push(MidiTry {
            port: pad(),
            auto: true,
            seen: true,
            tries: 2,
            due: Instant::now() + Duration::from_secs(60),
        });
        core.prefs.midi_seen.push("Pad".into());
        core.switch_midi("Pad");
        assert!(!core.prefs.midi_on("Pad"));
        assert!(!pad_job.load(Relaxed), "Pad still fires after being switched off");
        assert!(keys_job.load(Relaxed), "Keys was touched");
        assert!(core.midi_state.retry.is_empty());
        assert!(!core.midi_busy(), "a switch must not list (or close) everything");
        // On again: the same opening carries on, no second one.
        core.switch_midi("Pad");
        assert!(pad_job.load(Relaxed));
        assert_eq!(core.midi_state.opening.iter().filter(|o| o.what.port == pad()).count(), 1);
        assert!(!core.midi_busy());
    }

    #[test]
    fn a_rescan_keeps_listed_ports_and_drops_those_gone_at_two_looks() {
        let (mut core, _dir) = quiet_core();
        // Keys is being opened (stands for open), and stays listed; Old has gone.
        let old = Port {
            name: "Old".into(),
            id: "test-old".into(),
        };
        let (_, keys_job) = hung(&mut core, keys(), Duration::ZERO);
        let (_, old_job) = hung(&mut core, old.clone(), Duration::ZERO);
        let (list_tx, list_rx) = channel();
        core.midi_state.listing = Some((list_rx, Instant::now(), false));
        list_tx.send((Instant::now(), Ok(vec![keys(), pad()]))).unwrap();
        core.poll_midi();
        assert!(keys_job.load(Relaxed), "a working port was interrupted by Rescan");
        // Old, missing from one listing, is kept until a second look misses it too.
        assert!(old_job.load(Relaxed), "a port missing from one listing was closed");
        core.midi_heard_list(Instant::now(), vec![keys(), pad()]);
        assert!(!old_job.load(Relaxed), "a port missing from two looks was kept");
        assert_eq!(core.midi_state.opening.iter().filter(|o| o.what.port == keys()).count(), 1);
        // Pad, listed and on, is opened.
        assert!(core.midi_state.opening.iter().any(|o| o.what.port == pad()));
    }

    #[test]
    fn a_port_stuck_in_its_driver_is_given_up_alone() {
        let (mut core, _dir) = quiet_core();
        // Stands for the ports open: nothing here may touch them.
        core.midi.errors.push("marker".into());
        core.midi_state.listed = (Instant::now(), vec![pad(), keys()]);
        // Time moves on 31 s: Pad began then; Keys has been opening for 20 s on a slow
        // machine, not stuck.
        core.midi_state.skew = Duration::from_secs(31);
        let (stuck, stuck_job) = hung(&mut core, pad(), Duration::from_secs(31));
        let (_, slow_job) = hung(&mut core, keys(), Duration::from_secs(20));
        core.poll_midi();
        assert!(!stuck_job.load(Relaxed), "what the stuck thread opens must go nowhere");
        assert!(slow_job.load(Relaxed), "a slow but working opening was given up");
        assert!(core.midi_state.opening.iter().any(|o| o.ticket == stuck && o.stuck));
        assert_eq!(core.midi.errors, vec!["marker".to_string()]);
        // Not tried again while its thread is out: one call per port at most.
        core.open_port(MidiTry {
            port: pad(),
            auto: false,
            seen: true,
            tries: 1,
            due: Instant::now(),
        });
        assert_eq!(core.midi_state.opening.iter().filter(|o| o.what.port == pad()).count(), 1);
        // The driver answers at last: closed, and Pad tried afresh.
        let late = core.midi_state.done_tx.clone();
        late.send(PortDone::Opened(stuck, MidiInputs::empty())).unwrap();
        core.poll_midi();
        assert!(!core.midi_state.opening.iter().any(|o| o.ticket == stuck));
        assert!(
            core.midi_state.opening.iter().any(|o| o.what.port == pad())
                || core.midi_state.retry.iter().any(|r| r.port == pad()),
            "Pad was not tried again"
        );
    }
}
