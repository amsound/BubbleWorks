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
    Arrived, AttrSet, CartClip, CartRuntime, CartState, ControlError, Controller, Conversion, History, LOG_CAPACITY,
    LastStart, Learn, LogEntry, LogKind, Machine, MouseButton, OutputTest, PageClip, PastedFile, PreparedFile, PreparedMoves,
    PreparedRelink, ReassignScope, Route, SaveAsDone, SaveAsPlan, StepTrigger, asset_files_of,
    display_label, rescale_points,
};
pub use input::{InputEvent, MidiEvent, TriggerSource, describe};
