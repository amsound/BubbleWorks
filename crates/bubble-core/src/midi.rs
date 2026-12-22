//! MIDI input. Each port's callback runs on midir's thread and goes straight to the
//! controller, then to the engine command ring. The UI is never on this path.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bubble_control::{Controller, InputEvent, MidiEvent};
use midir::{Ignore, MidiInput, MidiInputConnection};

/// A MIDI input as the system lists it: its name, which the settings go by, and the
/// system's id for it, which tells two devices of the same name apart and stays the
/// same while the device is plugged in (Windows: its device path; macOS: its unique id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    pub id: String,
}

/// An open port.
struct OpenPort {
    port: Port,
    /// Milliseconds since `epoch` of its last message (0 = never).
    activity: Arc<AtomicU64>,
    /// Cleared when the port is taken out of use: from then on its messages go nowhere,
    /// even before it is closed.
    live: Arc<AtomicBool>,
    _conn: MidiInputConnection<()>,
}

/// Ports taken out of use, already silent, to be closed away from the interface thread
/// (closing waits on the system's MIDI driver).
pub struct Closing {
    _ports: Vec<OpenPort>,
}

impl Closing {
    fn new(ports: Vec<OpenPort>) -> Self {
        for p in &ports {
            p.live.store(false, Relaxed);
        }
        Closing { _ports: ports }
    }

    pub fn is_empty(&self) -> bool {
        self._ports.is_empty()
    }

    /// One per port, so each can be closed on a thread of its own (a driver that hangs
    /// closing one then holds no other).
    pub fn split(self) -> Vec<(Port, Closing)> {
        self._ports
            .into_iter()
            .map(|p| (p.port.clone(), Closing { _ports: vec![p] }))
            .collect()
    }
}

pub struct MidiInputs {
    open: Vec<OpenPort>,
    /// Longest time a callback waited for the controller lock (µs) — monitors decision D-06.
    pub max_lock_wait_us: Arc<AtomicU64>,
    pub epoch: Instant,
    pub errors: Vec<String>,
}

/// CoreMIDI keeps the process's list of ports up to date on the run loop of the thread
/// that made the first client. Made on a helper thread that then ends, the list stays
/// as it was at start-up, so a device plugged in later never shows. So the first
/// client is made on a thread that lives as long as Bubble and runs its run loop.
#[cfg(target_os = "macos")]
fn keep_port_list_current() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFRunLoopRun();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("bubble-midi-list".into())
            .spawn(move || {
                let client = MidiInput::new("BubbleWorks (ports)");
                let _ = tx.send(());
                if client.is_ok() {
                    // SAFETY: runs this thread's own run loop; it returns only if the
                    // loop has nothing to watch, and then the thread just ends.
                    unsafe { CFRunLoopRun() };
                }
                drop(client);
            });
        if spawned.is_ok() {
            let _ = rx.recv();
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn keep_port_list_current() {}

fn list_with(m: &MidiInput) -> Vec<Port> {
    m.ports()
        .iter()
        .filter_map(|p| {
            Some(Port {
                name: m.port_name(p).ok()?,
                id: p.id(),
            })
        })
        .collect()
}

/// The MIDI inputs the system lists now, or why there is no list (no MIDI client:
/// not the same as no devices). Can take seconds on Windows: never on the interface
/// thread.
pub fn list_ports() -> Result<Vec<Port>, String> {
    keep_port_list_current();
    MidiInput::new("BubbleWorks (scan)")
        .map(|m| list_with(&m))
        .map_err(|e| e.to_string())
}

/// How often the device list is looked at for MIDI devices that come and go.
pub const WATCH_EVERY: Duration = Duration::from_secs(3);
/// After the system says a device came or went, how long before the list is looked
/// at (WinMM's list follows a moment later).
const SETTLE: Duration = Duration::from_millis(500);

/// What the MIDI device watch sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// The inputs listed, and when the listing began.
    List(Instant, Vec<Port>),
    /// The system said a device was removed ([`device_key`] of its interface), and
    /// when. On Windows a device unplugged and plugged back in between two looks is
    /// listed the same both times, but its old connection is dead: this says so.
    Removed(Instant, String),
}

