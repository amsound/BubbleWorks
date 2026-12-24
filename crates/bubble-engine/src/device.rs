//! Audio output through cpal. The stream keeps running (outputting silence when
//! idle) so the first trigger never waits for device start-up.

// Runs on the audio thread: nothing here may panic by design.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, FromSample, SampleFormat, SizedSample, StreamConfig};

use std::sync::atomic::AtomicU64;

use crate::callback_watch::{CallbackWatch, Heard, SAME_EVENT_MS, Verdict, claim_event, heard};
use crate::events::{DropoutEvent, DropoutKind};
use crate::engine::{Engine, EngineConfig, EngineHandle};
use crate::mixer::Mixer;
use crate::status::EngineStatus;

#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("no output device available")]
    NoDevice,
    #[error("output device '{0}' not found")]
    NotFound(String),
    #[error("audio backend error: {0}")]
    Backend(String),
    #[error("unsupported sample format {0}")]
    UnsupportedFormat(String),
}

fn backend<E: std::fmt::Display>(e: E) -> DeviceError {
    DeviceError::Backend(e.to_string())
}

/// One available output device.
#[derive(Clone, Debug)]
pub struct OutputDeviceInfo {
    pub name: String,
    pub id: String,
    pub is_default: bool,
    pub default_sample_rate: Option<u32>,
    pub default_channels: Option<u16>,
    /// Most output channels any supported configuration offers.
    pub max_channels: u16,
    /// Whether 48 kHz is among the supported rates.
    pub supports_48k: bool,
}

/// A test aid: `BUBBLE_TEST_DEVICE=<channels>` adds an output device with that many
/// channels (1–64) that plays nowhere, so outputs and meters wider than the hardware
/// (5.1) can be seen working. Its name, and channel count.
pub fn test_device() -> Option<(String, u16)> {
    let n: u16 = std::env::var("BUBBLE_TEST_DEVICE").ok()?.trim().parse().ok()?;
    (1..=64)
        .contains(&n)
        .then(|| (format!("Test device ({n} channels, silent)"), n))
}

/// Lists output devices of the default host.
pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>, DeviceError> {
    let mut out = list_host_devices()?;
    if let Some((name, n)) = test_device() {
        out.push(OutputDeviceInfo {
            id: name.clone(),
            name,
            is_default: false,
            default_sample_rate: Some(48_000),
            default_channels: Some(n),
            max_channels: n,
            supports_48k: true,
        });
    }
    Ok(out)
}

fn list_host_devices() -> Result<Vec<OutputDeviceInfo>, DeviceError> {
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());
    let mut out = Vec::new();
    for dev in host.output_devices().map_err(backend)? {
        let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
        let name = dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| id.clone());
        let cfg = dev.default_output_config().ok();
        let ranges: Vec<_> = dev
            .supported_output_configs()
            .map(|c| c.collect())
            .unwrap_or_default();
        let max_channels = ranges
            .iter()
            .map(|c| c.channels())
            .max()
            .or(cfg.as_ref().map(|c| c.channels()))
            .unwrap_or(2);
        let supports_48k = ranges
            .iter()
            .any(|c| c.min_sample_rate() <= 48_000 && 48_000 <= c.max_sample_rate());
        out.push(OutputDeviceInfo {
            max_channels,
            supports_48k,
            is_default: Some(&id) == default_id.as_ref(),
            name,
            id,
            default_sample_rate: cfg.as_ref().map(|c| c.sample_rate()),
            default_channels: cfg.as_ref().map(|c| c.channels()),
        });
    }
    Ok(out)
}

/// The system's id for the current default output (as `AudioOutput::device_id`), or
/// `None` when there is none.
pub fn default_output_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    crate::device_rate::own_notice_thread();
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.id().to_string())
}

