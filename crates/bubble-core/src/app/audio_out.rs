//! Output streams: opening them, surviving a device that disappears, and
//! reconnecting when it returns.
//!
//! When a device fails (a Dante Virtual Soundcard switched off, a USB interface
//! unplugged), the streams on the other devices keep running — carts on them carry
//! on — and the lost device's outputs move to the system default output. The device
//! list is checked every couple of seconds; once the device is back and nothing is
//! playing, its outputs return to it.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use bubble_control::Route;
use bubble_control::assets::{Resolved, resolve_all};
use bubble_engine::EngineHandle;
use bubble_engine::device::{
    AudioOutput, OutputRequest, StreamProblem, default_output_id, list_output_devices,
};

use super::Core;

/// How long a passing problem stays on the page bar.
pub const PROBLEM_SHOWN: Duration = Duration::from_secs(20);

/// How often the device list is checked while a device is missing.
pub const WATCH_EVERY: Duration = Duration::from_secs(2);
/// The longest wait between tries at opening a system default that failed.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// What the background check found: the devices listed (only while one is missing)
/// and the system's id for the current default output.
type Polled = (Option<Vec<String>>, Option<String>);

/// Devices lost or never opened, and the background check for their return.
#[derive(Default)]
pub struct DeviceWatch {
    /// Configured devices that are not open (by name as listed).
    pub missing: Vec<String>,
    /// Where their outputs play meanwhile ("MacBook Pro Speakers").
    pub fallback: Option<String>,
    /// A missing device has reappeared; reconnect when nothing is playing.
    pub back: bool,
    /// Which missing devices reappeared (by name as listed).
    returned: Vec<String>,
    /// Outputs (0 = A) playing on the fallback instead of their own device.
    pub rerouted: Vec<usize>,
    /// The outputs the controller's routes were made for.
    routed: Vec<crate::prefs::OutputPref>,
    pending: Option<mpsc::Receiver<Polled>>,
    last: Option<Instant>,
    /// The system default output could not be opened (for an output set to it, or as
    /// the stand-in): when to try again, and the wait before that (it doubles, up to
    /// `RETRY_MAX`).
    default_retry: Option<(Instant, Duration)>,
    /// Streams being opened in the background.
    job: Option<Rebuild>,
    /// Another rebuild was asked for meanwhile (with `keep` or not).
    again: Option<bool>,
    /// Why streams stopped, shown once the rebuild is done.
    lost: Vec<String>,
    /// Outputs (0 = A) on the streams that stopped, and whether anything was playing
    /// then: what "restarted" says once they are reopened.
    restarted: Vec<usize>,
    cut: bool,
    /// The system default stream was kept past a reopening because carts were still
    /// playing on it (started while the returned device was being opened): it closes
    /// once they have finished.
    linger: bool,
    tasks: Option<mpsc::Sender<AudioTask>>,
    /// Each stream's audio callback count and when it last rose.
    beats: Vec<(u64, Instant)>,
    /// When the streams were last checked.
    checked: Option<Instant>,
    /// Dropouts counted so far on the current engines.
    dropouts_seen: u64,
    /// The same by cause: device xruns, late disk reads and the frames they lost.
    causes_seen: (u64, u64, u64),
    /// When problems were last logged, so a struggling machine does not flood the log.
    problem_logged: Option<Instant>,
}

/// A stream whose callback has not run for this long is taken as stuck, and reopened.
const STUCK_AFTER: Duration = Duration::from_secs(2);
/// A gap between checks longer than this (the computer slept, the interface was held up)
/// says nothing about the streams, so the count starts again.
const CHECKS_GAP: Duration = Duration::from_millis(1500);

/// Closes streams without waiting for long: one that is stuck may never finish closing.
fn retire_streams(streams: Retired) {
    if streams.is_empty() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("bubble-audio-close".into())
        .spawn(move || {
            drop(streams);
            let _ = tx.send(());
        });
    if rx.recv_timeout(Duration::from_secs(2)).is_err() {
        crate::log::info("an output stream is taking long to close; carrying on");
    }
}

/// Whether `out` is on the device an output names (by name as listed, or by id).
fn same_device(out: &AudioOutput, name: &str) -> bool {
    !name.is_empty() && (out.device_name == name || out.device_id.as_deref() == Some(name))
}

/// A stream and its engine on their way out.
type Retired = Vec<(AudioOutput, EngineHandle)>;
/// What the helper thread opened, by device.
type Opened = Vec<(String, Result<(AudioOutput, EngineHandle), String>)>;
type AudioTask = Box<dyn FnOnce() + Send>;

struct Rebuild {
    rx: mpsc::Receiver<(Opened, Option<Resolved>)>,
    outputs: Vec<crate::prefs::OutputPref>,
    devices: Vec<(String, u16)>,
    dead: Vec<usize>,
    /// Of `dead`, streams that still work but are moving (to a new system default):
    /// one with carts playing on it when the job ends is kept until they finish.
    moving: Vec<usize>,
    keep: bool,
    since: Instant,
}

fn log_opened(a: &AudioOutput) {
    crate::log::info(&format!(
        "audio output: {} at {} Hz, {} ch, {}",
        a.device_name, a.sample_rate, a.channels, a.sample_format
    ));
    if let Some(n) = &a.rate_note {
        crate::log::info(&format!("audio device {}: {n}", a.device_name));
    }
    if let Some(v) = &a.volume {
        crate::log::info(&format!(
            "audio device {}: system volume {}",
            a.device_name,
            v.describe()
        ));
    }
    if let Some(d) = a.device_rate.filter(|d| *d != a.sample_rate) {
        crate::log::info(&format!(
            "audio device {} runs at {d} Hz, Bubble at {} Hz: the system converts",
            a.device_name, a.sample_rate
        ));
    }
}

