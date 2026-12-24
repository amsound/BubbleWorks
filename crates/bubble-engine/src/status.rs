//! Lock-free, read-mostly view of the engine for the UI and diagnostics.
//!
//! The audio thread writes plain atomics (relaxed ordering; values are advisory
//! display data). Readers never block the audio thread.

// Runs on the audio thread: nothing here may panic by design.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use crate::command::CartKey;

pub const NO_CART: u32 = u32::MAX;

/// Display state of one voice slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoicePhase {
    Free,
    Playing,
    FadingIn,
    Stopping,
}

impl VoicePhase {
    fn to_u32(self) -> u32 {
        match self {
            VoicePhase::Free => 0,
            VoicePhase::Playing => 1,
            VoicePhase::FadingIn => 2,
            VoicePhase::Stopping => 3,
        }
    }
    fn from_u32(v: u32) -> Self {
        match v {
            1 => VoicePhase::Playing,
            2 => VoicePhase::FadingIn,
            3 => VoicePhase::Stopping,
            _ => VoicePhase::Free,
        }
    }
}

/// Which part of a cart in sections a voice is playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VoiceSection {
    /// Not in sections.
    #[default]
    Whole,
    Intro,
    Main,
    /// In Main, with the Outro to follow at Main's Out point.
    MainThenOutro,
    Outro,
}

impl VoiceSection {
    pub(crate) fn to_u32(self) -> u32 {
        match self {
            VoiceSection::Whole => 0,
            VoiceSection::Intro => 1,
            VoiceSection::Main => 2,
            VoiceSection::MainThenOutro => 3,
            VoiceSection::Outro => 4,
        }
    }
    fn from_u32(v: u32) -> Self {
        match v {
            1 => VoiceSection::Intro,
            2 => VoiceSection::Main,
            3 => VoiceSection::MainThenOutro,
            4 => VoiceSection::Outro,
            _ => VoiceSection::Whole,
        }
    }
}

#[derive(Default)]
pub(crate) struct VoiceSlotStatus {
    cart: AtomicU32,
    phase: AtomicU32,
    /// Frames played since the In point (wraps on loop).
    position: AtomicU64,
    /// Frames between In and Out.
    length: AtomicU64,
    looping: AtomicBool,
    section: AtomicU32,
    /// Output peaks per output channel since the UI last took them (f32 bits;
    /// fetch_max works for ≥ 0).
    peaks: [AtomicU32; METER_CHANNELS],
    /// Current playback rate (f32 bits).
    speed: AtomicU32,
}

/// Channels a voice's meter reports: enough for a 5.1 output.
pub const METER_CHANNELS: usize = 6;

/// A voice's output peaks, linear, per channel of its output: one for a mono output,
/// two for stereo, six for 5.1 (the rest 0).
pub type VoicePeaks = [f32; METER_CHANNELS];

/// Snapshot of one active voice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceView {
    pub cart: CartKey,
    pub phase: VoicePhase,
    pub position_frames: u64,
    pub length_frames: u64,
    pub looping: bool,
    pub section: VoiceSection,
    /// Current playback speed (1 = normal).
    pub speed: f32,
}

