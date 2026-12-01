//! Sample-aligned crossfade primitives for overlapping decoded tracks.
//!
//! The mixer deliberately works on interleaved PCM rather than provider streams. That keeps
//! provider authentication, fetching, and decoding independent of how two ready tracks are
//! blended. The engine can feed equal-format chunks from its two decoders and let this type
//! apply a continuous equal-power envelope.

use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

/// Stateful equal-power crossfade over interleaved PCM frames.
///
/// Both inputs must have the same sample rate, channel count, and interleaving. The caller is
/// responsible for resampling or falling back to a gapless transition when formats differ.
/// mix_into appends the blended frames to output and advances the transition by exactly
/// the number of frames it blended.
#[derive(Clone, Debug)]
pub struct Crossfade {
    total_frames: u64,
    elapsed_frames: u64,
}

impl Crossfade {
    /// Creates a transition lasting duration at sample_rate frames per second.
    /// A zero duration or zero rate produces a one-frame transition rather than dividing by
    /// zero or leaving the transition permanently active.
    pub fn new(duration: Duration, sample_rate: u32) -> Self {
        let frames = (duration.as_secs_f64() * f64::from(sample_rate)).round();
        Self {
            total_frames: if sample_rate == 0 { 1 } else { frames.max(1.0) as u64 },
            elapsed_frames: 0,
        }
    }

    /// Number of PCM frames blended so far.
    pub fn elapsed_frames(&self) -> u64 {
        self.elapsed_frames
    }

    /// Total PCM frames in this transition.
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Whether the outgoing track has fully faded and the incoming track is at unity gain.
    pub fn is_finished(&self) -> bool {
        self.elapsed_frames >= self.total_frames
    }

    /// Blends the shared number of complete frames from two interleaved PCM buffers.
    ///
    /// A cosine/sine equal-power curve avoids the perceived volume dip of a linear crossfade.
    /// The buffers may contain different numbers of samples; incomplete trailing channel frames
    /// are ignored. Returns the number of frames appended to output.
    pub fn mix_into(
        &mut self,
        outgoing: &[f32],
        incoming: &[f32],
        channels: usize,
        output: &mut Vec<f32>,
    ) -> usize {
        if channels == 0 || self.is_finished() {
            return 0;
        }

        let frames = (outgoing.len() / channels)
            .min(incoming.len() / channels)
            .min((self.total_frames - self.elapsed_frames) as usize);

        for frame in 0..frames {
            let progress = if self.total_frames <= 1 {
                1.0
            } else {
                (self.elapsed_frames + frame as u64) as f32 / (self.total_frames - 1) as f32
            };
            let angle = progress.clamp(0.0, 1.0) * FRAC_PI_2;
            let outgoing_gain = angle.cos();
            let incoming_gain = angle.sin();
            let start = frame * channels;
            for channel in 0..channels {
                let index = start + channel;
                output.push(outgoing[index] * outgoing_gain + incoming[index] * incoming_gain);
            }
        }

        self.elapsed_frames += frames as u64;
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaches_both_endpoints_for_mono_audio() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 3);
        let mut output = Vec::new();
        assert_eq!(fade.mix_into(&[1.0; 3], &[0.0; 3], 1, &mut output), 3);
        assert!((output[0] - 1.0).abs() < 1e-6);
        assert!(output[2].abs() < 1e-6);
        assert!(fade.is_finished());
    }

    #[test]
    fn preserves_interleaved_stereo_frames() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 2);
        let mut output = Vec::new();
        assert_eq!(fade.mix_into(&[1.0, 0.5, 1.0, 0.5], &[0.0; 4], 2, &mut output), 2);
        assert_eq!(output.len(), 4);
        assert!((output[0] - 1.0).abs() < 1e-6);
        assert!((output[2] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn processes_partial_chunks_without_restarting_the_curve() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 4);
        let mut output = Vec::new();
        assert_eq!(fade.mix_into(&[1.0; 2], &[0.0; 2], 1, &mut output), 2);
        assert_eq!(fade.elapsed_frames(), 2);
        assert_eq!(fade.mix_into(&[1.0; 2], &[0.0; 2], 1, &mut output), 2);
        assert!(fade.is_finished());
        assert_eq!(output.len(), 4);
    }

    #[test]
    fn equal_power_curve_keeps_both_tracks_audible_in_the_middle() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 3);
        let mut output = Vec::new();
        fade.mix_into(&[1.0; 3], &[1.0; 3], 1, &mut output);
        let expected = 2.0_f32.sqrt();
        assert!((output[1] - expected).abs() < 1e-5);
    }

    #[test]
    fn completed_transition_does_not_append_or_advance_again() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 2);
        let mut output = Vec::new();
        assert_eq!(fade.mix_into(&[1.0; 2], &[0.0; 2], 1, &mut output), 2);
        let previous = output.clone();
        assert_eq!(fade.mix_into(&[1.0; 2], &[0.0; 2], 1, &mut output), 0);
        assert_eq!(output, previous);
        assert_eq!(fade.elapsed_frames(), 2);
    }

    #[test]
    fn ignores_incomplete_frames_and_zero_channels() {
        let mut fade = Crossfade::new(Duration::from_secs(1), 2);
        let mut output = Vec::new();
        assert_eq!(fade.mix_into(&[1.0, 0.5, 99.0], &[0.0; 3], 2, &mut output), 1);
        assert_eq!(output.len(), 2);
        assert_eq!(fade.mix_into(&[1.0], &[0.0], 0, &mut output), 0);
    }
}