/// The device a port id or a device interface path belongs to, so the two can be
/// compared: on Windows, a path such as `\\?\USB#VID_1234&PID_5678#6&1a2b#{guid}\global`
/// becomes `usb#vid_1234&pid_5678#6&1a2b` (the same for each interface class the device
/// is listed under); any other id is only made lower case.
pub fn device_key(id: &str) -> String {
    let s = id.trim().to_lowercase();
    let s = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\\.\"))
        .unwrap_or(&s);
    match s.rfind("#{") {
        Some(i) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// A notice from the system: when it came, whether a device was removed (or arrived),
/// and its [`device_key`].
type Notice = (Instant, bool, String);

/// Windows: the system's notices of device interfaces coming and going
/// (`CM_Register_Notification`), stamped with the time they came. The registration
/// lasts as long as Bubble.
#[cfg(windows)]
mod notices {
    use super::Notice;
    use std::sync::mpsc::Sender;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
        CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
        CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        CM_Register_Notification, CR_SUCCESS, HCMNOTIFICATION,
    };

    unsafe extern "system" fn notice(
        _h: HCMNOTIFICATION,
        context: *const core::ffi::c_void,
        action: CM_NOTIFY_ACTION,
        data: *const CM_NOTIFY_EVENT_DATA,
        _size: u32,
    ) -> u32 {
        if context.is_null() || data.is_null() {
            return 0;
        }
        let removed = match action {
            CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => false,
            CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => true,
            _ => return 0,
        };
        // SAFETY: the context is the leaked sender below, alive for good; the data is
        // the system's, valid for this call, with the interface's path as a
        // NUL-ended UTF-16 string where `SymbolicLink` starts.
        let (tx, link) = unsafe {
            let tx = &*(context as *const Sender<Notice>);
            if (*data).FilterType != CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE {
                return 0;
            }
            let start = std::ptr::addr_of!((*data).u.DeviceInterface.SymbolicLink) as *const u16;
            let mut len = 0;
            while *start.add(len) != 0 {
                len += 1;
            }
            (tx, String::from_utf16_lossy(std::slice::from_raw_parts(start, len)))
        };
        // Stamped here, not when the watch thread gets to it: a list made after the
        // removal must be known to be after it.
        let _ = tx.send((std::time::Instant::now(), removed, super::device_key(&link)));
        0
    }

    /// Starts the notices; false if the system refused.
    pub fn listen(tx: Sender<Notice>) -> bool {
        let context: &'static Sender<Notice> = Box::leak(Box::new(tx));
        // SAFETY: a zeroed filter is valid; the callback and context outlive the
        // registration, which is never undone.
        unsafe {
            let mut filter: CM_NOTIFY_FILTER = std::mem::zeroed();
            filter.cbSize = std::mem::size_of::<CM_NOTIFY_FILTER>() as u32;
            filter.Flags = CM_NOTIFY_FILTER_FLAG_ALL_INTERFACE_CLASSES;
            filter.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE;
            let mut handle: HCMNOTIFICATION = std::ptr::null_mut();
            CM_Register_Notification(
                &filter,
                context as *const _ as *const core::ffi::c_void,
                Some(notice),
                &mut handle,
            ) == CR_SUCCESS
        }
    }
}

/// Elsewhere: none (midir passes on nothing of CoreMIDI's notices).
#[cfg(not(windows))]
mod notices {
    use super::Notice;

    pub fn listen(_tx: std::sync::mpsc::Sender<Notice>) -> bool {
        false
    }
}

/// Watches the MIDI inputs on a thread of its own, for as long as Bubble runs: lists
/// them every `WATCH_EVERY`, and on Windows also just after the system says a device
/// came or went, passing on each removal. A list that could not be made (no MIDI
/// client) is never sent: it would look like every device gone. `wake` is called
/// when something new is sent. Ends once `tx`'s receiver has gone. A panic inside
/// (midir asserts) does not end it: it starts again after a pause that doubles each
/// time, up to a minute.
pub fn watch_ports(
    tx: std::sync::mpsc::Sender<Heard>,
    wake: impl Fn() + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("bubble-midi-watch".into())
        .spawn(move || {
            // Here, not on the caller's (the interface) thread: on macOS it can wait on
            // CoreMIDI, or on a listing thread doing the same.
            keep_port_list_current();
            let (ntx, nrx) = std::sync::mpsc::channel();
            if !notices::listen(ntx) && cfg!(windows) {
                crate::log::info("MIDI device notices not available: lists only");
            }
            let mut pause = Duration::from_secs(1);
            loop {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    watch_loop(&tx, &nrx, &wake)
                }));
                match run {
                    Ok(()) => return,
                    Err(_) => {
                        // One crash report for a run of restarts, not one each.
                        crate::crash::quiet_reports_for(Duration::from_secs(600));
                        crate::log::info(&format!(
                            "MIDI device watch failed; starting it again in {} s",
                            pause.as_secs()
                        ));
                        std::thread::sleep(pause);
                        pause = (pause * 2).min(Duration::from_secs(60));
                    }
                }
            }
        })
        .map(|_| ())
}

