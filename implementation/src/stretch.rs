//! Pitch-preserving time stretch (WSOLA) over streamed audio, for `voice_speed`.

use crate::audio::SAMPLE_RATE;

/// WSOLA frame, 30 ms at 24 kHz. Long enough to span a pitch period of even a low voice.
const FRAME: usize = SAMPLE_RATE as usize * 30 / 1000;
/// Synthesis hop: Hann frames at 50% overlap.
const HOP_S: usize = FRAME / 2;
/// How far the analysis position may slide to find a well-aligned frame, 10 ms — one pitch period
/// at 100 Hz, so a candidate matching the previous frame's phase is always in reach.
const SEARCH: usize = SAMPLE_RATE as usize * 10 / 1000;
/// Samples compared when scoring a candidate. Shorter than the frame: alignment is decided by the
/// leading edge that has to splice cleanly onto what was already emitted.
const CORR: usize = 256;

/// Stretches one utterance fed in pieces so the result is `1/speed` as long, leaving pitch
/// untouched. [`push`](Self::push) returns the output that no later input can change, which trails
/// the input by about 50 ms; [`finish`](Self::finish) returns the rest. The concatenated output is
/// the same however the input was split.
///
/// WSOLA: overlap-add at a fixed synthesis hop, taking each analysis frame from a small search
/// window around the ideal position, picked by best correlation with the waveform that naturally
/// followed the previous frame. Splicing at waveform-similar points is what keeps pitch and formants
/// intact; a phase vocoder would smear the plosives and breaths that make speech sound like speech.
pub struct TimeStretch {
    /// `None` at unit speed: input passes straight through.
    speed: Option<f64>,
    window: Vec<f32>,
    input: Vec<f32>,
    out: Vec<f32>,
    weight: Vec<f32>,
    /// Start of the frame placed last, or of the first frame before any is placed.
    analysis: isize,
    /// Where the next frame goes in `out`; every sample before it is final.
    synthesis: usize,
    frames: isize,
    /// Set after a frame is placed: the input position that naturally follows it, which the next
    /// frame is matched against once enough input has arrived to search.
    pending: Option<usize>,
    emitted: usize,
}

impl TimeStretch {
    /// `speed` must be finite and positive. At exactly 1 the input passes through untouched, with
    /// no delay.
    pub fn new(speed: f32) -> Self {
        assert!(speed.is_finite() && speed > 0.0, "speed {speed}");
        // Hann at 50% overlap sums to a constant, so overlap-add needs no correction except where
        // frames run out at the edges — which the running window sum handles.
        let window = (0..FRAME)
            .map(|k| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * k as f32 / FRAME as f32).cos())
            .collect();
        Self {
            speed: (speed != 1.0).then_some(speed as f64),
            window,
            input: Vec::new(),
            out: Vec::new(),
            weight: Vec::new(),
            analysis: 0,
            synthesis: 0,
            frames: 0,
            pending: None,
            emitted: 0,
        }
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        if self.speed.is_none() {
            return samples.to_vec();
        }
        self.input.extend_from_slice(samples);
        self.run(false);
        self.drain(self.synthesis)
    }

    pub fn finish(&mut self) -> Vec<f32> {
        if self.speed.is_none() {
            return Vec::new();
        }
        self.run(true);
        if self.frames == 0 {
            // Shorter than one frame: nothing to splice, so it plays as it is.
            return std::mem::take(&mut self.input);
        }
        // The utterance runs as long as the overlap-add made it: `speed` scales the rate, it does
        // not promise an exact length, and forcing one would chop the final frame.
        self.drain(self.out.len())
    }

    /// Places every frame the input allows. Before `eof`, a frame's successor is chosen only once
    /// its whole search window has arrived, so the choice is the one complete input would give.
    fn run(&mut self, eof: bool) {
        let speed = self.speed.expect("stretching");
        loop {
            if let Some(natural) = self.pending {
                // Where frame `frames` reads from at exactly `speed`, so the rate carries no
                // rounding error.
                let target = (self.frames as f64 * HOP_S as f64 * speed).round() as isize;
                // Every candidate frame must be in hand, so the choice is the one complete input
                // would give.
                let needed = (natural + CORR).max(target.max(0) as usize + SEARCH + FRAME);
                if !eof && self.input.len() < needed {
                    return;
                }
                // The read position has reached the last whole frame: the clip is consumed.
                let last_start = self.input.len() as isize - FRAME as isize;
                if target > last_start {
                    return;
                }
                self.analysis = best_match(&self.input, natural, target, last_start);
                self.pending = None;
            }
            let start = self.analysis as usize;
            if start + FRAME > self.input.len() {
                return;
            }
            let end = self.synthesis + FRAME;
            if self.out.len() < end {
                self.out.resize(end, 0.0);
                self.weight.resize(end, 0.0);
            }
            for k in 0..FRAME {
                self.out[self.synthesis + k] += self.input[start + k] * self.window[k];
                self.weight[self.synthesis + k] += self.window[k];
            }
            // Whatever followed the samples just emitted is what the next frame should sound like.
            // The target walks a fixed grid rather than following where the search settled, so
            // alignment jitter cannot accumulate into a drifting rate.
            self.pending = Some(start + HOP_S);
            self.synthesis += HOP_S;
            self.frames += 1;
        }
    }

    fn drain(&mut self, upto: usize) -> Vec<f32> {
        let upto = upto.min(self.out.len());
        let ready = (self.emitted..upto)
            .map(|i| {
                let w = self.weight[i];
                if w > 1e-6 { self.out[i] / w } else { self.out[i] }
            })
            .collect();
        self.emitted = upto.max(self.emitted);
        ready
    }
}

