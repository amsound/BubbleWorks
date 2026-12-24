//! Messages between the control side and the real-time mixer.
//!
//! Commands travel through a wait-free SPSC ring into the audio callback and are
//! applied at the start of the next processing block. Everything here is plain
//! data: no allocation happens when a command is consumed.

use std::sync::Arc;

use crate::playable::Playable;
use crate::stream::VoiceStream;

/// Identifies a cart (or any other playable slot) to the engine. The control
/// layer maps its own stable ids onto these small integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CartKey(pub u32);

/// Unique id of one playing instance (a cart may have several when overlapping).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VoiceId(pub u64);

/// Shape of a gain transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FadeCurve {
    Linear,
    /// Sine/cosine quarter-wave (constant power for crossfades). Default.
    #[default]
    EqualPower,
    /// Linear in decibels from −60 dB.
    Exponential,
    /// The S-curve: (1 − cos(π·t)) / 2 on the level, as the reference player's
    /// sample-accurate "Log" fades: slow to leave full level, steep in the middle, a
    /// soft tail into silence. Every cart fade uses it (D-69).
    RaisedCosine,
}

/// A fade of a given length in frames at the engine sample rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Fade {
    pub frames: u32,
    pub curve: FadeCurve,
}

impl Fade {
    pub const NONE: Fade = Fade {
        frames: 0,
        curve: FadeCurve::EqualPower,
    };

    pub fn from_ms(ms: f32, sample_rate: u32, curve: FadeCurve) -> Self {
        let frames = (ms.max(0.0) * sample_rate as f32 / 1000.0).round() as u32;
        Fade { frames, curve }
    }
}

/// What to do when a cart is triggered while it already has active voices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Retrigger {
    /// Stop existing voices with a short anti-click ramp, start again from the In point.
    #[default]
    Restart,
    /// Start an additional voice; existing ones continue.
    Overlap,
    /// If playing, stop (with the cart's stop fade); otherwise play.
    ToggleStop,
    /// Ignore the trigger while playing.
    Ignore,
}

/// Which other voices to stop when this cart starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StopOthers {
    #[default]
    None,
    /// Every other playing voice.
    All,
    /// Other voices tagged with the same page.
    Page,
}

/// A cart in sections (buffer frames). The voice starts in the Intro when
/// `intro` is set (`start_frame`..`end_frame` are then the Intro), else in Main.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionPlan {
    pub intro: bool,
    /// Main's In and Out: it repeats until the voice stops or its Outro starts.
    pub main: (usize, usize),
    /// The Outro's In and Out, played once to its end.
    pub outro: Option<(usize, usize)>,
}

/// Everything the mixer needs to start a cart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayParams {
    /// Linear gain (already includes mute and dB conversion).
    pub gain: f32,
    /// −1.0 (left) … +1.0 (right).
    pub pan: f32,
    /// First frame to play (In point), in buffer frames.
    pub start_frame: usize,
    /// One past the last frame (Out point); `None` = end of buffer.
    pub end_frame: Option<usize>,
    pub looping: bool,
    /// Intro, Main and Outro; `None` plays `start_frame`..`end_frame` as usual.
    pub sections: Option<SectionPlan>,
    /// Silence before the audio starts (play delay): the voice is playing, and stops,
    /// from the trigger on.
    pub delay_frames: u32,
    pub fade_in: Fade,
    /// Fade used when the voice is stopped without an explicit fade.
    pub fade_out: Fade,
    pub retrigger: Retrigger,
    /// Exclusive group: any number that stays the group's own (0 = none). Starting a member stops other carts in the group.
    pub group: u32,
    /// Page tag for page-scoped stops: any number that stays the page's own.
    pub page: u32,
    pub stop_others: StopOthers,
    /// Whether `stop_others` uses the other voices' fade-outs (true) or a fast ramp.
    pub stop_others_fade: bool,
    /// Playback speed (1 = normal, 0…4).
    pub speed: f32,
    /// First device channel of this cart's output (0-based).
    pub output_offset: u16,
    /// Channels of this cart's output: 1 (mono: L+R summed), 2 (stereo) or 6 (5.1: a
    /// 6-channel source is routed channel for channel, anything else to L/R).
    pub output_channels: u16,
}