impl Core {
    /// Opens every output afresh (settings changed, or "Reopen audio output").
    pub fn open_audio(&mut self) {
        self.log_test_device();
        self.rebuild_audio(&[], false);
    }

    /// Whether output streams are being opened in the background.
    pub fn audio_opening(&self) -> bool {
        self.watch.job.is_some()
    }

    /// Opens the streams the enabled outputs need, all at one sample rate, and routes
    /// outputs A, B, … to them. With `keep`, streams still running (other than
    /// those listed in `dead`, indices into `self.audio`) are kept, so carts playing
    /// on them are not interrupted. Outputs whose device cannot be opened play on
    /// the system default output.
    ///
    /// Opening a device can take seconds and changing its rate longer, so it happens on
    /// a helper thread and `finish_rebuild` takes the result. With `keep`, the current
    /// engines stay attached meanwhile, so triggers and stops still reach them.
    pub fn rebuild_audio(&mut self, dead: &[usize], keep: bool) {
        self.rebuild_moving(dead, &[], keep);
    }

    /// [`Core::rebuild_audio`], also reopening the working streams `moving` elsewhere:
    /// they play on meanwhile, and one a cart was fired on meanwhile is kept until it
    /// has finished.
    pub(crate) fn rebuild_moving(&mut self, dead: &[usize], moving: &[usize], keep: bool) {
        let outputs = self.prefs.playing_outputs();
        if let Some(job) = &mut self.watch.job {
            job.dead.extend_from_slice(dead);
            self.watch.again = Some(self.watch.again.unwrap_or(true) && keep);
            if keep {
                let dead = job.dead.clone();
                self.route_meanwhile(&outputs, &dead);
            }
            return;
        }
        if keep {
            self.route_meanwhile(&outputs, dead);
        }
        let dead: &[usize] = &[dead, moving].concat();
        let rate = self.prefs.rate();
        // Devices in order of first use, with the channels they must provide.
        let mut devices: Vec<(String, u16)> = Vec::new();
        for o in &outputs {
            let need = o.first_channel + o.channels;
            match devices.iter_mut().find(|(d, _)| *d == o.device) {
                Some(d) => d.1 = d.1.max(need),
                None => devices.push((o.device.clone(), need)),
            }
        }

        // Without `keep`, everything goes first, so the devices are free.
        let mut retire: Retired = Vec::new();
        if !keep {
            let engines = self.lock().detach_engines();
            self.audio_keys.clear();
            retire.extend(std::mem::take(&mut self.audio).into_iter().zip(engines));
        }
        let alive = |i: &usize| !dead.contains(i);
        let usable = |name: &str, need: u16| {
            self.audio_keys
                .iter()
                .zip(&self.audio)
                .enumerate()
                .any(|(i, (k, out))| alive(&i) && k == name && out.wanted_channels >= need)
        };
        let to_open: Vec<(String, u16)> = devices
            .iter()
            .filter(|(name, need)| !usable(name, *need))
            .cloned()
            .collect();
        // A default stream on a device that is being reopened (it failed, or is gone)
        // cannot stand in for it.
        let on_reopened = |out: &AudioOutput| to_open.iter().any(|(n, _)| same_device(out, n));
        let has_default = self
            .audio_keys
            .iter()
            .zip(&self.audio)
            .enumerate()
            .any(|(i, (k, out))| alive(&i) && k.is_empty() && !on_reopened(out));
        let buffer_frames = self.prefs.buffer_frames;
        // A new rate re-arms all the audio: its files are looked up on the helper thread.
        let to_resolve = {
            let c = self.lock();
            // A shared handle, not a copy: copying the session held the lock.
            (c.prepared_rate() != rate).then(|| (c.project_shared(), c.project_dir()))
        };
        let repaint = self.repaint.clone();
        let (tx, rx) = mpsc::channel();
        self.watch.job = Some(Rebuild {
            rx,
            outputs,
            devices,
            dead: dead.to_vec(),
            moving: moving.to_vec(),
            keep,
            since: Instant::now(),
        });
        self.audio_task(Box::new(move || {
            retire_streams(retire);
            let req = |name: &str, need: u16| OutputRequest {
                device_name: (!name.is_empty()).then(|| name.to_string()),
                sample_rate: Some(rate),
                min_channels: Some(need),
                buffer_frames,
                voices: None,
            };
            let open = |name: &str, need: u16| {
                AudioOutput::open(&req(name, need)).map_err(|e| e.to_string())
            };
            let mut opened: Opened = Vec::new();
            for (name, need) in &to_open {
                // A device with fewer channels than its outputs need (a network
                // soundcard set to fewer channels) still opens with what it has: only
                // the outputs past its last channel are unavailable.
                // It opens with as many channels as it has, and the reason the first
                // try failed is the one shown if this fails too.
                let got = match open(name, *need) {
                    Err(first) if *need > 1 => {
                        let has = list_output_devices()
                            .ok()
                            .and_then(|l| {
                                l.into_iter()
                                    .find(|d| (name.is_empty() && d.is_default) || d.name == *name)
                            })
                            .map_or(1, |d| d.max_channels.clamp(1, *need - 1));
                        open(name, has)
                            .map(|(mut out, engine)| {
                                out.wanted_channels = *need;
                                (out, engine)
                            })
                            .map_err(|_| first)
                    }
                    r => r,
                };
                opened.push((name.clone(), got));
            }
            // The system default output stands in for devices that failed.
            let failed = opened.iter().any(|(_, r)| r.is_err());
            let default_open = has_default || opened.iter().any(|(n, r)| n.is_empty() && r.is_ok());
            // Any channel count will do: a stand-in on one channel plays in mono.
            if failed && !default_open {
                opened.push((String::new(), open("", 1)));
            }
            let found = to_resolve.map(|(project, dir)| resolve_all(&project, dir.as_deref()));
            let _ = tx.send((opened, found));
            repaint();
        }));
    }

