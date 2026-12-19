//! Splits captured audio into utterances at silence.
//!
//! Only the local whisper path needs this: whisper transcribes a buffer in one
//! shot, so it has to be handed complete utterances. Deepgram streams
//! continuously and does its own endpointing, so it bypasses this entirely.

use std::time::Duration;

use crate::audio::TARGET_RATE;

/// Frame size for the energy detector: 20 ms, the usual VAD granularity.
const FRAME: usize = TARGET_RATE / 50;
/// RMS above this counts as speech. Loopback silence is normally digital zero,
/// so this only has to clear the noise floor of quiet background music.
const SPEECH_RMS: f32 = 0.008;
/// Silence this long ends an utterance. Long enough to survive the pause inside
/// a sentence, short enough that text appears while the speaker is still going.
const SILENCE_HANG: Duration = Duration::from_millis(700);
/// Ignore blips shorter than this — keyboard clicks, notification chimes.
const MIN_SEGMENT: Duration = Duration::from_millis(400);
/// Force a flush on a monologue rather than buffering without end.
const MAX_SEGMENT: Duration = Duration::from_secs(20);

pub fn samples_for(d: Duration) -> usize {
    (d.as_secs_f32() * TARGET_RATE as f32) as usize
}

/// Accumulates captured audio and cuts it into utterances at silence.
pub struct Segmenter {
    pending: Vec<f32>,
    /// Frames of sub-threshold audio seen since the last speech frame.
    silence: usize,
    /// True once the current buffer contains anything above the threshold.
    has_speech: bool,
    /// Frames that were actually speech. The minimum-length test measures this
    /// rather than the buffer, which also holds the trailing silence — without
    /// the distinction a 100 ms chime plus its 700 ms hang clears a 400 ms floor.
    speech_frames: usize,
    leftover: Vec<f32>,
}

impl Segmenter {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            silence: 0,
            has_speech: false,
            speech_frames: 0,
            leftover: Vec::new(),
        }
    }

    /// Feed newly captured audio; returns any utterances that just completed.
    pub fn push(&mut self, input: &[f32]) -> Vec<Vec<f32>> {
        self.leftover.extend_from_slice(input);
        let mut done = Vec::new();

        let hang_frames = samples_for(SILENCE_HANG) / FRAME;
        let frames = self.leftover.len() / FRAME;

        for i in 0..frames {
            let frame = &self.leftover[i * FRAME..(i + 1) * FRAME];
            let rms = (frame.iter().map(|s| (s * s) as f64).sum::<f64>() / FRAME as f64).sqrt();

            if rms as f32 >= SPEECH_RMS {
                self.has_speech = true;
                self.silence = 0;
                self.speech_frames += 1;
                self.pending.extend_from_slice(frame);
            } else if self.has_speech {
                // Keep trailing silence in the buffer: whisper transcribes the
                // last word more reliably when it is not cut off flush.
                self.silence += 1;
                self.pending.extend_from_slice(frame);
                if self.silence >= hang_frames {
                    done.extend(self.flush());
                }
            }
            // Silence before any speech is simply dropped.

            if self.pending.len() >= samples_for(MAX_SEGMENT) {
                done.extend(self.flush());
            }
        }

        self.leftover.drain(..frames * FRAME);
        done
    }

    fn flush(&mut self) -> Option<Vec<f32>> {
        let segment = std::mem::take(&mut self.pending);
        let speech = std::mem::take(&mut self.speech_frames) * FRAME;
        self.silence = 0;
        self.has_speech = false;
        (speech >= samples_for(MIN_SEGMENT)).then_some(segment)
    }

    pub fn is_buffering(&self) -> bool {
        self.has_speech
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: f32, amplitude: f32) -> Vec<f32> {
        let n = samples_for(Duration::from_secs_f32(seconds));
        (0..n)
            .map(|i| (i as f32 * 0.1).sin() * amplitude)
            .collect()
    }

    #[test]
    fn silence_alone_produces_no_segments() {
        let mut seg = Segmenter::new();
        assert!(seg.push(&tone(2.0, 0.0)).is_empty());
    }

    #[test]
    fn speech_then_silence_emits_one_segment() {
        let mut seg = Segmenter::new();
        assert!(seg.push(&tone(1.0, 0.3)).is_empty(), "should still buffer");
        let out = seg.push(&tone(1.0, 0.0));
        assert_eq!(out.len(), 1);
        // The trailing silence is deliberately kept in the segment.
        assert!(out[0].len() >= samples_for(Duration::from_secs_f32(1.0)));
    }

    #[test]
    fn blips_shorter_than_the_minimum_are_dropped() {
        let mut seg = Segmenter::new();
        seg.push(&tone(0.1, 0.3));
        assert!(seg.push(&tone(1.0, 0.0)).is_empty());
    }

    #[test]
    fn a_monologue_is_flushed_at_the_maximum_length() {
        let mut seg = Segmenter::new();
        let out = seg.push(&tone(MAX_SEGMENT.as_secs_f32() + 1.0, 0.3));
        assert_eq!(out.len(), 1);
    }

}
