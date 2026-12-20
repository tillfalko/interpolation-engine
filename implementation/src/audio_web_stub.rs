//! `audio_web` for builds without the `tts` feature: there is no audio page.

use std::time::Duration;

pub async fn wait_for_idle(_idle_for: Duration, _max_wait: Duration, _extra_wait: Duration) {}

pub fn set_error(_msg: impl Into<String>) {}
