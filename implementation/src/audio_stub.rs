//! `audio` for builds without the `audio` feature: nothing can be played.

use anyhow::{Result, anyhow};
use std::convert::Infallible;

pub const SAMPLE_RATE: u32 = 24000;

pub struct PlaybackHandle(Infallible);

impl PlaybackHandle {
    pub fn interrupt(&self) {
        match self.0 {}
    }

    pub async fn wait_until_played(&self) -> Result<()> {
        match self.0 {}
    }
}

pub fn play_segments(_segments: Vec<Vec<i16>>) -> Result<PlaybackHandle> {
    Err(anyhow!(
        "interpolation-engine was built without the `audio` feature"
    ))
}

pub fn decode_audio(_bytes: &[u8], _uri: &str) -> Result<Vec<i16>> {
    Err(anyhow!(
        "interpolation-engine was built without the `audio` feature"
    ))
}
