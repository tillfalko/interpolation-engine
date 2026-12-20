//! Library surface for the interpolation engine. The `main` binary is a thin CLI on top of this,
//! and the integration tests and benchmarks reach the engine internals through here.

pub mod analyzer;
#[cfg(feature = "audio")]
pub mod audio;
#[cfg(not(feature = "audio"))]
#[path = "audio_stub.rs"]
pub mod audio;
#[cfg(feature = "audio")]
pub mod audio_web;
#[cfg(not(feature = "audio"))]
#[path = "audio_web_stub.rs"]
pub mod audio_web;
pub mod blob;
pub mod chat;
pub mod color;
pub mod common;
pub mod edit_pairs;
pub mod filter;
pub mod image_render;
pub mod interp;
pub mod math;
pub mod normalize;

/// A `voice_speed` value as a stretch factor: any finite number above zero.
pub fn stretch_speed(raw: &str) -> Option<f32> {
    raw.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0)
}
#[cfg(feature = "tts")]
pub mod seam;
#[cfg(feature = "tts")]
pub mod stretch;
pub mod model;
pub mod parser;
pub mod runtime;
pub mod save;
pub mod save_states;
#[cfg(feature = "tts")]
pub mod tts;
#[cfg(not(feature = "tts"))]
#[path = "tts_stub.rs"]
pub mod tts;
pub mod ui;