    /// Routes `outputs` on the streams open now, until the rebuild is done: an output
    /// as it was keeps its route (unless its stream is in `dead`); one that changed
    /// plays on an open stream that has its channels and stays, or nowhere (its carts
    /// are refused) until its device is open. So a cart fired meanwhile is never heard
    /// where its letter used to be, nor on another output's channels.
    fn route_meanwhile(&self, outputs: &[crate::prefs::OutputPref], dead: &[usize]) {
        let mut c = self.lock();
        let routes = self.meanwhile_routes(c.routes(), outputs, dead);
        c.set_routes(routes);
    }

    /// Whether `outputs` leave the stand-in (the system default stream, which plays on
    /// its first two channels) no safe place: an output takes either of them.
    pub(crate) fn stand_in_taken(&self, outputs: &[crate::prefs::OutputPref], dead: &[usize]) -> bool {
        outputs.iter().any(|o| {
            o.first_channel < 2
                && self.audio_keys.iter().zip(&self.audio).enumerate().any(|(i, (k, a))| {
                    !dead.contains(&i)
                        && k.is_empty()
                        && (o.device.is_empty() || same_device(a, &o.device))
                })
        })
    }

    fn meanwhile_routes(
        &self,
        now: &[Route],
        outputs: &[crate::prefs::OutputPref],
        dead: &[usize],
    ) -> Vec<Route> {
        let need = |name: &str| {
            outputs
                .iter()
                .filter(|o| o.device == name)
                .map(|o| o.first_channel + o.channels)
                .max()
                .unwrap_or(0)
        };
        let streams = || self.audio_keys.iter().zip(&self.audio).enumerate();
        let stand_in_taken = self.stand_in_taken(outputs, dead);
        outputs
            .iter()
            .enumerate()
            .map(|(j, o)| {
                let kept = (self.watch.routed.get(j) == Some(o))
                    .then(|| now.get(j).copied())
                    .flatten()
                    .filter(|r| !dead.contains(&r.engine))
                    .filter(|_| !(stand_in_taken && self.watch.rerouted.contains(&j)));
                kept.or_else(|| {
                    streams()
                        .find(|(i, (k, a))| {
                            !dead.contains(i)
                                && **k == o.device
                                && a.wanted_channels >= need(&o.device)
                                && o.first_channel + o.channels <= a.channels
                        })
                        .map(|(i, _)| Route {
                            engine: i,
                            offset: o.first_channel,
                            channels: o.channels,
                        })
                })
                .unwrap_or(Route::SILENT)
            })
            .collect()
    }

    /// Runs `task` on the audio helper thread, which stays alive: streams are made
    /// there, and some audio objects belong to the thread that made them.
    fn audio_task(&mut self, task: AudioTask) {
        let task = match &self.watch.tasks {
            Some(tx) => match tx.send(task) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => task,
        };
        let (tx, rx) = mpsc::channel::<AudioTask>();
        let spawned = std::thread::Builder::new()
            .name("bubble-audio-open".into())
            .spawn(move || {
                for task in rx {
                    task();
                }
            });
        match spawned {
            Ok(_) => {
                let _ = tx.send(task);
                self.watch.tasks = Some(tx);
            }
            Err(e) => {
                crate::log::info(&format!("no audio helper thread: {e}"));
                task();
            }
        }
    }

