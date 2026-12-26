//! Automatic microphone gain (WebRTC AGC2, via sonora): brings quiet people up to the level
//! of the others, so nobody has to be turned up by everyone else. A limiter keeps the result
//! from clipping.

use sonora::config::{AdaptiveDigital, GainController2};
use sonora::{AudioProcessing, Config, StreamConfig};

use super::frame::{Pcm, FRAME_SAMPLES, SAMPLE_RATE};

/// WebRTC processes 10 ms at a time.
const CHUNK: usize = SAMPLE_RATE as usize / 100;
/// The controller can only amplify. Turning the input down by this much first, and starting
/// with the same gain, lets it turn a loud voice down as well.
const PRE_CUT_DB: f32 = 12.0;
/// Enough for a quiet microphone; more would lift the far end of the room.
const MAX_GAIN_DB: f32 = 30.0;
/// Noise may be raised to here along with the voice, but no further.
const MAX_NOISE_DBFS: f32 = -40.0;

const _: () = assert!(FRAME_SAMPLES.is_multiple_of(CHUNK));

pub struct AutoGain {
    apm: AudioProcessing,
    pre_cut: f32,
}

impl Default for AutoGain {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoGain {
    /// Builds the processor; done once, outside the real-time loop.
    pub fn new() -> Self {
        let adaptive = AdaptiveDigital {
            max_gain_db: MAX_GAIN_DB + PRE_CUT_DB,
            // Starts at the microphone's own level: a loud voice must not blast the others
            // before its level is known.
            initial_gain_db: PRE_CUT_DB,
            max_output_noise_level_dbfs: MAX_NOISE_DBFS,
            ..Default::default()
        };
        let config = Config {
            gain_controller2: Some(GainController2 { adaptive_digital: Some(adaptive), ..Default::default() }),
            ..Default::default()
        };
        let mono = StreamConfig::new(SAMPLE_RATE, 1);
        let apm = AudioProcessing::builder().config(config).capture_config(mono).render_config(mono).build();
        Self { apm, pre_cut: 10f32.powf(-PRE_CUT_DB / 20.0) }
    }

    /// Applies the gain to `pcm` in place. Fed every frame, sent or not: it learns the level
    /// from speech only.
    pub fn process(&mut self, pcm: &mut Pcm) {
        let mut input = [0f32; CHUNK];
        for chunk in pcm.chunks_exact_mut(CHUNK) {
            for (i, s) in input.iter_mut().zip(chunk.iter()) {
                *i = s * self.pre_cut;
            }
            if let Err(e) = self.apm.process_capture_f32(&[&input], &mut [chunk]) {
                tracing::warn!("gain control failed: {e:?}");
                for (s, i) in chunk.iter_mut().zip(input.iter()) {
                    *s = i / self.pre_cut;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::codec::tests::rms;
    use crate::audio::test_speech::speech;

    fn db(x: f32) -> f32 {
        20.0 * x.max(1e-9).log10()
    }

    /// Level (dBFS RMS) and peak over the last two seconds, the gain being applied throughout.
    fn settled(mut frames: Vec<Pcm>) -> (f32, f32) {
        let mut agc = AutoGain::new();
        frames.iter_mut().for_each(|f| agc.process(f));
        let last: Vec<f32> = frames[frames.len() - 100..].iter().flatten().copied().collect();
        (db(rms(&last)), last.iter().fold(0.0, |p, x| p.max(x.abs())))
    }

    #[test]
    fn quiet_and_loud_voices_end_up_alike() {
        let (normal, _) = settled(speech(-28.0, 12));
        for level in [-45.0, -36.0, -20.0, -14.0] {
            let (after, peak) = settled(speech(level, 12));
            assert!((after - normal).abs() < 4.0, "{level} -> {after:.1} dBFS, a normal voice: {normal:.1}");
            assert!(peak <= 1.0, "{level}: peak {peak}");
        }
        assert!((-28.0..-18.0).contains(&normal), "a normal voice at {normal:.1} dBFS");
    }

    /// With noise suppression off, a fan must not make the speaker quieter than before.
    #[test]
    fn a_noisy_room_does_not_silence_the_speaker() {
        let mut seed = 1u32;
        let mut frames = speech(-26.0, 12);
        for x in frames.iter_mut().flatten() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *x += ((seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * 0.017;
        }
        let (after, _) = settled(frames);
        assert!(after > -29.0, "-26 -> {after:.1} dBFS");
    }

    #[test]
    fn the_first_words_keep_their_level() {
        let input = speech(-20.0, 1);
        let mut agc = AutoGain::new();
        let mut out = input.clone();
        out.iter_mut().for_each(|f| agc.process(f));
        let level = |f: &[Pcm]| db(rms(&f[..15].iter().flatten().copied().collect::<Vec<_>>()));
        assert!((level(&out) - level(&input)).abs() < 2.0, "{:.1} -> {:.1}", level(&input), level(&out));
    }

    #[test]
    fn hiss_without_speech_is_not_raised() {
        let mut seed = 1u32;
        let hiss: Vec<Pcm> = (0..400)
            .map(|_| {
                std::array::from_fn(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * 0.002
                })
            })
            .collect();
        let before = db(rms(&hiss[0]));
        let (after, _) = settled(hiss);
        assert!(after < before + 2.0, "{before:.1} -> {after:.1} dBFS");
    }
}