/// The watch itself; returns once `tx`'s receiver has gone.
fn watch_loop(
    tx: &std::sync::mpsc::Sender<Heard>,
    nrx: &std::sync::mpsc::Receiver<Notice>,
    wake: &impl Fn(),
) {
    // One client for the run, rather than one every look.
    let mut client = None;
    let mut last: Option<Vec<Port>> = None;
    loop {
        let mut news = false;
        match nrx.recv_timeout(WATCH_EVERY) {
            Ok(first) => {
                // Gather the burst one device change brings, then look.
                std::thread::sleep(SETTLE);
                for (at, removed, key) in std::iter::once(first).chain(nrx.try_iter()) {
                    if removed {
                        news = true;
                        if tx.send(Heard::Removed(at, key)).is_err() {
                            return;
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            // No notices on this system: a plain wait.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(WATCH_EVERY),
        }
        if client.is_none() {
            client = MidiInput::new("BubbleWorks (watch)").ok();
        }
        let Some(m) = &client else { continue };
        let at = Instant::now();
        let ports = list_with(m);
        news |= last.as_ref() != Some(&ports);
        if tx.send(Heard::List(at, ports.clone())).is_err() {
            return;
        }
        last = Some(ports);
        if news {
            wake();
        }
    }
}

/// One look at the MIDI inputs, against what was known before it.
pub struct Look<'a> {
    /// Listed at the look before.
    pub before: &'a [Port],
    /// Listed now.
    pub now: &'a [Port],
    /// Open now.
    pub open: &'a [Port],
    /// Open ports that the look before did not list (kept open meanwhile).
    pub missed: &'a [Port],
    /// Devices the system said were removed since the look before ([`device_key`]).
    pub removed: &'a [String],
}

/// What to do after a look at the MIDI inputs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconnect {
    /// Listed before, not now.
    pub gone: Vec<Port>,
    /// Listed now, not before (plugged in).
    pub came: Vec<Port>,
    /// Open ports whose connection is dead: their device was removed, or two looks in a
    /// row did not list it.
    pub close: Vec<Port>,
    /// Ports to open: switched on, seen before, listed, and not open, or among `close`
    /// but listed again (unplugged and plugged back in between two looks).
    pub open: Vec<Port>,
    /// Ports that came, switched on but never seen before: they wait for Rescan or
    /// their switch (a device nobody has chosen never opens by itself in a show).
    pub new: Vec<Port>,
    /// Open ports this look did not list: closed if the next does not either (WinMM
    /// lists by number, so one look can miss a port while another device leaves).
    pub missed: Vec<Port>,
}

/// Decides, from one look at the MIDI inputs, which ports to close and which to open.
/// Ports are told apart by name and id together (the inputs of one device can share
/// an id on Windows), so of two devices with the same name only the one unplugged is
/// closed and only the one plugged in is opened. A port open and listed is only ever
/// touched if the system said its device was removed. A port listed both times but not
/// open (it failed to open) is not tried again here. `on` says whether a device, by
/// name, is switched on in Settings, and `seen` whether it was seen before.
pub fn reconnect_plan(
    look: &Look,
    on: impl Fn(&str) -> bool,
    seen: impl Fn(&str) -> bool,
) -> Reconnect {
    let has = |list: &[Port], p: &Port| list.contains(p);
    let mut plan = Reconnect {
        gone: look.before.iter().filter(|p| !has(look.now, p)).cloned().collect(),
        came: look.now.iter().filter(|p| !has(look.before, p)).cloned().collect(),
        ..Reconnect::default()
    };
    for p in look.open {
        if look.removed.contains(&device_key(&p.id)) {
            plan.close.push(p.clone());
            if has(look.now, p) && on(&p.name) {
                plan.open.push(p.clone());
            }
        } else if !has(look.now, p) {
            if has(look.missed, p) {
                plan.close.push(p.clone());
            } else {
                plan.missed.push(p.clone());
            }
        }
    }
    for p in &plan.came {
        if !on(&p.name) || has(look.open, p) || has(&plan.open, p) {
            continue;
        }
        if seen(&p.name) {
            plan.open.push(p.clone());
        } else {
            plan.new.push(p.clone());
        }
    }
    plan
}

/// Turns one MIDI message into a trigger, unless `job` or `port` has been cleared (an
/// opening given up as stuck, a port taken out of use): then it goes nowhere.
#[allow(clippy::too_many_arguments)]
fn handler(
    ctrl: Arc<Mutex<Controller>>,
    port_name: String,
    job: Arc<AtomicBool>,
    port: Arc<AtomicBool>,
    seen: Arc<AtomicU64>,
    lock_wait: Arc<AtomicU64>,
    epoch: Instant,
    repaint: impl Fn() + Send + 'static,
) -> impl FnMut(u64, &[u8], &mut ()) + Send + 'static {
    move |_ts: u64, bytes: &[u8], _: &mut ()| {
        if !job.load(Relaxed) || !port.load(Relaxed) {
            return;
        }
        let Some(event) = MidiEvent::parse(bytes) else {
            return;
        };
        seen.store(epoch.elapsed().as_millis().max(1) as u64, Relaxed);
        let t = Instant::now();
        // As everywhere: a panic elsewhere must not silence MIDI for good.
        let mut c = crate::app::timed(&ctrl);
        lock_wait.fetch_max(t.elapsed().as_micros() as u64, Relaxed);
        c.handle_input(&InputEvent::Midi {
            port: port_name.clone(),
            event,
        });
        drop(c);
        repaint();
    }
}

impl MidiInputs {
    pub fn empty() -> Self {
        MidiInputs {
            open: Vec::new(),
            max_lock_wait_us: Arc::new(AtomicU64::new(0)),
            epoch: Instant::now(),
            errors: Vec::new(),
        }
    }

    /// None open yet, with the same clock and lock-wait count as `other`, to open more
    /// ports on another thread and then join them to `other` ([`absorb`](Self::absorb)).
    pub fn alongside(other: &MidiInputs) -> Self {
        MidiInputs {
            open: Vec::new(),
            max_lock_wait_us: other.max_lock_wait_us.clone(),
            epoch: other.epoch,
            errors: Vec::new(),
        }
    }

    /// Opens `ports` (by name and id: a device that has gone since is skipped). Their
    /// messages go nowhere once `job` is cleared.
    pub fn add(
        &mut self,
        ctrl: &Arc<Mutex<Controller>>,
        ports: &[Port],
        job: &Arc<AtomicBool>,
        repaint: impl Fn() + Send + Sync + Clone + 'static,
    ) {
        for p in ports {
            let mut input = match MidiInput::new("BubbleWorks") {
                Ok(m) => m,
                Err(e) => {
                    self.errors.push(format!("MIDI unavailable: {e}"));
                    return;
                }
            };
            input.ignore(Ignore::All);
            let Some(port) = input.ports().into_iter().find(|q| {
                q.id() == p.id && input.port_name(q).ok().as_deref() == Some(p.name.as_str())
            }) else {
                continue;
            };
            let activity = Arc::new(AtomicU64::new(0));
            let live = Arc::new(AtomicBool::new(true));
            let cb = handler(
                ctrl.clone(),
                p.name.clone(),
                job.clone(),
                live.clone(),
                activity.clone(),
                self.max_lock_wait_us.clone(),
                self.epoch,
                repaint.clone(),
            );
            match input.connect(&port, "bubble-in", cb, ()) {
                Ok(conn) => self.open.push(OpenPort {
                    port: p.clone(),
                    activity,
                    live,
                    _conn: conn,
                }),
                Err(e) => self.errors.push(format!("{}: {e}", p.name)),
            }
        }
    }

    /// Takes the ports in `ports` out of use: silent at once, to be closed elsewhere.
    pub fn take(&mut self, ports: &[Port]) -> Closing {
        let (gone, keep) = std::mem::take(&mut self.open)
            .into_iter()
            .partition(|o| ports.contains(&o.port));
        self.open = keep;
        Closing::new(gone)
    }

    /// Takes every port out of use, as [`take`](Self::take).
    pub fn take_all(&mut self) -> Closing {
        Closing::new(std::mem::take(&mut self.open))
    }

    /// Joins ports opened by [`alongside`](Self::alongside) to these, with their
    /// problems; problems from before about the same devices are dropped.
    pub fn absorb(&mut self, more: MidiInputs, about: &[Port]) {
        self.errors
            .retain(|e| !about.iter().any(|p| e.starts_with(&format!("{}: ", p.name))));
        self.open.extend(more.open);
        self.errors.extend(more.errors);
    }

    /// The ports open, as listed.
    pub fn open_list(&self) -> Vec<Port> {
        self.open.iter().map(|o| o.port.clone()).collect()
    }

    pub fn open_ports(&self) -> Vec<&str> {
        self.open.iter().map(|o| o.port.name.as_str()).collect()
    }

    /// Whether any port had a message in the last `ms`.
    pub fn active_recently(&self, ms: u64) -> bool {
        self.open.iter().any(|o| self.recent(&o.activity, ms))
    }

    /// Whether port `name` had a message in the last `ms`.
    pub fn port_active_recently(&self, name: &str, ms: u64) -> bool {
        self.open
            .iter()
            .any(|o| o.port.name == name && self.recent(&o.activity, ms))
    }

    fn recent(&self, at: &AtomicU64, ms: u64) -> bool {
        let last = at.load(Relaxed);
        last != 0 && (self.epoch.elapsed().as_millis() as u64).saturating_sub(last) < ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, id: &str) -> Port {
        Port {
            name: name.into(),
            id: id.into(),
        }
    }

    fn all_on(_: &str) -> bool {
        true
    }

    /// A look with nothing missed or removed before it.
    fn plain(before: &[Port], now: &[Port], open: &[Port]) -> Reconnect {
        let look = Look {
            before,
            now,
            open,
            missed: &[],
            removed: &[],
        };
        reconnect_plan(&look, all_on, all_on)
    }

    #[test]
    fn nothing_changed_does_nothing() {
        let list = [port("Pad", "1"), port("Keys", "2")];
        assert_eq!(plain(&list, &list, &list), Reconnect::default());
    }

    #[test]
    fn the_same_devices_in_another_order_do_nothing() {
        let before = [port("Pad", "1"), port("Keys", "2")];
        let now = [port("Keys", "2"), port("Pad", "1")];
        assert_eq!(plain(&before, &now, &before), Reconnect::default());
    }

    #[test]
    fn a_port_missing_from_one_look_is_kept_open_and_closed_after_two() {
        let both = [port("Pad", "1"), port("Keys", "2")];
        let keys = [port("Keys", "2")];
        // One look misses Pad (WinMM's list shifting as another device leaves).
        let plan = plain(&both, &keys, &both);
        assert_eq!(plan.missed, vec![port("Pad", "1")]);
        assert!(plan.close.is_empty() && plan.open.is_empty());
        // Back at the next: still open, nothing done.
        let look = Look {
            before: &keys,
            now: &both,
            open: &both,
            missed: &plan.missed,
            removed: &[],
        };
        let back = reconnect_plan(&look, all_on, all_on);
        assert!(back.close.is_empty() && back.open.is_empty() && back.missed.is_empty());
        // Missing at the next as well: gone, closed.
        let look = Look {
            before: &keys,
            now: &keys,
            open: &both,
            missed: &plan.missed,
            removed: &[],
        };
        let gone = reconnect_plan(&look, all_on, all_on);
        assert_eq!(gone.close, vec![port("Pad", "1")]);
        assert!(gone.open.is_empty());
    }

    #[test]
    fn a_device_the_system_says_was_removed_is_closed_at_once() {
        let both = [port("Pad", r"\\?\USB#VID_1&PID_2#5&a#{6994ad04}\global"), port("Keys", "2")];
        let keys = [port("Keys", "2")];
        let removed = [device_key(&both[0].id)];
        let look = Look {
            before: &both,
            now: &keys,
            open: &both,
            missed: &[],
            removed: &removed,
        };
        let plan = reconnect_plan(&look, all_on, all_on);
        assert_eq!(plan.close, vec![both[0].clone()]);
        assert!(plan.open.is_empty() && plan.missed.is_empty());
    }

    #[test]
    fn a_device_unplugged_and_back_inside_one_look_is_reopened() {
        // The list is the same both times, but the system said it was removed: its old
        // connection is dead.
        let id = r"\\?\USB#VID_1&PID_2#5&a#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global";
        let list = [port("Pad", id), port("Keys", "2")];
        // The notice names the device under another interface class.
        let removed = [device_key(r"\\?\usb#vid_1&pid_2#5&a#{65e8773d-8f56-11d0}\global")];
        let look = Look {
            before: &list,
            now: &list,
            open: &list,
            missed: &[],
            removed: &removed,
        };
        let plan = reconnect_plan(&look, all_on, all_on);
        assert_eq!(plan.close, vec![list[0].clone()]);
        assert_eq!(plan.open, vec![list[0].clone()]);
        // Keys, never removed, is left alone.
        assert!(!plan.close.contains(&list[1]));
    }

    #[test]
    fn a_removed_device_switched_off_is_closed_and_not_reopened() {
        let list = [port("Pad", "1")];
        let removed = [device_key("1")];
        let look = Look {
            before: &list,
            now: &list,
            open: &list,
            missed: &[],
            removed: &removed,
        };
        let plan = reconnect_plan(&look, |n| n != "Pad", all_on);
        assert_eq!(plan.close, vec![port("Pad", "1")]);
        assert!(plan.open.is_empty());
    }

    #[test]
    fn a_device_plugged_back_in_is_opened() {
        let before = [port("Keys", "2")];
        let now = [port("Keys", "2"), port("Pad", "1")];
        let plan = plain(&before, &now, &before);
        assert_eq!(plan.came, vec![port("Pad", "1")]);
        assert_eq!(plan.open, vec![port("Pad", "1")]);
        assert!(plan.close.is_empty(), "the working port is left alone");
    }

    #[test]
    fn a_device_switched_off_is_not_opened_when_it_comes() {
        let look = Look {
            before: &[],
            now: &[port("Pad", "1")],
            open: &[],
            missed: &[],
            removed: &[],
        };
        let plan = reconnect_plan(&look, |n| n != "Pad", all_on);
        assert_eq!(plan.came, vec![port("Pad", "1")]);
        assert!(plan.open.is_empty());
    }

    #[test]
    fn a_device_never_seen_before_is_not_opened_by_itself() {
        let look = Look {
            before: &[port("Pad", "1")],
            now: &[port("Pad", "1"), port("New", "9")],
            open: &[port("Pad", "1")],
            missed: &[],
            removed: &[],
        };
        let plan = reconnect_plan(&look, all_on, |n| n == "Pad");
        assert!(plan.open.is_empty());
        assert_eq!(plan.new, vec![port("New", "9")]);
        // Seen before (opened by a Rescan or its switch once): it reconnects.
        let plan = reconnect_plan(&look, all_on, all_on);
        assert_eq!(plan.open, vec![port("New", "9")]);
        assert!(plan.new.is_empty());
    }

    #[test]
    fn of_two_devices_with_one_name_only_the_unplugged_one_is_touched() {
        let both = [port("Pad", "1"), port("Pad", "2")];
        let one = [port("Pad", "2")];
        let look = Look {
            before: &both,
            now: &one,
            open: &both,
            missed: &[port("Pad", "1")],
            removed: &[],
        };
        let plan = reconnect_plan(&look, all_on, all_on);
        assert_eq!(plan.close, vec![port("Pad", "1")]);
        assert!(plan.open.is_empty());
        // Plugged back in: only that one opens; the other stays as it is.
        let plan = plain(&one, &both, &one);
        assert_eq!(plan.open, vec![port("Pad", "1")]);
        assert!(plan.close.is_empty());
    }

    #[test]
    fn the_inputs_of_one_device_that_share_an_id_are_told_apart_by_name() {
        let both = [port("Box In 1", "usb1"), port("Box In 2", "usb1")];
        let one = [port("Box In 1", "usb1")];
        let plan = plain(&one, &both, &one);
        assert_eq!(plan.open, vec![port("Box In 2", "usb1")]);
        assert!(plan.close.is_empty());
    }

    #[test]
    fn a_port_already_open_is_never_opened_again() {
        // Opened by a Rescan that listed it before this look did.
        let plan = plain(&[], &[port("Pad", "1")], &[port("Pad", "1")]);
        assert!(plan.open.is_empty() && plan.close.is_empty());
    }

    #[test]
    fn a_port_listed_both_times_but_not_open_is_not_tried_here() {
        // It failed to open: tried again a few times by the caller, not every look.
        let list = [port("Pad", "1")];
        assert_eq!(plain(&list, &list, &[]), Reconnect::default());
    }

    #[test]
    fn a_device_back_under_a_new_id_is_opened() {
        // Plugged into another socket: Windows lists it under another device path.
        let before = [port("Pad", "usb1")];
        let now = [port("Pad", "usb2")];
        let plan = plain(&before, &now, &before);
        assert_eq!(plan.open, vec![port("Pad", "usb2")]);
        assert_eq!(plan.missed, vec![port("Pad", "usb1")], "closed at the next look");
    }

    #[test]
    fn device_keys_match_across_interface_classes_and_case() {
        let a = r"\\?\USB#VID_0A&PID_0B#7&2f&0&1#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\global";
        let b = r"\\.\usb#vid_0a&pid_0b#7&2f&0&1#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\Global";
        assert_eq!(device_key(a), device_key(b));
        assert_eq!(device_key(a), "usb#vid_0a&pid_0b#7&2f&0&1");
        assert_ne!(device_key(a), device_key(r"\\?\USB#VID_0A&PID_0B#7&30&0&2#{x}"));
        assert_eq!(device_key("1234"), "1234");
    }

    #[test]
    fn a_connection_given_up_delivers_nothing() {
        let ctrl = Arc::new(Mutex::new(Controller::new(
            Controller::new_project("Untitled"),
            None,
        )));
        let calls = Arc::new(AtomicU64::new(0));
        let make = |job: &Arc<AtomicBool>, port: &Arc<AtomicBool>, seen: &Arc<AtomicU64>| {
            let c = calls.clone();
            handler(
                ctrl.clone(),
                "Pad".into(),
                job.clone(),
                port.clone(),
                seen.clone(),
                Arc::new(AtomicU64::new(0)),
                Instant::now(),
                move || {
                    c.fetch_add(1, Relaxed);
                },
            )
        };
        let note_on = [0x90u8, 60, 100];
        let (job, live) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(true)));
        let seen = Arc::new(AtomicU64::new(0));
        let mut cb = make(&job, &live, &seen);
        cb(0, &note_on, &mut ());
        assert_eq!(calls.load(Relaxed), 1, "a live connection delivers");
        // The opening it came from is given up as stuck: nothing reaches the controller.
        job.store(false, Relaxed);
        seen.store(0, Relaxed);
        cb(0, &note_on, &mut ());
        assert_eq!(calls.load(Relaxed), 1);
        assert_eq!(seen.load(Relaxed), 0);
        // A port taken out of use (its job still live) is silent too.
        let (job, live) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
        let mut cb = make(&job, &live, &seen);
        cb(0, &note_on, &mut ());
        assert_eq!(calls.load(Relaxed), 1);
    }
}