/// The system default output, to open.
///
/// Windows: the device that is the default now, opened as any named device is. cpal
/// opens "the default" through a different Windows call (ActivateAudioInterfaceAsync)
/// which, just after the default device was unplugged, failed with "Cannot change
/// thread mode after it is set" and left the outputs on it silent. Following a new
/// default is Bubble's job instead (`Core::watch_audio`), as for any device.
///
/// macOS: likewise, by its id. cpal's own default device is opened as a unit that follows
/// the system default by itself, which would move a playing cart to a new default at once
/// (AirPods connecting, a change in Control Centre); Bubble moves only when nothing plays.
fn default_endpoint(host: &cpal::Host) -> Result<cpal::Device, DeviceError> {
    let default = host.default_output_device().ok_or(DeviceError::NoDevice)?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        let id = default.id().map_err(backend)?;
        host.output_devices()
            .map_err(backend)?
            .find(|d| d.id().is_ok_and(|i| i == id))
            .ok_or(DeviceError::NoDevice)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    Ok(default)
}

/// Requested output settings. `None` fields use the device defaults.
#[derive(Clone, Debug, Default)]
pub struct OutputRequest {
    /// Device name (as listed) or `None` for the system default.
    pub device_name: Option<String>,
    pub sample_rate: Option<u32>,
    /// At least this many output channels (for outputs beyond channels 1–2).
    pub min_channels: Option<u16>,
    /// Fixed callback size in frames; `None` = backend default.
    pub buffer_frames: Option<u32>,
    pub voices: Option<usize>,
}

/// Asynchronous stream problems reported by the backend.
#[derive(Clone, Debug)]
pub enum StreamProblem {
    /// The device disappeared or the stream died; the output must be reopened.
    Fatal(String),
    /// Recoverable glitch (underrun, route change).
    Warning(String),
    /// macOS: something else changed the device's rate (to this, if known), and the
    /// stream plays on, macOS converting.
    RateChanged(Option<u32>),
}

/// A stream as Bubble holds it. On a Mac its own error callback starts it again after a
/// rate change, so it is shared with that.
#[cfg(target_os = "macos")]
type HeldStream = Arc<cpal::Stream>;
#[cfg(not(target_os = "macos"))]
type HeldStream = cpal::Stream;

/// macOS: where a stream's error callback finds the stream, once it is made.
#[cfg(target_os = "macos")]
type StreamSlot = Arc<std::sync::OnceLock<std::sync::Weak<cpal::Stream>>>;

/// macOS: the wait between tries at starting a stream again after a rate change.
#[cfg(target_os = "macos")]
const RESTART_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// macOS: starts a stream again, in up to three tries: the device may still be busy
/// changing. Called on a thread of cpal's own, so the wait holds nothing up.
#[cfg(target_os = "macos")]
fn start_again(
    mut play: impl FnMut() -> Result<(), String>,
    wait: std::time::Duration,
) -> Result<(), String> {
    for _ in 0..2 {
        if play().is_ok() {
            return Ok(());
        }
        std::thread::sleep(wait);
    }
    play()
}

/// macOS: what to report of a rate change, once the stream was started again (or not).
#[cfg(target_os = "macos")]
fn after_rate_change(resumed: Result<(), String>, rate: Option<u32>) -> StreamProblem {
    match resumed {
        Ok(()) => StreamProblem::RateChanged(rate),
        Err(e) => StreamProblem::Fatal(format!(
            "the device's rate changed and it did not start again: {e}"
        )),
    }
}

/// A running output stream with its engine. Dropping it stops audio.
pub struct AudioOutput {
    _stream: Option<HeldStream>,
    /// The test device's clock (see [`test_device`]), in place of a stream.
    _test: Option<TestClock>,
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    /// The channels it was asked for: more than `channels` when the device has fewer
    /// (reopening it would not give more).
    pub wanted_channels: u16,
    pub buffer: BufferSize,
    pub sample_format: String,
    /// Windows: the device's rate, or its mix rate if only that is off (Windows converts
    /// Bubble's audio when this differs from `sample_rate`). macOS: the device's rate,
    /// kept up to date when something else changes it ([`StreamProblem::RateChanged`]).
    pub device_rate: Option<u32>,
    /// Windows: what happened when the device's rate was set to Bubble's (for the log).
    pub rate_note: Option<String>,
    /// The system's id for the device (Windows endpoint id, macOS device UID).
    pub device_id: Option<String>,
    /// The system's volume and mute for the device when it was opened; `None` when it
    /// has no volume control of its own.
    pub volume: Option<crate::device_volume::DeviceVolume>,
    problems: mpsc::Receiver<StreamProblem>,
}