/// Shared engine status. Create through [`crate::Engine::new`].
pub struct EngineStatus {
    sample_rate: u32,
    channels: u16,
    pub(crate) voices: Box<[VoiceSlotStatus]>,
    pub(crate) callbacks: AtomicU64,
    test_fault: AtomicU32,
    pub(crate) frames_rendered: AtomicU64,
    pub(crate) last_callback_frames: AtomicU32,
    pub(crate) max_callback_frames: AtomicU32,
    pub(crate) min_callback_frames: AtomicU32,
    pub(crate) active_voices: AtomicU32,
    /// Output peak since last read, as f32 bits, per first two channels.
    pub(crate) peak_l: AtomicU32,
    pub(crate) peak_r: AtomicU32,
    pub(crate) limiter_active_blocks: AtomicU64,
    pub(crate) events_dropped: AtomicU64,
    pub(crate) garbage_overflow: AtomicU64,
    pub(crate) voices_stolen: AtomicU64,
    /// Device-reported time between callback and playback of the first frame (µs).
    pub(crate) output_latency_us: AtomicU64,
    /// Longest callback processing time observed (ns), measured by the device layer.
    pub(crate) max_process_ns: AtomicU64,
    /// Underruns the audio system reported itself (none on Windows: cpal does not report
    /// WASAPI output underruns).
    pub(crate) xruns: AtomicU64,
    /// macOS: CoreAudio overload notices while a voice played (one per device per
    /// 50 ms, not in a stream's first second): counted as dropouts.
    pub(crate) overloads: AtomicU64,
    /// The rest (at a stream's start, or in silence): logged, not counted.
    pub(crate) overloads_quiet: AtomicU64,
    /// When the latest of either came ([`crate::clock`] ms).
    pub(crate) overload_at_ms: AtomicU64,
    /// Times the device ran dry while a voice was playing, as the callback timing shows
    /// ([`crate::callback_watch`]): audible, counted as dropouts.
    pub(crate) device_starved: AtomicU64,
    /// Times the device stopped asking for audio for over 2 s while a voice was playing
    /// (seen when it came back): counted as dropouts.
    pub(crate) device_stalls: AtomicU64,
    /// The same with nothing playing (silence went missing): logged, not counted.
    pub(crate) device_starved_silent: AtomicU64,
    /// Callbacks that came late but in time (the buffer held): logged, not counted.
    pub(crate) late_callbacks: AtomicU64,
    /// The longest gap before a late callback since last taken (µs).
    pub(crate) late_worst_us: AtomicU64,
    /// Times the device stopped calling for over two seconds with nothing playing (sleep,
    /// a stopped stream): logged, not counted.
    pub(crate) device_pauses: AtomicU64,
    /// Playback position jumps on WASAPI-like devices (the timeline moved on without the
    /// buffer emptying): position noise, logged, not counted; the largest since last
    /// taken (µs).
    pub(crate) position_jumps: AtomicU64,
    pub(crate) jump_worst_us: AtomicU64,
    /// The largest timeline wobble in callbacks judged fine, since last taken (µs).
    pub(crate) skip_noise_us: AtomicU64,
    /// The last counted dropouts, each with its details: those the audio thread saw
    /// (the callback timing, the mixer), and those the audio system's notices brought
    /// (its error callback, which cpal calls from one thread at a time). One writer per
    /// ring, so a slot is never written by two at once.
    pub(crate) events: crate::events::EventRing,
    pub(crate) notices: crate::events::EventRing,
    /// Times a streamed voice ran out of data mid-play (the disk reader fell behind).
    pub(crate) stream_underruns: AtomicU64,
    /// Frames output silent because of those underruns.
    pub(crate) stream_underrun_frames: AtomicU64,
    /// Frames a voice waited for the disk after a jump outside the pre-roll heads
    /// (a seek or trim change), not counted as underruns.
    pub(crate) stream_wait_frames: AtomicU64,
}