impl Default for PlayParams {
    fn default() -> Self {
        Self {
            gain: 1.0,
            pan: 0.0,
            start_frame: 0,
            end_frame: None,
            looping: false,
            sections: None,
            delay_frames: 0,
            fade_in: Fade::NONE,
            fade_out: Fade::NONE,
            retrigger: Retrigger::Restart,
            group: 0,
            page: 0,
            stop_others: StopOthers::None,
            stop_others_fade: true,
            speed: 1.0,
            output_offset: 0,
            output_channels: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopTarget {
    Cart(CartKey),
    Page(u32),
    /// Every voice in an exclusive group (non-zero id).
    Group(u32),
    All,
}

/// Command to the real-time mixer.
#[derive(Debug)]
pub enum EngineCommand {
    Play {
        cart: CartKey,
        audio: Arc<Playable>,
        /// The disk stream for a streamed `audio` (from [`crate::Streamer::open`]);
        /// `None` for audio held in memory. Without one, a streamed voice plays its
        /// head and ends.
        stream: Option<Box<VoiceStream>>,
        params: PlayParams,
    },
    /// Stop with the given fade, or each voice's own fade-out when `None`.
    Stop {
        target: StopTarget,
        fade: Option<Fade>,
    },
    /// Immediate stop with a ~2 ms anti-click ramp (panic).
    Kill { target: StopTarget },
    /// Change gain of a cart's playing voices (ramped).
    SetGain { cart: CartKey, gain: f32 },
    /// Change pan of a cart's playing voices (ramped).
    SetPan { cart: CartKey, pan: f32 },
    /// Change playback speed of a cart's voices, ramping over `ramp_frames`
    /// (e.g. a record-player slow-down to 0 and spin-up back to 1).
    SetSpeed {
        cart: CartKey,
        speed: f32,
        ramp_frames: u32,
    },
    /// Starts the Outro of a cart's voices that are in Main: at once (crossfading
    /// as a seek does), or when Main next reaches its Out point. `region` is the
    /// Outro's In and Out now (buffer frames), so a voice started before the Outro was
    /// added or moved plays the one there is now.
    Outro {
        cart: CartKey,
        instantly: bool,
        region: (usize, usize),
    },
    /// The page tag of a cart's voices from now on: its tile is on another page.
    SetPage { cart: CartKey, page: u32 },
    /// The exclusive group of a cart's voices from now on (0 = none).
    SetGroup { cart: CartKey, group: u32 },
    /// Turn looping on/off for playing voices (REF "Loop+").
    SetLoop { cart: CartKey, looping: bool },
    /// New fades for a cart's playing voices (an edit while it plays): the fade into
    /// its end follows at once; a fade-in still running carries on from its level
    /// over what is left of the new length.
    SetFades {
        cart: CartKey,
        fade_in: Fade,
        fade_out: Fade,
    },
    /// Move a cart's playing voice to `frame` (buffer frames, kept within its In and
    /// Out). The old position fades out over ~2 ms while a copy of the voice fades in
    /// at the new one, so the jump does not click; gain, speed (including paused),
    /// pan and looping carry over. A streamed voice hands its disk stream to the copy
    /// once the old position has faded; a target outside the pre-roll heads starts
    /// when the disk reader has caught up (a few ms).
    Seek { cart: CartKey, frame: usize },
    /// Change a cart's playing In and Out (buffer frames), e.g. while trimming. A
    /// voice already past the new Out loops to In or ends, as it would at Out.
    SetRegion {
        cart: CartKey,
        start: usize,
        end: usize,
    },
    /// Master output gain (linear).
    SetMaster { gain: f32 },
    /// Enable/disable the output safety limiter.
    SetLimiter { enabled: bool },
    /// Which limiter each device channel belongs to: one per Bubble output, so a loud
    /// output never turns down another on the same device. `groups[c]` is channel c's
    /// limiter (channels past the array share the last entry's). All 0 (the default):
    /// one limiter for the whole device.
    SetLimiterGroups { groups: [u8; LIMIT_CHANNELS] },
}

/// Device channels [`EngineCommand::SetLimiterGroups`] can place, one limiter each at
/// most.
pub const LIMIT_CHANNELS: usize = 64;

impl EngineCommand {
    /// A copy for another engine. `None` for a Play with a stream, which only one
    /// voice can own.
    pub fn try_clone(&self) -> Option<EngineCommand> {
        use EngineCommand::*;
        Some(match self {
            Play {
                cart,
                audio,
                stream: None,
                params,
            } => Play {
                cart: *cart,
                audio: audio.clone(),
                stream: None,
                params: *params,
            },
            Play { .. } => return None,
            Stop { target, fade } => Stop {
                target: *target,
                fade: *fade,
            },
            Kill { target } => Kill { target: *target },
            SetGain { cart, gain } => SetGain {
                cart: *cart,
                gain: *gain,
            },
            SetPan { cart, pan } => SetPan {
                cart: *cart,
                pan: *pan,
            },
            SetSpeed {
                cart,
                speed,
                ramp_frames,
            } => SetSpeed {
                cart: *cart,
                speed: *speed,
                ramp_frames: *ramp_frames,
            },
            Outro {
                cart,
                instantly,
                region,
            } => Outro {
                cart: *cart,
                instantly: *instantly,
                region: *region,
            },
            SetPage { cart, page } => SetPage {
                cart: *cart,
                page: *page,
            },
            SetGroup { cart, group } => SetGroup {
                cart: *cart,
                group: *group,
            },
            SetLoop { cart, looping } => SetLoop {
                cart: *cart,
                looping: *looping,
            },
            SetFades {
                cart,
                fade_in,
                fade_out,
            } => SetFades {
                cart: *cart,
                fade_in: *fade_in,
                fade_out: *fade_out,
            },
            Seek { cart, frame } => Seek {
                cart: *cart,
                frame: *frame,
            },
            SetRegion { cart, start, end } => SetRegion {
                cart: *cart,
                start: *start,
                end: *end,
            },
            SetMaster { gain } => SetMaster { gain: *gain },
            SetLimiter { enabled } => SetLimiter { enabled: *enabled },
            SetLimiterGroups { groups } => SetLimiterGroups { groups: *groups },
        })
    }
}

/// Why a voice ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// Reached its Out point without looping.
    Completed,
    /// Stopped by a command or by another cart (group, stop-others) after its fade.
    Stopped,
    /// Replaced by a retrigger of the same cart.
    Restarted,
    /// Taken for a new voice because the pool was full.
    Stolen,
}

/// Notification from the real-time mixer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    VoiceStarted {
        cart: CartKey,
        voice: VoiceId,
    },
    VoiceEnded {
        cart: CartKey,
        voice: VoiceId,
        reason: EndReason,
    },
    /// A Play command did nothing (e.g. `Retrigger::Ignore` while playing, or empty buffer).
    PlayIgnored {
        cart: CartKey,
    },
}
