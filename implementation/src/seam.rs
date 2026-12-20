//! The audio of one synthesized chunk on its way to playback: the model's own leading and trailing
//! silence trimmed, then time-stretched to `voice_speed`, so the pause between two chunks is
//! [`CHUNK_PAUSE_MS`] rather than whatever silence the model happened to end on (10–730 ms).

use crate::audio::SAMPLE_RATE;
use crate::stretch::TimeStretch;

/// Silence between two chunks, at `voice_speed` 1. Chosen by blind listening.
pub const CHUNK_PAUSE_MS: usize = 500;
/// Analysis frame, 10 ms.
const FRAME: usize = SAMPLE_RATE as usize / 100;
/// A frame quieter than this (RMS, dBFS) is silence: Breeze's floor between words sits near -62,
/// its speech between -40 and -20.
const SILENCE_DB: f32 = -50.0;
/// Kept before the first sound frame, so a soft onset ("h", "f") is not clipped.
const PRE_ROLL_FRAMES: usize = 4;
/// Kept after the last sound frame and faded out, so a decaying sound is not cut.
const TAIL_FRAMES: usize = 6;

/// The pause before a chunk that follows another, in samples at `speed`.
pub fn pause_samples(speed: f32) -> usize {
    (SAMPLE_RATE as f32 * CHUNK_PAUSE_MS as f32 / 1000.0 / speed).round() as usize
}

/// Trims leading and trailing silence from audio fed in pieces. Silence after a sound is held back
/// until another sound follows it (and is then released unchanged) or the chunk ends (and is
/// dropped but for a faded tail), so sound itself is never delayed by more than one frame.
#[derive(Default)]
struct SilenceTrim {
    /// The incomplete frame at the end of the input so far.
    partial: Vec<f32>,
    sounded: bool,
    /// Before the first sound: the latest silence, up to the pre-roll. After it: the silence since
    /// the last sound.
    held: Vec<f32>,
}

impl SilenceTrim {
    fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        self.partial.extend_from_slice(samples);
        let whole = self.partial.len() / FRAME * FRAME;
        let mut out = Vec::new();
        for frame in self.partial[..whole].chunks(FRAME) {
            let energy = frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32;
            let sound = 10.0 * energy.max(1e-12).log10() > SILENCE_DB;
            if sound {
                self.sounded = true;
                out.append(&mut self.held);
                out.extend_from_slice(frame);
            } else {
                self.held.extend_from_slice(frame);
                if !self.sounded {
                    let excess = self.held.len().saturating_sub(PRE_ROLL_FRAMES * FRAME);
                    self.held.drain(..excess);
                }
            }
        }
        self.partial.drain(..whole);
        out
    }

    fn finish(&mut self) -> Vec<f32> {
        if !self.sounded {
            return Vec::new();
        }
        let mut tail = std::mem::take(&mut self.held);
        tail.append(&mut self.partial);
        tail.truncate(TAIL_FRAMES * FRAME);
        let n = tail.len();
        for (i, s) in tail.iter_mut().enumerate() {
            *s *= 1.0 - i as f32 / n as f32;
        }
        tail
    }
}

/// One chunk's audio: trimmed, then stretched.
pub struct ChunkAudio {
    trim: SilenceTrim,
    stretch: TimeStretch,
}

impl ChunkAudio {
    pub fn new(speed: f32) -> Self {
        Self { trim: SilenceTrim::default(), stretch: TimeStretch::new(speed) }
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let trimmed = self.trim.push(samples);
        self.stretch.push(&trimmed)
    }

    pub fn finish(&mut self) -> Vec<f32> {
        let tail = self.trim.finish();
        let mut out = self.stretch.push(&tail);
        out.extend(self.stretch.finish());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(samples: usize) -> Vec<f32> {
        (0..samples).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect()
    }

    fn trimmed(input: &[f32], piece: usize) -> Vec<f32> {
        let mut trim = SilenceTrim::default();
        let mut out = Vec::new();
        for chunk in input.chunks(piece) {
            out.extend(trim.push(chunk));
        }
        out.extend(trim.finish());
        out
    }

    #[test]
    fn leading_and_trailing_silence_shrink_to_the_pre_roll_and_tail() {
        let sound = tone(FRAME * 50);
        let input = [vec![0.0; FRAME * 30], sound.clone(), vec![0.0; FRAME * 40]].concat();
        for piece in [1, 97, FRAME, 5000] {
            let out = trimmed(&input, piece);
            assert_eq!(out.len(), (PRE_ROLL_FRAMES + 50 + TAIL_FRAMES) * FRAME, "pieces of {piece}");
            assert_eq!(&out[PRE_ROLL_FRAMES * FRAME..][..sound.len()], &sound[..]);
        }
    }

    #[test]
    fn silence_between_sounds_is_kept_whole() {
        let input = [tone(FRAME * 20), vec![0.0; FRAME * 35], tone(FRAME * 20)].concat();
        assert_eq!(&trimmed(&input, 480)[..input.len()], &input[..]);
    }

    #[test]
    fn all_silence_yields_nothing() {
        assert!(trimmed(&vec![0.0; FRAME * 30], 100).is_empty());
    }

    #[test]
    fn the_pause_shortens_with_speed() {
        assert_eq!(pause_samples(1.0), SAMPLE_RATE as usize * CHUNK_PAUSE_MS / 1000);
        assert_eq!(pause_samples(2.0), pause_samples(1.0) / 2);
    }
}