    /// Takes the streams opened in the background and routes the outputs to them, all
    /// under one hold of the session's lock.
    fn finish_rebuild(&mut self, job: Rebuild, mut results: Opened) {
        crate::log::info(&format!(
            "audio outputs opened in {:.2} s",
            job.since.elapsed().as_secs_f32()
        ));
        let Rebuild {
            outputs,
            devices,
            dead,
            moving,
            keep,
            ..
        } = job;
        let ctrl = self.ctrl.clone();
        let mut c = super::Held::new(ctrl.lock().unwrap_or_else(|p| p.into_inner()));
        let engines = c.detach_engines();
        let keys = std::mem::take(&mut self.audio_keys);
        let streams = std::mem::take(&mut self.audio);
        let mut retire: Retired = Vec::new();
        let mut old = Vec::new();
        let mut moved_playing = Vec::new();
        for (i, ((key, out), engine)) in keys.into_iter().zip(streams).zip(engines).enumerate() {
            let mut playing = false;
            engine.status().for_each_voice(|_| playing = true);
            if keep && playing && moving.contains(&i) {
                moved_playing.push((key, out, engine));
                continue;
            }
            // The system default may be needed as the fallback.
            if keep
                && !dead.contains(&i)
                && (key.is_empty() || devices.iter().any(|(d, _)| *d == key))
            {
                old.push((key, out, engine));
            } else {
                retire.push((out, engine));
            }
        }
        let mut take = |name: &str| {
            results
                .iter()
                .position(|(n, _)| n == name)
                .map(|i| results.remove(i).1)
        };

        self.output_errors.clear();
        self.audio_error = None;
        let mut engines = Vec::new();
        let mut opened: Vec<Option<usize>> = Vec::new(); // device index → engine index
        let mut failed: Vec<String> = Vec::new();
        for (name, need) in &devices {
            if let Some(i) = old
                .iter()
                .position(|(k, out, _)| k == name && out.wanted_channels >= *need)
            {
                let (k, out, engine) = old.remove(i);
                opened.push(Some(engines.len()));
                engines.push(engine);
                self.audio.push(out);
                self.audio_keys.push(k);
                continue;
            }
            match take(name) {
                Some(Ok((out, engine))) => {
                    log_opened(&out);
                    opened.push(Some(engines.len()));
                    engines.push(engine);
                    self.audio.push(out);
                    self.audio_keys.push(name.clone());
                }
                Some(Err(e)) => {
                    opened.push(None);
                    failed.push(name.clone());
                    self.output_errors
                        .push(format!("{}: {e}", shown_device(name)));
                }
                // It died after the job began; the job that follows opens it.
                None => {
                    opened.push(None);
                    failed.push(name.clone());
                    self.output_errors
                        .push(format!("{}: reopening", shown_device(name)));
                }
            }
        }

        // The system default output stands in for devices that failed.
        // Never a stream on a device that has just failed: it is going too.
        let on_failed = |out: &AudioOutput| failed.iter().any(|f| same_device(out, f));
        let mut fallback = None;
        if !failed.is_empty() {
            fallback = self
                .audio_keys
                .iter()
                .zip(&self.audio)
                .position(|(k, out)| k.is_empty() && !on_failed(out));
            if fallback.is_none() {
                let reused = old
                    .iter()
                    .position(|(k, out, _)| k.is_empty() && !on_failed(out));
                let got = match reused {
                    Some(i) => {
                        let (_, out, engine) = old.remove(i);
                        Some((out, engine))
                    }
                    None => take("").and_then(Result::ok),
                };
                if let Some((out, engine)) = got {
                    log_opened(&out);
                    fallback = Some(engines.len());
                    engines.push(engine);
                    self.audio.push(out);
                    self.audio_keys.push(String::new());
                }
            }
        }
        // The stand-in for a device that came back, with carts still playing on it
        // (fired while the device was being opened): kept, unrouted, until they finish,
        // never closed under them. Stops and fades still reach it (they go to every
        // engine).
        self.watch.linger = false;
        // A stream moving to a new system default with carts fired on it meanwhile:
        // kept, unrouted, the same way.
        for (k, out, engine) in moved_playing {
            engines.push(engine);
            self.audio.push(out);
            self.audio_keys.push(k);
            self.watch.linger = true;
        }
        if !self.watch.linger
            && keep
            && let Some(i) = old.iter().position(|(k, _, engine)| {
                let mut playing = false;
                engine.status().for_each_voice(|_| playing = true);
                k.is_empty() && playing
            })
        {
            let (k, out, engine) = old.remove(i);
            engines.push(engine);
            self.audio.push(out);
            self.audio_keys.push(k);
            self.watch.linger = true;
        }
        retire.extend(old.into_iter().map(|(_, out, engine)| (out, engine)));

        self.watch.missing = failed.iter().filter(|n| !n.is_empty()).cloned().collect();
        // The system default failed, for an output set to it or as the stand-in: tried
        // again by `watch_audio`, waiting longer each time it fails.
        let default_failed =
            failed.iter().any(|n| n.is_empty()) || (!failed.is_empty() && fallback.is_none());
        self.watch.default_retry = default_failed.then(|| {
            let wait = self
                .watch
                .default_retry
                .map_or(WATCH_EVERY, |(_, w)| (w * 2).min(RETRY_MAX));
            (Instant::now() + wait, wait)
        });
        self.watch.back = false;
        self.watch.returned.clear();
        self.watch.rerouted.clear();
        self.watch.fallback = fallback.map(|i| self.audio[i].device_name.clone());
        if engines.is_empty() {
            self.audio_error = Some(
                self.output_errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "no output device".into()),
            );
            // No outputs at all: the plays on the old ones are over (the Playout Log
            // says so, rather than showing them playing).
            c.attach_outputs(Vec::new(), Vec::new());
            self.watch.routed.clear();
        } else {
            // The stand-in plays on its device's first two channels. It is never
            // used where an output that is playing there takes either of them: a
            // missing output's carts must not be heard on another output (the default
            // device can be a studio's feed to air).
            // The stream an output plays on: its device's, when that has its channels.
            let playing_on = |o: &crate::prefs::OutputPref| {
                let d = devices.iter().position(|(n, _)| *n == o.device).unwrap_or(0);
                opened[d].filter(|&e| {
                    self.audio
                        .get(e)
                        .is_some_and(|a| o.first_channel + o.channels <= a.channels)
                })
            };
            let stand_in = fallback.filter(|&f| {
                let id = |e: usize| self.audio.get(e).and_then(|a| a.device_id.clone());
                !outputs.iter().any(|o| {
                    playing_on(o).is_some_and(|e| {
                        o.first_channel < 2 && (e == f || (id(e).is_some() && id(e) == id(f)))
                    })
                })
            });
            self.watch.fallback = stand_in.map(|i| self.audio[i].device_name.clone());
            let routes = outputs
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    let d = devices
                        .iter()
                        .position(|(n, _)| *n == o.device)
                        .unwrap_or(0);
                    // Open, but without this output's channels.
                    let short = opened[d]
                        .and_then(|e| self.audio.get(e))
                        .filter(|a| o.first_channel + o.channels > a.channels)
                        .map(|a| a.channels);
                    match playing_on(o) {
                        Some(engine) => Route {
                            engine,
                            offset: o.first_channel,
                            channels: o.channels,
                        },
                        None => {
                            self.watch.rerouted.push(i);
                            let letter = bubble_project::output_letter(i);
                            let to = match &self.watch.fallback {
                                Some(f) => format!("plays on {f} until it returns"),
                                None => "silent until it returns".into(),
                            };
                            self.output_errors.push(match short {
                                Some(n) => format!(
                                    "Output {letter} ({} {}) {}: the device has {n} channel{}",
                                    shown_device(&o.device),
                                    o.channel_text(),
                                    match &self.watch.fallback {
                                        Some(f) => format!("plays on {f}"),
                                        None => "is silent".into(),
                                    },
                                    if n == 1 { "" } else { "s" }
                                ),
                                None => {
                                    format!("Output {letter} ({}) {to}", shown_device(&o.device))
                                }
                            });
                            match stand_in {
                                // Stereo, or mono on a one-channel device.
                                Some(engine) => Route {
                                    engine,
                                    offset: 0,
                                    channels: self.audio.get(engine).map_or(2, |a| a.channels.min(2)),
                                },
                                None => Route::SILENT,
                            }
                        }
                    }
                })
                .collect();
            c.attach_outputs(engines, routes);
            // The outputs changed while this job ran (the job that follows opens what
            // they need): until then they play only where they safely can.
            let now = self.prefs.playing_outputs();
            if now != outputs {
                self.watch.routed = outputs;
                let routes = self.meanwhile_routes(c.routes(), &now, &[]);
                c.set_routes(routes);
            }
            self.watch.routed = now;
        }
        drop(c);
        let lost = std::mem::take(&mut self.watch.lost);
        let restarted = std::mem::take(&mut self.watch.restarted);
        let cut = std::mem::take(&mut self.watch.cut);
        // A stream that died while this job ran is reopened by the job that follows:
        // what it stopped is kept for that one to report, not lost with this one.
        if self.watch.again.is_some() && !self.output_errors.is_empty() {
            self.watch.lost = lost;
            self.watch.restarted = restarted;
            self.watch.cut = cut;
            for e in self.output_errors.iter().chain(self.audio_error.iter()) {
                crate::log::info(&format!("audio problem: {e}"));
            }
            if !retire.is_empty() {
                self.audio_task(Box::new(move || retire_streams(retire)));
            }
            self.watch.beats.clear();
            if let Some(keep) = self.watch.again.take() {
                self.rebuild_audio(&[], keep);
            }
            return;
        }
        for l in &lost {
            crate::log::info(l);
        }
        // Reopened as it was: said for a moment if carts were cut off, otherwise only
        // logged. A problem that remains stays shown until it is sorted out.
        if self.output_errors.is_empty() && self.audio_error.is_none() {
            if !lost.is_empty() {
                crate::log::info(&format!(
                    "audio restarted on {} ({})",
                    outputs_text(&restarted),
                    if cut { "carts were playing" } else { "nothing was playing" }
                ));
                self.audio_recovered = Some((Instant::now(), restarted, cut));
            }
        } else {
            self.output_errors.splice(0..0, lost);
        }
        for e in self.output_errors.iter().chain(self.audio_error.iter()) {
            crate::log::info(&format!("audio problem: {e}"));
        }
        // A stream that is gone may wait on its device while closing: not on this thread.
        if !retire.is_empty() {
            self.audio_task(Box::new(move || retire_streams(retire)));
        }
        self.watch.beats.clear();
        self.ask_volume();
        if let Some(keep) = self.watch.again.take() {
            self.rebuild_audio(&[], keep);
        }
    }

    /// Open devices whose system volume is below full or muted: (index into the
    /// streams, device name, "-12 dB, muted").
    pub fn volume_warnings(&self) -> Vec<(usize, String, String)> {
        if self.prefs.skip_volume_check {
            return Vec::new();
        }
        self.audio
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                a.volume
                    .filter(|v| !v.is_full())
                    .map(|v| (i, a.device_name.clone(), v.describe()))
            })
            .collect()
    }

    /// The check was turned on or off (Settings ▸ Audio): turned on, devices below full
    /// are asked about at once.
    pub fn volume_check_changed(&mut self) {
        self.volume_asked.clear();
        self.ask_volume();
    }

    /// Asks about devices below full volume, once for each set of them.
    fn ask_volume(&mut self) {
        let low = self.volume_warnings();
        let names: Vec<String> = low.iter().map(|(_, n, _)| n.clone()).collect();
        if low.is_empty() {
            self.volume_asked.clear();
            self.prompts.volume_low = None;
        } else if names != self.volume_asked {
            self.volume_asked = names;
            self.prompts.volume_low =
                Some(low.into_iter().map(|(_, n, d)| (n, d)).collect());
        }
    }

    /// Sets every open device that is below full volume, or muted, to full and unmuted,
    /// on the audio helper thread (the system can take a moment).
    pub fn set_full_volume(&mut self) {
        self.prompts.volume_low = None;
        let mut ids = Vec::new();
        for (i, _, _) in self.volume_warnings() {
            let a = &mut self.audio[i];
            if let Some(id) = a.device_id.clone() {
                ids.push((a.device_name.clone(), id));
                // As it will be; the status line clears now.
                a.volume = Some(bubble_engine::device_volume::DeviceVolume {
                    scalar: 1.0,
                    db: Some(0.0),
                    muted: false,
                });
            }
        }
        self.audio_task(Box::new(move || {
            for (name, id) in ids {
                match bubble_engine::device_volume::set_full(&id) {
                    Ok(()) => crate::log::info(&format!("audio device {name}: volume set to full")),
                    Err(e) => crate::log::info(&format!("audio device {name}: {e}")),
                }
            }
        }));
    }

    /// Open devices the system runs at another rate than Bubble's mixer (where setting
    /// it failed): (device key as in the outputs, its name, its rate).
    /// Their audio is converted twice, once by Bubble and again by the system.
    pub fn rate_mismatches(&self) -> Vec<(String, String, u32)> {
        self.audio_keys
            .iter()
            .zip(&self.audio)
            .filter_map(|(k, a)| {
                a.device_rate
                    .filter(|d| *d != a.sample_rate)
                    .map(|d| (k.clone(), a.device_name.clone(), d))
            })
            .collect()
    }

    /// Once per frame: reacts to failed streams and reconnects returning devices.
    /// Returns when it next needs to run while a device is missing (the interface
    /// should wake by then).
    pub fn watch_audio(&mut self) -> Option<Duration> {
        if let Some(result) = self.watch.job.as_ref().map(|j| j.rx.try_recv()) {
            match result {
                Ok((opened, found)) => {
                    if let Some(job) = self.watch.job.take() {
                        if let Some(found) = found {
                            self.lock().use_resolved(found);
                        }
                        self.finish_rebuild(job, opened);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    // The helper thread died opening them: nothing arrived.
                    if let Some(job) = self.watch.job.take() {
                        crate::log::info("the audio helper thread stopped");
                        self.watch.tasks = None;
                        self.finish_rebuild(job, Vec::new());
                    }
                }
            }
        }
        let mut dead = Vec::new();
        let mut lost = Vec::new();
        for (i, a) in self.audio.iter().enumerate() {
            for p in a.take_problems() {
                match p {
                    StreamProblem::Fatal(msg) => {
                        if !dead.contains(&i) {
                            dead.push(i);
                            lost.push(format!("Audio stopped on {}: {msg}", a.device_name));
                        }
                    }
                    StreamProblem::Warning(msg) => {
                        if self
                            .watch
                            .problem_logged
                            .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
                        {
                            self.watch.problem_logged = Some(Instant::now());
                            crate::log::info(&format!("audio on {}: {msg}", a.device_name));
                        }
                    }
                }
            }
        }
        self.watch_streams(&mut dead, &mut lost);
        if !dead.is_empty() {
            self.watch.lost.extend(lost);
            // Which outputs these streams carried (a stream is one device), and whether
            // carts were playing: nothing is said afterwards if nothing was cut off.
            let outputs = self.prefs.playing_outputs();
            let mut named = Vec::new();
            for i in &dead {
                if let Some(key) = self.audio_keys.get(*i) {
                    for (j, o) in outputs.iter().enumerate() {
                        if o.device == *key {
                            named.push(j);
                        }
                    }
                    // The system default also carries the outputs rerouted onto it.
                    if key.is_empty() {
                        named.extend(self.watch.rerouted.iter().copied());
                    }
                }
            }
            self.watch.restarted.extend(named);
            self.watch.restarted.sort_unstable();
            self.watch.restarted.dedup();
            // Only the stopped streams count: a cart on a healthy output was not cut off.
            // A dead engine's status still holds the voices it last played.
            let playing = {
                let c = self.lock();
                dead.iter().any(|i| {
                    c.engines().get(*i).is_some_and(|e| {
                        let mut any = false;
                        e.status().for_each_voice(|_| any = true);
                        any
                    })
                })
            };
            self.watch.cut |= playing;
            self.rebuild_audio(&dead, true);
        }

        // A stand-in kept for carts still playing on it: closed once they have finished.
        if self.watch.linger && self.watch.job.is_none() && self.lingering_idle() {
            self.rebuild_audio(&[], true);
        }
        // Windows and macOS: streams on the system default are opened on the device
        // that was the default then, so a new default is followed here (see
        // `default_endpoint`).
        let on_default = cfg!(any(windows, target_os = "macos"))
            && self.audio_keys.iter().any(|k| k.is_empty());
        if self.watch.missing.is_empty() && self.watch.default_retry.is_none() && !on_default {
            self.watch.pending = None;
            // Still watching while a kept stand-in waits for its carts.
            return self.watch.linger.then_some(WATCH_EVERY);
        }
        // Ask for the device list and the default off the UI thread; it can be slow.
        if let Some(rx) = &self.watch.pending {
            match rx.try_recv() {
                Ok((names, default)) => {
                    self.watch.pending = None;
                    if let Some(names) = names {
                        let returned: Vec<String> = self
                            .watch
                            .missing
                            .iter()
                            .filter(|m| names.contains(m))
                            .cloned()
                            .collect();
                        if !returned.is_empty() {
                            self.watch.back = true;
                            self.watch.returned = returned;
                        }
                    }
                    self.follow_default(default);
                }
                Err(mpsc::TryRecvError::Disconnected) => self.watch.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        } else if !self.watch.back && self.watch.last.is_none_or(|t| t.elapsed() >= WATCH_EVERY) {
            self.watch.last = Some(Instant::now());
            let list = !self.watch.missing.is_empty();
            let (tx, rx) = mpsc::channel();
            let repaint = self.repaint.clone();
            // A thread that cannot start skips this check (the next is 2 s on); a panic
            // here would end Bubble.
            let started = std::thread::Builder::new().name("bubble-default-check".into()).spawn(move || {
                let names = list.then(|| {
                    list_output_devices()
                        .map(|l| l.into_iter().map(|d| d.name).collect())
                        .unwrap_or_default()
                });
                let _ = tx.send((names, default_output_id()));
                repaint();
            });
            // Logged once per run of failures, not every 2 s.
            static FAILING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            match started {
                Ok(_) => {
                    self.watch.pending = Some(rx);
                    FAILING.store(false, std::sync::atomic::Ordering::Relaxed);
                }
                Err(e) => {
                    if !FAILING.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        crate::log::info(&format!("could not start the default output check: {e}"));
                    }
                }
            }
        }
        // Switch back as soon as nothing would be cut off (owner's option A, B-037).
        if self.watch.back && self.watch.job.is_none() && self.reconnect_cuts_nothing() {
            self.rebuild_audio(&[], true);
        }
        Some(WATCH_EVERY)
    }

    /// With the current default output's id: tries again to open a system default that
    /// failed, once its wait is over and there is a default; and moves a stream opened on
    /// an earlier default to the new one once nothing is playing on it, so carts are not
    /// cut off (a default that went away takes its stream with it, and that stream is
    /// reopened at once).
    fn follow_default(&mut self, default: Option<String>) {
        if self.watch.job.is_some() {
            return;
        }
        let Some(default) = default else {
            return;
        };
        if self
            .watch
            .default_retry
            .is_some_and(|(at, _)| Instant::now() >= at)
        {
            crate::log::info("trying the system default output again");
            self.rebuild_audio(&[], true);
            return;
        }
        // Windows and macOS: a stream stays on the device it was opened on (on a Mac,
        // checked 2026-12-20), so a new default is followed here.
        if !cfg!(any(windows, target_os = "macos")) {
            return;
        }
        let moved: Vec<usize> = self
            .audio_keys
            .iter()
            .zip(&self.audio)
            .enumerate()
            .filter(|(_, (k, out))| {
                k.is_empty() && out.device_id.as_ref().is_some_and(|id| *id != default)
            })
            .map(|(i, _)| i)
            .collect();
        if moved.is_empty() || self.watch.linger {
            return;
        }
        let playing = {
            let c = self.lock();
            moved.iter().any(|i| {
                c.engines().get(*i).is_some_and(|e| {
                    let mut any = false;
                    e.status().for_each_voice(|_| any = true);
                    any
                })
            })
        };
        if !playing {
            crate::log::info("the system default output changed: moving to it");
            self.rebuild_moving(&[], &moved, true);
        }
    }

    /// Reopens a stream whose audio callback has stopped with nothing said (a hung driver,
    /// a failed audio thread), and counts dropouts. A live stream's callback runs all the
    /// time, even with nothing playing.
    fn watch_streams(&mut self, dead: &mut Vec<usize>, lost: &mut Vec<String>) {
        let (counts, dropouts, detail): (Vec<u64>, u64, Vec<bubble_engine::Diagnostics>) = {
            let c = self.lock();
            (
                c.engines()
                    .iter()
                    .map(|e| e.status().callback_count())
                    .collect(),
                c.engines().iter().map(|e| e.status().dropouts()).sum(),
                c.engines()
                    .iter()
                    .map(|e| e.status().diagnostics())
                    .collect(),
            )
        };
        if dropouts > self.watch.dropouts_seen {
            self.dropouts += dropouts - self.watch.dropouts_seen;
            self.dropout_at = Some(Instant::now());
            // Which kind: the device ran out (an xrun) or the disk was late (a long
            // file), with the longest callback so far against its time to fill.
            let kinds: Vec<String> = detail
                .iter()
                .map(|d| {
                    let budget_us =
                        d.last_callback_frames as u64 * 1_000_000 / d.sample_rate.max(1) as u64;
                    format!(
                        "xruns {}, disk late {} ({} frames), longest callback {} µs of {} µs",
                        d.xruns,
                        d.stream_underruns,
                        d.stream_underrun_frames,
                        d.max_process_ns / 1000,
                        budget_us
                    )
                })
                .collect();
            // A late disk read: the slowest the reader was lately, and at what.
            let slow = self
                .lock()
                .take_slowest_read()
                .map_or(String::new(), |(d, what, file)| {
                    format!("; slowest disk step {} ms {what} {file}", d.as_millis())
                });
            crate::log::info(&format!(
                "audio dropout ({} so far): {}{slow}",
                self.dropouts,
                kinds.join("; ")
            ));
        }
        // The playout log says what ran short.
        let causes = detail.iter().fold((0, 0, 0), |a, d| {
            (
                a.0 + d.xruns,
                a.1 + d.stream_underruns,
                a.2 + d.stream_underrun_frames,
            )
        });
        let seen = self.watch.causes_seen;
        if causes.0 > seen.0 || causes.1 > seen.1 {
            let rate = detail.first().map_or(48_000, |d| d.sample_rate.max(1)) as u64;
            let mut c = self.lock();
            for _ in seen.0..causes.0.min(seen.0 + 5) {
                c.log_dropout("Device ran short".into());
            }
            if causes.1 > seen.1 {
                let ms = causes.2.saturating_sub(seen.2) * 1000 / rate;
                let n = causes.1 - seen.1;
                c.log_dropout(if n == 1 {
                    format!("Long file read late \u{b7} {ms} ms lost")
                } else {
                    format!("Long file read late ({n} times) \u{b7} {ms} ms lost")
                });
            }
        }
        self.watch.causes_seen = causes;
        self.watch.dropouts_seen = dropouts;

        let failed = self.lock().take_read_failure();
        if let Some(path) = failed {
            crate::log::info(&format!("could not read while playing: {path}"));
            self.read_failure = Some((path, Instant::now()));
        }
        if self
            .read_failure
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > PROBLEM_SHOWN)
        {
            self.read_failure = None;
        }

        let now = Instant::now();
        let gap = self.watch.checked.is_none_or(|t| now - t > CHECKS_GAP);
        self.watch.checked = Some(now);
        if gap || self.watch.job.is_some() || self.watch.beats.len() != counts.len() {
            self.watch.beats = counts.iter().map(|n| (*n, now)).collect();
            return;
        }
        for (i, (beat, n)) in self.watch.beats.iter_mut().zip(&counts).enumerate() {
            if beat.0 != *n {
                *beat = (*n, now);
            } else if now - beat.1 > STUCK_AFTER && !dead.contains(&i) {
                dead.push(i);
                if let Some(a) = self.audio.get(i) {
                    lost.push(format!(
                        "Audio stopped on {}: the device stopped responding",
                        a.device_name
                    ));
                }
            }
        }
    }

    /// Whether taking a returned device back now would cut nothing off. Streams still
    /// running are kept, and their carts play on; the only one closed is the system
    /// default standing in for the missing device, unless an output plays there anyway.
    /// So it waits only while carts play on that stand-in (those of the outputs that
    /// were moved onto it), not for silence everywhere.
    /// Whether the streams kept only for carts still playing on them (no output plays
    /// there) have nothing playing any more.
    fn lingering_idle(&self) -> bool {
        let c = self.lock();
        c.engines().iter().enumerate().all(|(i, e)| {
            let mut playing = false;
            e.status().for_each_voice(|_| playing = true);
            !playing || c.routes().iter().any(|r| r.engine == i)
        })
    }

    fn reconnect_cuts_nothing(&self) -> bool {
        if self.prefs.playing_outputs().iter().any(|o| o.device.is_empty()) {
            return true;
        }
        let Some(i) = self.audio_keys.iter().position(|k| k.is_empty()) else {
            return true;
        };
        let c = self.lock();
        c.engines().get(i).is_none_or(|e| {
            let mut playing = false;
            e.status().for_each_voice(|_| playing = true);
            !playing
        })
    }

    /// Whether carts on `output` ("A", "B", …) are playing on the fallback.
    /// Also true for a letter not set up on this machine, and for an output on the
    /// test device (both play on Output A).
    pub fn is_rerouted(&self, output: &str) -> bool {
        bubble_project::output_index(output).is_some_and(|i| {
            !self.output_set_up(i)
                || self.watch.rerouted.contains(&i)
                || self.on_test_device(i)
        })
    }

    /// Whether output `index` (0 = A) is on the test device (it plays on Output A).
    pub fn on_test_device(&self, index: usize) -> bool {
        index > 0
            && self
                .prefs
                .effective_outputs()
                .get(index)
                .is_some_and(|o| o.is_test_device())
    }

    /// Says once in the log which outputs are on the test device.
    pub(crate) fn log_test_device(&self) {
        let on: Vec<usize> = (1..self.prefs.effective_outputs().len())
            .filter(|i| self.on_test_device(*i))
            .collect();
        if !on.is_empty() {
            crate::log::info(&format!(
                "{} on the test device: {} tiles play on Output A",
                outputs_text(&on),
                if on.len() > 1 { "their" } else { "its" }
            ));
        }
    }

    /// Whether output `index` (0 = A) is set up on this machine: in the list, and not
    /// a deleted output's place kept for the letters after it.
    pub fn output_set_up(&self, index: usize) -> bool {
        index == 0
            || self
                .prefs
                .outputs
                .get(index)
                .is_some_and(|o| !o.is_not_set_up())
    }

    /// Status-bar text while a device is missing: by output letter ("Output A not
    /// available"), which the operator knows; device names are long and were cut off.
    pub fn audio_notice(&self) -> Option<String> {
        // An output on the system default that failed is not a missing device (it has
        // no name to wait for), but its output is still named as not available.
        if self.watch.missing.is_empty() && self.watch.rerouted.is_empty() {
            return None;
        }
        // When a device returns, only the outputs on it are named as back.
        let outputs = self.prefs.playing_outputs();
        let shown: Vec<usize> = self
            .watch
            .rerouted
            .iter()
            .copied()
            .filter(|i| {
                !self.watch.back
                    || outputs
                        .get(*i)
                        .is_some_and(|o| self.watch.returned.contains(&o.device))
            })
            .collect();
        let outs = if shown.is_empty() {
            self.watch.missing.join(", ")
        } else {
            outputs_text(&shown)
        };
        Some(if self.watch.back {
            format!(
                "{outs} {} back; reconnecting when {} tiles have finished",
                if shown.len() > 1 { "are" } else { "is" },
                if shown.len() > 1 { "their" } else { "its" }
            )
        } else {
            format!("{outs} not available")
        })
    }

    /// Settings ▸ Audio: the note for output `index` (0 = A) while it plays elsewhere.
    pub fn reroute_note(&self, index: usize) -> Option<String> {
        if !self.watch.rerouted.contains(&index) {
            return None;
        }
        Some(match self.watch.fallback {
            Some(_) => "Not available: its tiles play on the default output until it returns.",
            None => "Not available: its tiles are silent until it returns.",
        }
        .into())
    }
}

/// "Output A", "Outputs A and B", "Outputs A, B and C" (0 = A).
pub fn outputs_text(outputs: &[usize]) -> String {
    let letters: Vec<String> = outputs
        .iter()
        .map(|i| bubble_project::output_letter(*i).to_string())
        .collect();
    match letters.as_slice() {
        [] => "An output".into(),
        [one] => format!("Output {one}"),
        [rest @ .., last] => format!("Outputs {} and {last}", rest.join(", ")),
    }
}

fn shown_device(name: &str) -> &str {
    if name.is_empty() {
        if cfg!(target_os = "macos") { "System Default" } else { "System default" }
    } else {
        name
    }
}
