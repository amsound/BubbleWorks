//! Bubble audio engine.
//!
//! * [`Engine::new`] creates a connected [`EngineHandle`] (control side) and [`Mixer`]
//!   (audio side). The mixer can be driven by a real device ([`device::AudioOutput`])
//!   or rendered offline in tests.
//! * Commands ([`EngineCommand`]) and events ([`EngineEvent`]) travel through wait-free
//!   SPSC rings; display state is exposed through atomics ([`EngineStatus`]).
//! * Audio is prepared off the audio thread by [`loader`]; long files are streamed
//!   from disk by [`stream`].

pub mod buffer;
mod callback_watch;
pub mod clock;
pub mod command;
mod decode;
pub mod device;
#[cfg(windows)]
mod device_rate;
#[cfg(target_os = "macos")]
#[path = "device_rate_mac.rs"]
mod device_rate;
pub mod device_volume;
pub mod engine;
pub mod events;
pub mod loader;
pub mod markers;
pub mod mixer;
pub mod overview;
pub mod playable;
pub mod status;
pub mod stream;
pub mod testsignal;

pub use buffer::SampleBuffer;
pub use command::{
    CartKey, EndReason, EngineCommand, EngineEvent, Fade, FadeCurve, LIMIT_CHANNELS, PlayParams,
    Retrigger, SectionPlan, StopOthers, StopTarget, VoiceId,
};
pub use events::{DropoutEvent, DropoutKind};
pub use engine::{CommandQueueFull, Engine, EngineConfig, EngineHandle};
pub use mixer::{MAX_BLOCK, Mixer};
pub use overview::Overview;
pub use playable::Playable;
pub use status::{
    Diagnostics, EngineStatus, EventMark, METER_CHANNELS, VoicePeaks, VoicePhase, VoiceSection, VoiceView,
};
pub use stream::{StreamEvent, StreamReport, Streamer, VoiceStream};
pub use testsignal::{TestSignal, test_buffers};

/// Converts decibels to linear gain (−inf for very low values).
pub fn db_to_gain(db: f32) -> f32 {
    if db <= -120.0 {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
}

/// Converts linear gain to decibels.
pub fn gain_to_db(gain: f32) -> f32 {
    if gain <= 0.0 {
        f32::NEG_INFINITY
    } else {
        20.0 * gain.log10()
    }
}