impl AudioOutput {
    /// Opens the device, builds the engine and starts the stream.
    pub fn open(req: &OutputRequest) -> Result<(AudioOutput, EngineHandle), DeviceError> {
        // Before any stream: CoreAudio's notices (a device gone, a new default) need a
        // thread of their own to reach Bubble at all.
        #[cfg(target_os = "macos")]
        crate::device_rate::own_notice_thread();
        if let Some((name, n)) = test_device()
            && req.device_name.as_deref() == Some(name.as_str())
        {
            // Like a real device, it refuses more channels than it has.
            if req.min_channels.unwrap_or(1) > n {
                return Err(DeviceError::Backend(format!(
                    "{name} cannot run {} channel(s)",
                    req.min_channels.unwrap_or(1)
                )));
            }
            return Ok(open_test(req, name, n));
        }
        let host = cpal::default_host();
        let device = match &req.device_name {
            None => default_endpoint(&host)?,
            Some(name) => host
                .output_devices()
                .map_err(backend)?
                .find(|d| {
                    d.description().map(|x| x.name() == name).unwrap_or(false)
                        || d.id().map(|i| i.to_string() == *name).unwrap_or(false)
                })
                .ok_or_else(|| DeviceError::NotFound(name.clone()))?,
        };
        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "unknown".into());
        let device_id = device.id().ok().map(|i| i.id().to_string());
        let volume = device_id
            .as_deref()
            .and_then(crate::device_volume::check);

        // Run the device at Bubble's rate, so the system does not convert again.
        #[cfg(any(windows, target_os = "macos"))]
        let (device_rate, rate_note) = match (req.sample_rate, device.id()) {
            (Some(want), Ok(id)) => {
                // Whichever of the two is off, or the device's when neither is.
                let off = |(dev, mix): (u32, u32)| if dev != want { dev } else { mix };
                let id = id.id().to_string();
                match crate::device_rate::device_rates(&id) {
                    Some((dev, mix)) if dev != want || mix != want => {
                        let before = format!("device format {dev} Hz, mix format {mix} Hz");
                        match crate::device_rate::set_device_rate(&id, want) {
                            Ok((d, m)) => (
                                Some(off((d, m))),
                                Some(format!(
                                    "{before}; asked for {want} Hz; now device format {d} Hz, \
                                     mix format {m} Hz"
                                )),
                            ),
                            Err(e) => (Some(off((dev, mix))), Some(format!("{before}; {e}"))),
                        }
                    }
                    Some((dev, mix)) => (
                        Some(dev),
                        Some(format!(
                            "device format {dev} Hz, mix format {mix} Hz; as wanted"
                        )),
                    ),
                    None => (None, Some("the system did not give the device's rate".to_string())),
                }
            }
            _ => (None, None),
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let (device_rate, rate_note): (Option<u32>, Option<String>) = (None, None);

        let default = device.default_output_config().map_err(backend)?;
        let mut sample_format = default.sample_format();
        let mut config: StreamConfig = default.config();
        let want_ch = req.min_channels.unwrap_or(0).max(1);
        if req.sample_rate.is_some() || want_ch > config.channels {
            let rate = req.sample_rate.unwrap_or(config.sample_rate);
            // Fewest channels that are enough (the default count when it is), then
            // 32-bit float, at the requested rate.
            let mut candidates: Vec<_> = device
                .supported_output_configs()
                .map_err(backend)?
                .filter(|c| {
                    c.channels() >= want_ch
                        && c.min_sample_rate() <= rate
                        && rate <= c.max_sample_rate()
                })
                .collect();
            candidates.sort_by_key(|c| {
                (
                    c.channels() != config.channels.max(want_ch),
                    c.channels(),
                    c.sample_format() != SampleFormat::F32,
                )
            });
            let chosen = candidates.into_iter().next().ok_or_else(|| {
                DeviceError::Backend(format!(
                    "{device_name} cannot run {want_ch} channel(s) at {rate} Hz"
                ))
            })?;
            sample_format = chosen.sample_format();
            config = chosen.with_sample_rate(rate).config();
        }
        if let Some(frames) = req.buffer_frames {
            config.buffer_size = BufferSize::Fixed(frames);
        }

        let mut ecfg = EngineConfig::new(config.sample_rate, config.channels);
        if let Some(v) = req.voices {
            ecfg.voices = v;
        }
        let (handle, mixer) = Engine::new(ecfg);
        let status = handle.status().clone();
        let (ptx, prx) = mpsc::channel();

        let stream = match sample_format {
            SampleFormat::F32 => build::<f32>(&device, &config, mixer, status, ptx),
            SampleFormat::I16 => build::<i16>(&device, &config, mixer, status, ptx),
            SampleFormat::I32 => build::<i32>(&device, &config, mixer, status, ptx),
            SampleFormat::U16 => build::<u16>(&device, &config, mixer, status, ptx),
            SampleFormat::F64 => build::<f64>(&device, &config, mixer, status, ptx),
            other => return Err(DeviceError::UnsupportedFormat(other.to_string())),
        }?;
        stream.play().map_err(backend)?;
        Ok((
            AudioOutput {
                _stream: Some(stream),
                _test: None,
                device_name,
                sample_rate: config.sample_rate,
                channels: config.channels,
                wanted_channels: want_ch.max(config.channels),
                buffer: config.buffer_size,
                sample_format: sample_format.to_string(),
                device_rate,
                rate_note,
                device_id,
                volume,
                problems: prx,
            },
            handle,
        ))
    }

