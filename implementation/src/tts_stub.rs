//! `tts` for builds without the `tts` feature: the same interface, and no session can be started.

use anyhow::{Result, anyhow};
use std::convert::Infallible;

pub struct TtsSession(Infallible);

impl TtsSession {
    pub fn start(
        _voice_sample_path: String,
        _voice_transcript_path: String,
        _instruction: String,
        _speed: f32,
    ) -> Result<Self> {
        Err(anyhow!("interpolation-engine was built without the `tts` feature"))
    }

    pub fn write(&mut self, _text: &str) {
        match self.0 {}
    }

    pub fn write_audio(&mut self, _pcm: Vec<i16>) {
        match self.0 {}
    }

    pub fn finish(&mut self) {
        match self.0 {}
    }

    pub fn close_input(&mut self) {
        match self.0 {}
    }

    pub fn playback(&self) -> crate::audio::PlaybackHandle {
        match self.0 {}
    }

    pub fn interrupt(&mut self) {
        match self.0 {}
    }
}
