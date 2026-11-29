//! Which build this is, so a log or crash report says exactly which exe wrote it.
//!
//! Only the application crate depends on this one, so a new stamp recompiles this tiny
//! crate and the interface crate, never the engine or the core.

/// "built 2026-11-26 14:03 UTC, commit cfd4b7b" (", with uncommitted changes" when the
/// working tree differed from the commit; "commit unknown" without git).
pub const BUILD: &str = env!("BUBBLE_BUILD");
