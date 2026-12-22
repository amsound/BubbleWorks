//! Bubble control layer: turns pointer, keyboard and MIDI input into engine
//! commands according to the project (bindings, cart behaviours), keeps assets
//! armed, and records a playout log. No UI-framework dependencies.

pub mod assets;
pub mod controller;
pub mod input;
pub mod memory;

pub use assets::{AssetCache, AssetState};
pub use bubble_engine::VoiceSection;
pub use controller::{
    AttrSet, CartClip, CartRuntime, CartState, ControlError, Controller, Conversion, LOG_CAPACITY,
    Learn, LogEntry, LogKind, Machine, MouseButton, OutputTest, PageClip, PreparedFile, PreparedMoves,
    PreparedRelink, ReassignScope, Route, SaveAsDone, SaveAsPlan, StepTrigger, asset_files_of,
    display_label,
};
pub use input::{InputEvent, MidiEvent, TriggerSource, describe};