/// Stretches a whole clip at once.
pub fn time_stretch(samples: &[f32], speed: f32) -> Vec<f32> {
    let mut stretch = TimeStretch::new(speed);
    let mut out = stretch.push(samples);
    out.extend(stretch.finish());
    out
}

/// Analysis position near `target` whose frame best continues the waveform at `natural`, scored by
/// correlation normalized against candidate energy so a loud stretch cannot win on volume alone.
///
/// Candidates are tried outward from `target`, so a periodic waveform — which correlates equally
/// well at every pitch period — settles on the position nearest the ideal hop. Frames may repeat
/// input, which is how slowing down works; `target` advancing on a fixed grid keeps the read
/// position moving at `speed`.
/// Only frames that fit, starting at or before `last_start`, are candidates.
fn best_match(samples: &[f32], natural: usize, target: isize, last_start: isize) -> isize {
    let clamp = |v: isize| v.clamp(0, last_start);
    if natural + CORR > samples.len() {
        return clamp(target);
    }
    let reference = &samples[natural..natural + CORR];
    let low = clamp(target - SEARCH as isize);
    let high = clamp(target + SEARCH as isize);
    let score_at = |candidate: isize| -> f32 {
        let frame = &samples[candidate as usize..candidate as usize + CORR];
        let (mut dot, mut energy) = (0.0f32, 0.0f32);
        for (r, f) in reference.iter().zip(frame) {
            dot += r * f;
            energy += f * f;
        }
        if energy > 1e-9 { dot / energy.sqrt() } else { 0.0 }
    };
    let mut best = clamp(target).max(low.min(high));
    let mut best_score = f32::NEG_INFINITY;
    for offset in 0..=SEARCH as isize {
        for candidate in [target + offset, target - offset] {
            if candidate < low || candidate > high {
                continue;
            }
            let score = score_at(candidate);
            if score > best_score {
                best_score = score;
                best = candidate;
            }
            if offset == 0 {
                break;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, seconds: f32) -> Vec<f32> {
        (0..(SAMPLE_RATE as f32 * seconds) as usize)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    /// Frequency from zero crossings, ignoring the edges.
    fn pitch(samples: &[f32]) -> f32 {
        let body = &samples[samples.len() / 10..samples.len() * 9 / 10];
        let crossings = body.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f32 * SAMPLE_RATE as f32 / body.len() as f32
    }

    #[test]
    fn duration_scales_by_the_inverse_of_speed_at_unchanged_pitch() {
        let input = tone(180.0, 2.0);
        for speed in [0.1f32, 0.25, 0.5, 0.8, 1.25, 1.5, 2.0, 4.0] {
            let out = time_stretch(&input, speed);
            let ratio = out.len() as f32 / (input.len() as f32 / speed);
            assert!((0.97..1.03).contains(&ratio), "speed {speed}: length ratio {ratio}");
            assert!((pitch(&out) - 180.0).abs() < 4.0, "speed {speed}: pitch {}", pitch(&out));
            let peak = out[out.len() / 4..out.len() * 3 / 4].iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((0.42..0.58).contains(&peak), "speed {speed}: peak {peak}");
        }
    }

    #[test]
    fn streamed_pieces_give_the_same_output_as_the_whole_clip() {
        let input: Vec<f32> = tone(150.0, 1.3)
            .iter()
            .zip(tone(410.0, 1.3))
            .enumerate()
            .map(|(i, (a, b))| a * 0.7 + b * 0.3 * ((i / 3000) % 2) as f32)
            .collect();
        for speed in [0.5f32, 1.0, 1.6, 3.0] {
            let whole = time_stretch(&input, speed);
            for piece in [1usize, 97, 480, 4000] {
                let mut stretch = TimeStretch::new(speed);
                let mut out = Vec::new();
                for chunk in input.chunks(piece) {
                    out.extend(stretch.push(chunk));
                }
                out.extend(stretch.finish());
                assert_eq!(out, whole, "speed {speed}, pieces of {piece}");
            }
        }
    }

    #[test]
    fn extreme_speeds_keep_pitch_and_rate() {
        for (speed, seconds) in [(0.002f32, 0.04f32), (0.02, 0.3), (0.05, 0.5), (20.0, 6.0)] {
            let input = tone(180.0, seconds);
            let out = time_stretch(&input, speed);
            // The last frame's worth of input is read once, unstretched.
            let expected = (input.len() - FRAME) as f32 / speed + FRAME as f32;
            let ratio = out.len() as f32 / expected;
            assert!((0.9..1.1).contains(&ratio), "speed {speed}: length ratio {ratio}");
            assert!((pitch(&out) - 180.0).abs() < 4.0, "speed {speed}: pitch {}", pitch(&out));
        }
    }

    #[test]
    fn output_trails_the_input_by_a_bounded_delay() {
        let input = tone(200.0, 2.0);
        for speed in [0.5f32, 2.0, 4.0] {
            let mut stretch = TimeStretch::new(speed);
            let mut fed = 0usize;
            let mut out = 0usize;
            for chunk in input.chunks(480) {
                fed += chunk.len();
                out += stretch.push(chunk).len();
                let behind = fed as f32 / speed - out as f32;
                assert!(behind < SAMPLE_RATE as f32 * 0.12, "speed {speed}: {behind} samples behind");
            }
        }
    }

    #[test]
    fn unit_speed_and_clips_shorter_than_a_frame_pass_through() {
        let input = tone(200.0, 0.5);
        let mut stretch = TimeStretch::new(1.0);
        for chunk in input.chunks(97) {
            assert_eq!(stretch.push(chunk), chunk);
        }
        assert!(stretch.finish().is_empty());
        let tiny = tone(200.0, 0.01);
        assert_eq!(time_stretch(&tiny, 2.0), tiny);
    }
}

