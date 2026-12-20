//! Audio playback: the browser page (`audio_web`) is fed mono PCM at [`SAMPLE_RATE`], and one
//! [`Playback`] tracks when everything queued will have finished sounding. `speak` feeds it
//! synthesized speech (see `tts`), decoded audio blobs, or both in the order they were written.

use crate::audio_web;
use anyhow::{Result, anyhow};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Playback sample rate, which is also Chatterbox's synthesis rate (24 kHz mono).
pub const SAMPLE_RATE: u32 = 24000;

pub struct Playback {
    /// Wall-clock instant at which all audio broadcast so far will have finished playing. Each
    /// chunk advances it: a chunk of duration `d` broadcast at `t` finishes at `max(prev, t) + d` —
    /// the `max` accounts for the browser buffering ahead (audio produced faster than realtime) or
    /// under-running during a stall (slower than realtime).
    playback_end: Mutex<Instant>,
    /// Set once everything queued has been produced and sent.
    queue_done: AtomicBool,
    /// Set to ask the producer to discard what is still queued and stop (race cancellation).
    cancelled: AtomicBool,
}

impl Playback {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            playback_end: Mutex::new(Instant::now()),
            queue_done: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        })
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn mark_queue_done(&self) {
        self.queue_done.store(true, Ordering::Relaxed);
    }

    pub fn queue_done_flag(&self) -> &AtomicBool {
        &self.queue_done
    }

    /// Whether anything is still being produced or still has playing time left.
    pub fn audio_in_flight(&self) -> bool {
        !self.queue_done.load(Ordering::Relaxed)
            || *self.playback_end.lock().unwrap() > Instant::now()
    }

    /// Broadcasts one chunk, holding it until the page can play it audibly, and advances the
    /// playback estimate. `false` means the wait was cancelled and nothing was sent.
    pub fn emit(&self, pcm: &[i16], broadcaster: &audio_web::AudioBroadcaster) -> bool {
        // Broadcasting into a muted player would lose the audio; holding keeps `playback_end` and
        // `queue_done` from advancing, so the task stays unfinished until the user can hear it.
        while !audio_web::audible_ready() {
            if self.cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if self.cancelled() {
            return false;
        }
        broadcaster.send(pcm_to_bytes(pcm));
        let dur = Duration::from_secs_f64(pcm.len() as f64 / SAMPLE_RATE as f64);
        let mut end = self.playback_end.lock().unwrap();
        *end = (*end).max(Instant::now()) + dur;
        true
    }
}

/// Sets an `AtomicBool` when dropped — used so a producer marks its queue finished on every exit
/// path (error, cancel, or normal close), guaranteeing a waiter can't hang.
pub struct SetOnDrop<'a>(pub &'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A cloneable waiter on a [`Playback`], so a caller can await playback without holding the
/// producing session's lock across the await.
#[derive(Clone)]
pub struct PlaybackHandle(Arc<Playback>);

impl PlaybackHandle {
    pub fn new(playback: Arc<Playback>) -> Self {
        Self(playback)
    }

    pub fn queue_done_flag(&self) -> &AtomicBool {
        &self.0.queue_done
    }

    pub fn interrupt(&self) {
        self.0.cancel();
        audio_web::stop_playback();
    }

    /// Resolves once everything queued has been produced and its playing time has elapsed.
    pub async fn wait_until_played(&self) -> Result<()> {
        loop {
            if self.0.queue_done.load(Ordering::Relaxed) {
                let remaining = self
                    .0
                    .playback_end
                    .lock()
                    .unwrap()
                    .saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                // Sleep the remaining playback time, capped so clock skew or a late chunk is still
                // re-checked promptly.
                tokio::time::sleep(remaining.min(Duration::from_millis(200))).await;
            } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Plays already-decoded segments in order on a worker thread. This is the whole `speak` path when
/// the text holds nothing but audio blobs, so no speech engine is involved.
pub fn play_segments(segments: Vec<Vec<i16>>) -> Result<PlaybackHandle> {
    let broadcaster = audio_web::get_or_start(SAMPLE_RATE, 1)?;
    let playback = Playback::new();
    let worker = playback.clone();
    std::thread::spawn(move || {
        let _done = SetOnDrop(&worker.queue_done);
        for segment in segments {
            if !worker.emit(&segment, &broadcaster) {
                break;
            }
        }
    });
    Ok(PlaybackHandle::new(playback))
}

/// Decodes an audio blob to mono PCM at [`SAMPLE_RATE`]. WAV only — the engine links no general
/// audio decoder, so anything else is reported rather than played as noise.
pub fn decode_audio(bytes: &[u8], uri: &str) -> Result<Vec<i16>> {
    let samples = load_wav_24k(bytes).map_err(|e| anyhow!("decoding audio '{uri}': {e}"))?;
    Ok(samples.iter().copied().map(f32_to_i16).collect())
}

pub fn f32_to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

pub fn pcm_to_bytes(pcm: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for &s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Decodes a WAV byte buffer to mono f32 at [`SAMPLE_RATE`] (`soxr`-equivalent quality via
/// `rubato`). Matches the TTS reference pipeline's `librosa.load(sr=S3GEN_SR)`.
pub fn load_wav_24k(bytes: &[u8]) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes))
        .map_err(|e| anyhow!("not a readable WAV: {e}"))?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().filter_map(|s| s.ok()).collect(),
        hound::SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .filter_map(|s| s.ok())
                .map(|s| s as f32 / max)
                .collect()
        }
    };
    let mono: Vec<f32> = if channels == 1 {
        raw
    } else {
        raw.chunks(channels)
            .map(|f| f.iter().sum::<f32>() / channels as f32)
            .collect()
    };
    if spec.sample_rate == SAMPLE_RATE {
        return Ok(mono);
    }
    resample(&mono, spec.sample_rate, SAMPLE_RATE)
}

pub fn resample(input: &[f32], from: u32, to: u32) -> Result<Vec<f32>> {
    use rubato::{
        Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
    };
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let params = SincInterpolationParameters {
        sinc_len: 256,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 256,
        window: WindowFunction::BlackmanHarris2,
    };
    let mut resampler =
        SincFixedIn::<f32>::new(to as f64 / from as f64, 2.0, params, input.len(), 1)
            .map_err(|e| anyhow!("resampler init: {e}"))?;
    let out = resampler
        .process(&[input.to_vec()], None)
        .map_err(|e| anyhow!("resample: {e}"))?;
    Ok(out.into_iter().next().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_clamps() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(2.0), 32767);
        assert_eq!(f32_to_i16(-2.0), -32767);
    }

    #[test]
    fn pcm_bytes_are_little_endian_s16() {
        assert_eq!(pcm_to_bytes(&[1, -1]), vec![1, 0, 255, 255]);
    }
}