impl EngineStatus {
    pub(crate) fn new(sample_rate: u32, channels: u16, voices: usize) -> Self {
        let slots = (0..voices)
            .map(|_| {
                let s = VoiceSlotStatus::default();
                s.cart.store(NO_CART, Relaxed);
                s
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            sample_rate,
            channels,
            voices: slots,
            callbacks: AtomicU64::new(0),
            test_fault: AtomicU32::new(0),
            frames_rendered: AtomicU64::new(0),
            last_callback_frames: AtomicU32::new(0),
            max_callback_frames: AtomicU32::new(0),
            min_callback_frames: AtomicU32::new(u32::MAX),
            active_voices: AtomicU32::new(0),
            peak_l: AtomicU32::new(0),
            peak_r: AtomicU32::new(0),
            limiter_active_blocks: AtomicU64::new(0),
            events_dropped: AtomicU64::new(0),
            garbage_overflow: AtomicU64::new(0),
            voices_stolen: AtomicU64::new(0),
            output_latency_us: AtomicU64::new(0),
            max_process_ns: AtomicU64::new(0),
            xruns: AtomicU64::new(0),
            overloads: AtomicU64::new(0),
            overloads_quiet: AtomicU64::new(0),
            overload_at_ms: AtomicU64::new(0),
            device_starved: AtomicU64::new(0),
            device_stalls: AtomicU64::new(0),
            device_starved_silent: AtomicU64::new(0),
            late_callbacks: AtomicU64::new(0),
            late_worst_us: AtomicU64::new(0),
            device_pauses: AtomicU64::new(0),
            position_jumps: AtomicU64::new(0),
            jump_worst_us: AtomicU64::new(0),
            skip_noise_us: AtomicU64::new(0),
            events: Default::default(),
            notices: Default::default(),
            stream_underruns: AtomicU64::new(0),
            stream_underrun_frames: AtomicU64::new(0),
            stream_wait_frames: AtomicU64::new(0),
        }
    }

    /// Audio callbacks so far: still rising means the device is still asking for audio.
    pub fn callback_count(&self) -> u64 {
        self.callbacks.load(Relaxed)
    }

    /// Times audio went missing so far while playing: the device ran out (reported by
    /// the system, or seen in the callback timing), or a long file could not be read from
    /// disk in time. Late callbacks the buffer absorbed are not counted.
    pub fn dropouts(&self) -> u64 {
        self.device_dropouts() + self.stream_underruns.load(Relaxed)
    }

    /// The device part of [`Self::dropouts`].
    pub fn device_dropouts(&self) -> u64 {
        self.xruns.load(Relaxed)
            + self.overloads.load(Relaxed)
            + self.device_starved.load(Relaxed)
            + self.device_stalls.load(Relaxed)
    }

    /// When the latest CoreAudio overload notice came ([`crate::clock`] ms), if any.
    pub fn last_overload_ms(&self) -> Option<u64> {
        Some(self.overload_at_ms.load(Relaxed)).filter(|ms| *ms != 0)
    }

    /// Counted dropouts after `from` (a mark from an earlier call, or the default for
    /// all), each with its details, in time order: the events still kept, how many were
    /// overwritten before they could be read, and the mark to start from next time (an
    /// event still being written stops the reading of its ring there, to be picked up
    /// then).
    pub fn dropout_events(
        &self,
        from: EventMark,
    ) -> (Vec<crate::events::DropoutEvent>, u64, EventMark) {
        let mut got = Vec::new();
        let mut missing = 0;
        let audio = read_ring(&self.events, from.audio, &mut got, &mut missing);
        let notices = read_ring(&self.notices, from.notices, &mut got, &mut missing);
        got.sort_by_key(|e| e.at_ms);
        (got, missing, EventMark { audio, notices })
    }

    /// Whether dropout events have come since `mark`.
    pub fn dropout_events_since(&self, mark: EventMark) -> bool {
        self.events.count() > mark.audio || self.notices.count() > mark.notices
    }

    /// The largest position jump since last asked (µs; 0 for none).
    pub fn take_jump_worst_us(&self) -> u64 {
        self.jump_worst_us.swap(0, Relaxed)
    }

    /// The largest timeline wobble in fine callbacks since last asked (µs).
    pub fn take_skip_noise_us(&self) -> u64 {
        self.skip_noise_us.swap(0, Relaxed)
    }

    /// The longest gap before a late callback since last asked (µs; 0 for none).
    pub fn take_late_worst_us(&self) -> u64 {
        self.late_worst_us.swap(0, Relaxed)
    }

    /// For testing failures: the next callback panics (1) or hangs (2).
    #[doc(hidden)]
    pub fn inject_fault(&self, fault: u32) {
        self.test_fault.store(fault, Relaxed);
    }

    pub(crate) fn take_fault(&self) -> u32 {
        if self.test_fault.load(Relaxed) == 0 {
            0
        } else {
            self.test_fault.swap(0, Relaxed)
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn voice_capacity(&self) -> usize {
        self.voices.len()
    }

    // One voice's display state, field by field as the slot keeps it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_voice(
        &self,
        slot: usize,
        cart: CartKey,
        phase: VoicePhase,
        pos: u64,
        len: u64,
        looping: bool,
        section: VoiceSection,
    ) {
        let s = &self.voices[slot];
        s.section.store(section.to_u32(), Relaxed);
        s.cart.store(cart.0, Relaxed);
        s.phase.store(phase.to_u32(), Relaxed);
        s.position.store(pos, Relaxed);
        s.length.store(len, Relaxed);
        s.looping.store(looping, Relaxed);
    }

    pub(crate) fn publish_voice_meter(&self, slot: usize, peaks: &VoicePeaks, speed: f32) {
        let s = &self.voices[slot];
        for (a, p) in s.peaks.iter().zip(peaks) {
            a.fetch_max(p.max(0.0).to_bits(), Relaxed);
        }
        s.speed.store(speed.to_bits(), Relaxed);
    }

    /// Returns and resets each active voice's output peaks (linear, after gain and pan),
    /// for per-cart level meters. Allocation-free.
    pub fn take_voice_peaks(&self, mut f: impl FnMut(CartKey, VoicePeaks)) {
        for s in self.voices.iter() {
            let cart = s.cart.load(Relaxed);
            let mut peaks = [0.0; METER_CHANNELS];
            for (p, a) in peaks.iter_mut().zip(&s.peaks) {
                *p = f32::from_bits(a.swap(0, Relaxed));
            }
            if cart != NO_CART {
                f(CartKey(cart), peaks);
            }
        }
    }

    pub(crate) fn clear_voice(&self, slot: usize) {
        let s = &self.voices[slot];
        for a in &s.peaks {
            a.store(0, Relaxed);
        }
        s.phase.store(0, Relaxed);
        s.cart.store(NO_CART, Relaxed);
    }

    /// Calls `f` for each currently active voice. Allocation-free.
    pub fn for_each_voice(&self, mut f: impl FnMut(VoiceView)) {
        for s in self.voices.iter() {
            let cart = s.cart.load(Relaxed);
            let phase = VoicePhase::from_u32(s.phase.load(Relaxed));
            if cart == NO_CART || phase == VoicePhase::Free {
                continue;
            }
            f(VoiceView {
                cart: CartKey(cart),
                phase,
                position_frames: s.position.load(Relaxed),
                length_frames: s.length.load(Relaxed),
                looping: s.looping.load(Relaxed),
                section: VoiceSection::from_u32(s.section.load(Relaxed)),
                speed: f32::from_bits(s.speed.load(Relaxed)),
            });
        }
    }

    pub fn active_voices(&self) -> u32 {
        self.active_voices.load(Relaxed)
    }

    /// Returns and resets the output peaks (linear) of channels 0 and 1.
    pub fn take_peaks(&self) -> (f32, f32) {
        let l = f32::from_bits(self.peak_l.swap(0, Relaxed));
        let r = f32::from_bits(self.peak_r.swap(0, Relaxed));
        (l, r)
    }

    pub fn diagnostics(&self) -> Diagnostics {
        let min = self.min_callback_frames.load(Relaxed);
        Diagnostics {
            sample_rate: self.sample_rate,
            channels: self.channels,
            callbacks: self.callbacks.load(Relaxed),
            frames_rendered: self.frames_rendered.load(Relaxed),
            last_callback_frames: self.last_callback_frames.load(Relaxed),
            min_callback_frames: if min == u32::MAX { 0 } else { min },
            max_callback_frames: self.max_callback_frames.load(Relaxed),
            active_voices: self.active_voices.load(Relaxed),
            limiter_active_blocks: self.limiter_active_blocks.load(Relaxed),
            events_dropped: self.events_dropped.load(Relaxed),
            garbage_overflow: self.garbage_overflow.load(Relaxed),
            voices_stolen: self.voices_stolen.load(Relaxed),
            output_latency_us: self.output_latency_us.load(Relaxed),
            max_process_ns: self.max_process_ns.load(Relaxed),
            xruns: self.xruns.load(Relaxed),
            overloads: self.overloads.load(Relaxed),
            overloads_quiet: self.overloads_quiet.load(Relaxed),
            device_starved: self.device_starved.load(Relaxed),
            device_stalls: self.device_stalls.load(Relaxed),
            device_starved_silent: self.device_starved_silent.load(Relaxed),
            late_callbacks: self.late_callbacks.load(Relaxed),
            device_pauses: self.device_pauses.load(Relaxed),
            position_jumps: self.position_jumps.load(Relaxed),
            stream_underruns: self.stream_underruns.load(Relaxed),
            stream_underrun_frames: self.stream_underrun_frames.load(Relaxed),
            stream_wait_frames: self.stream_wait_frames.load(Relaxed),
        }
    }
}

/// Point-in-time engine counters for display and logging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diagnostics {
    pub sample_rate: u32,
    pub channels: u16,
    pub callbacks: u64,
    pub frames_rendered: u64,
    pub last_callback_frames: u32,
    pub min_callback_frames: u32,
    pub max_callback_frames: u32,
    pub active_voices: u32,
    pub limiter_active_blocks: u64,
    pub events_dropped: u64,
    pub garbage_overflow: u64,
    pub voices_stolen: u64,
    pub output_latency_us: u64,
    pub max_process_ns: u64,
    pub xruns: u64,
    pub overloads: u64,
    pub overloads_quiet: u64,
    pub device_starved: u64,
    pub device_stalls: u64,
    pub device_starved_silent: u64,
    pub late_callbacks: u64,
    pub device_pauses: u64,
    pub position_jumps: u64,
    pub stream_underruns: u64,
    pub stream_underrun_frames: u64,
    pub stream_wait_frames: u64,
}

/// Where reading of an engine's dropout events got to (see
/// [`EngineStatus::dropout_events`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventMark {
    audio: u64,
    notices: u64,
}

/// Reads one ring from `from` on into `got`; returns where to start next time.
fn read_ring(
    ring: &crate::events::EventRing,
    from: u64,
    got: &mut Vec<crate::events::DropoutEvent>,
    missing: &mut u64,
) -> u64 {
    use crate::events::Entry;
    let n = ring.count();
    let mut next = from;
    while next < n {
        match ring.get(next) {
            Entry::Ready(e) => got.push(e),
            Entry::Gone => *missing += 1,
            Entry::Pending => break,
        }
        next += 1;
    }
    next
}