    /// Returns stream problems reported since the last call.
    pub fn take_problems(&self) -> Vec<StreamProblem> {
        self.problems.try_iter().collect()
    }
}

/// Runs a test device's mixer in real time on its own thread, as a device would.
struct TestClock {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TestClock {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_test(req: &OutputRequest, name: String, channels: u16) -> (AudioOutput, EngineHandle) {
    let rate = req.sample_rate.unwrap_or(48_000);
    let frames = req.buffer_frames.unwrap_or(480).max(64) as usize;
    let mut ecfg = EngineConfig::new(rate, channels);
    if let Some(v) = req.voices {
        ecfg.voices = v;
    }
    let (handle, mut mixer) = Engine::new(ecfg);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let thread = std::thread::Builder::new()
        .name("bubble-test-device".into())
        .spawn(move || {
            let mut buf = vec![0.0f32; frames * channels as usize];
            let period = std::time::Duration::from_secs_f64(frames as f64 / rate as f64);
            let mut next = Instant::now();
            while !stopping.load(Relaxed) {
                mixer.process(&mut buf);
                next += period;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                } else {
                    next = Instant::now();
                }
            }
        })
        .ok();
    let (_ptx, prx) = mpsc::channel();
    (
        AudioOutput {
            _stream: None,
            _test: Some(TestClock { stop, thread }),
            device_name: name.clone(),
            sample_rate: rate,
            channels,
            wanted_channels: req.min_channels.unwrap_or(1).max(channels),
            buffer: BufferSize::Fixed(frames as u32),
            sample_format: "f32 (test device)".into(),
            device_rate: None,
            rate_note: None,
            device_id: Some(name),
            volume: None,
            problems: prx,
        },
        handle,
    )
}

/// Scratch size for non-f32 devices; larger callbacks are processed in chunks.
const SCRATCH_FRAMES: usize = 8192;

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut mixer: Mixer,
    status: Arc<EngineStatus>,
    problems: mpsc::Sender<StreamProblem>,
) -> Result<HeldStream, DeviceError>
where
    T: SizedSample + FromSample<f32> + 'static,
{
    let channels = config.channels as usize;
    let mut scratch = vec![0.0f32; SCRATCH_FRAMES * channels];
    let err_status = status.clone();
    let panic_problems = problems.clone();
    // After a panic the mixer's state cannot be trusted: silence, until this output is
    // reopened (the problem reported makes that happen).
    let mut failed = false;
    // Whether the device ran short, from the callbacks' timing (B-112).
    let mut watch = CallbackWatch::new(config.sample_rate);
    let origin = crate::clock::origin();
    // What this device's streams share: one count per event, and whether any plays.
    // A device without an id shares with nothing (an empty key would join it to every
    // other device without one).
    let key = device
        .id()
        .map(|i| i.to_string())
        .unwrap_or_else(|_| format!("<no id: engine {:p}>", Arc::as_ptr(&status)));
    let shared = device_shared(&key);
    #[cfg(target_os = "macos")]
    let overloads = Overloads {
        started_ms: crate::clock::now_ms(),
        device: shared.clone(),
    };
    let data_cb = move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
        if failed {
            data.fill(T::EQUILIBRIUM);
            return;
        }
        let t0 = Instant::now();
        let ts = info.timestamp();
        let arrival_ns = t0.saturating_duration_since(origin).as_nanos() as u64;
        let frames = (data.len() / channels.max(1)) as u32;
        let playback_ns = ts.playback.as_nanos() as u64;
        let verdict = watch.observe(arrival_ns, frames, Some(playback_ns));
        note_timing(&status, &shared, &mut watch, verdict, arrival_ns);
        if let Some(d) = ts.playback.checked_duration_since(ts.callback) {
            status
                .output_latency_us
                .store(d.as_micros() as u64, Relaxed);
        }
        let fault = status.take_fault();
        if fault == 2 {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
        // A panic must not cross into the audio system's code, or end the thread silently.
        let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert!(fault != 1, "audio fault requested for testing");
            // A debug build with `AllocDisabler` as its allocator stops if this allocates.
            assert_no_alloc::assert_no_alloc(|| {
                if let Some(out) = cast_f32(data) {
                    mixer.process(out);
                } else {
                    for chunk in data.chunks_mut(SCRATCH_FRAMES * channels) {
                        let s = &mut scratch[..chunk.len()];
                        mixer.process(s);
                        for (d, v) in chunk.iter_mut().zip(s.iter()) {
                            *d = T::from_sample(*v);
                        }
                    }
                }
            });
        }));
        if rendered.is_err() {
            failed = true;
            data.fill(T::EQUILIBRIUM);
            let _ = panic_problems.send(StreamProblem::Fatal("audio thread failed".into()));
            return;
        }
        status
            .max_process_ns
            .fetch_max(t0.elapsed().as_nanos() as u64, Relaxed);
    };
    #[cfg(target_os = "macos")]
    let slot = StreamSlot::default();
    #[cfg(target_os = "macos")]
    let (own, uid) = (slot.clone(), device.id().ok().map(|i| i.id().to_string()));
    let err_cb = move |e: cpal::Error| {
        use cpal::ErrorKind::*;
        let problem = match e.kind() {
            // macOS: another app (or Audio MIDI Setup, or a headset going into a call)
            // changed the device's rate. cpal has stopped the stream; the output unit
            // converts from Bubble's rate to any other, so it is started again here, at
            // once, and carts play on (B-125). Reopening would cut them, and would set
            // the rate back, against whatever changed it.
            #[cfg(target_os = "macos")]
            StreamInvalidated => {
                // Looked up at each try: none yet is still being opened (and started once
                // it is), none any more was closed meanwhile; neither is for here.
                let resumed = start_again(
                    || match own.get().and_then(|w| w.upgrade()) {
                        Some(s) => s.play().map_err(|e| e.to_string()),
                        None => Ok(()),
                    },
                    RESTART_WAIT,
                );
                let rate = uid
                    .as_deref()
                    .and_then(crate::device_rate::device_rates)
                    .map(|(r, _)| r);
                after_rate_change(resumed, rate)
            }
            // macOS: CoreAudio's overload notice (B-123), judged before it counts.
            #[cfg(target_os = "macos")]
            Xrun => {
                overloads.note(&err_status);
                return;
            }
            #[cfg(not(target_os = "macos"))]
            Xrun => {
                err_status.notices.push(DropoutEvent {
                    kind: DropoutKind::Xrun,
                    at_ms: crate::clock::now_ms(),
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                err_status.xruns.fetch_add(1, Relaxed);
                StreamProblem::Warning(e.to_string())
            }
            DeviceChanged | RealtimeDenied => StreamProblem::Warning(e.to_string()),
            _ => StreamProblem::Fatal(e.to_string()),
        };
        let _ = problems.send(problem);
    };
    let stream = device
        .build_output_stream(*config, data_cb, err_cb, None)
        .map_err(backend)?;
    #[cfg(target_os = "macos")]
    let stream = {
        let stream = Arc::new(stream);
        let _ = slot.set(Arc::downgrade(&stream));
        stream
    };
    Ok(stream)
}

/// What the streams of the process on one device share.
#[derive(Default)]
struct DeviceShared {
    /// The device's last counted dropout ([`crate::clock`] ms): an overload notice heard
    /// by several streams, and the timeline skip it leaves, count once.
    last_event_ms: AtomicU64,
    /// macOS: until when a stream on the device was last seen playing ([`crate::clock`]
    /// ms), for judging overload notices, which say nothing of which stream.
    #[cfg(target_os = "macos")]
    playing_until_ms: AtomicU64,
}

#[cfg(target_os = "macos")]
/// A stream counts as playing this long after its callback last saw a voice: covers a
/// notice that comes a little after the overload it reports.
const PLAYING_GRACE_MS: u64 = 100;

#[cfg(target_os = "macos")]
impl DeviceShared {
    fn playing(&self, now_ms: u64) -> bool {
        self.playing_until_ms.load(Relaxed) >= now_ms
    }
}

/// The shared state of a device (by id), for every stream on it in this process.
fn device_shared(id: &str) -> Arc<DeviceShared> {
    use std::sync::{Mutex, Weak};
    static DEVICES: Mutex<Vec<(String, Weak<DeviceShared>)>> = Mutex::new(Vec::new());
    let mut devices = DEVICES.lock().unwrap_or_else(|e| e.into_inner());
    devices.retain(|(_, w)| w.strong_count() > 0);
    if let Some(d) = devices
        .iter()
        .find(|(k, _)| k == id)
        .and_then(|(_, w)| w.upgrade())
    {
        return d;
    }
    let d = Arc::new(DeviceShared::default());
    devices.push((id.to_string(), Arc::downgrade(&d)));
    d
}

/// A stream's view of CoreAudio's overload notices (`kAudioDeviceProcessorOverload`,
/// which cpal reports as `Xrun`). The notices carry nothing but "an IO cycle on this
/// device overloaded": they reach every stream of the process on the device at once,
/// and one comes as a matter of course just after a stream starts, while it is silent.
#[cfg(target_os = "macos")]
struct Overloads {
    /// When the stream was made ([`crate::clock`] ms).
    started_ms: u64,
    device: Arc<DeviceShared>,
}

#[cfg(target_os = "macos")]
impl Overloads {
    fn note(&self, status: &EngineStatus) {
        use crate::callback_watch::{Overload, judge_overload};
        let now = crate::clock::now_ms();
        match judge_overload(
            now,
            self.started_ms,
            &self.device.last_event_ms,
            self.device.playing(now),
        ) {
            Overload::Repeat => {}
            Overload::StartUp | Overload::Silent => {
                status.overload_at_ms.store(now, Relaxed);
                status.overloads_quiet.fetch_add(1, Relaxed);
            }
            Overload::Counted => {
                status.notices.push(DropoutEvent {
                    kind: DropoutKind::Overload,
                    at_ms: now,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                status.overloads.fetch_add(1, Relaxed);
            }
        }
    }
}

/// Puts what the callback timing says into the status: a relaxed store per callback
/// while a voice plays, otherwise atomics only when something happened. Real-time safe.
fn note_timing(
    status: &EngineStatus,
    device: &DeviceShared,
    watch: &mut CallbackWatch,
    verdict: Verdict,
    arrival_ns: u64,
) {
    let at_ms = (arrival_ns / 1_000_000).max(1);
    let playing = status.active_voices.load(Relaxed) > 0;
    #[cfg(target_os = "macos")]
    if playing {
        device
            .playing_until_ms
            .store(at_ms + PLAYING_GRACE_MS, Relaxed);
    }
    if let Some(noise) = watch.take_window_noise() {
        status.skip_noise_us.fetch_max(noise / 1000, Relaxed);
    }
    let counted = |ev: DropoutEvent, count: &AtomicU64| {
        // One count per event on the device (macOS: its overload notice may have come
        // first, through another stream).
        if claim_event(&device.last_event_ms, at_ms, SAME_EVENT_MS) {
            status.events.push(ev);
            count.fetch_add(1, Relaxed);
        }
    };
    match heard(verdict, playing) {
        Heard::Nothing => {}
        Heard::Late { interval_ns } => {
            status.late_callbacks.fetch_add(1, Relaxed);
            status.late_worst_us.fetch_max(interval_ns / 1000, Relaxed);
        }
        Heard::Jumped { skip_ns } => {
            status.position_jumps.fetch_add(1, Relaxed);
            status.jump_worst_us.fetch_max(skip_ns / 1000, Relaxed);
        }
        Heard::StarvedSilent => {
            status.device_starved_silent.fetch_add(1, Relaxed);
        }
        Heard::Pause => {
            status.device_pauses.fetch_add(1, Relaxed);
        }
        Heard::Starved {
            interval_ns,
            frames,
            skip_ns,
        } => counted(
            DropoutEvent {
                kind: DropoutKind::Starved,
                at_ms,
                a: interval_ns / 1000,
                b: skip_ns / 1000,
                c: frames,
                d: watch.buffer_frames(),
                e: watch.usual_frames(),
            },
            &status.device_starved,
        ),
        Heard::Stall { gap_ns } => counted(
            DropoutEvent {
                kind: DropoutKind::Stall,
                at_ms,
                a: gap_ns / 1000,
                b: 0,
                c: 0,
                d: 0,
                e: 0,
            },
            &status.device_stalls,
        ),
    }
}

/// Reinterprets the slice as `f32` when `T` is `f32` (no copy needed).
fn cast_f32<T: 'static>(data: &mut [T]) -> Option<&mut [f32]> {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
        // SAFETY: T is f32, so the layout is identical.
        Some(unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr() as *mut f32, data.len()) })
    } else {
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_started_again_in_up_to_three_tries() {
        let run = |works_on: u32| {
            let mut n = 0;
            let r = start_again(
                || {
                    n += 1;
                    if n >= works_on { Ok(()) } else { Err(format!("try {n}")) }
                },
                std::time::Duration::ZERO,
            );
            (r, n)
        };
        assert_eq!(run(1), (Ok(()), 1));
        assert_eq!(run(3), (Ok(()), 3));
        assert_eq!(run(9), (Err("try 3".into()), 3));
    }

    #[test]
    fn a_rate_change_only_stops_a_stream_that_does_not_start_again() {
        assert!(matches!(
            after_rate_change(Ok(()), Some(44_100)),
            StreamProblem::RateChanged(Some(44_100))
        ));
        assert!(matches!(after_rate_change(Ok(()), None), StreamProblem::RateChanged(None)));
        assert!(matches!(
            after_rate_change(Err("no".into()), Some(44_100)),
            StreamProblem::Fatal(m) if m.contains("no")
        ));
    }
}
