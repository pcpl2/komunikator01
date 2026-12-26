//! Synthetic speech for tests that need a speech detector to agree it is speech. Also used by
//! client-win's tests (through `#[path]`), so it stands on its own.

const SAMPLE_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 960;

/// Two-pole resonator, one formant of the vowel.
#[derive(Default)]
struct Formant(f32, f32);

impl Formant {
    fn run(&mut self, x: f32, freq: f32, width: f32) -> f32 {
        let sr = SAMPLE_RATE as f32;
        let r = (-std::f32::consts::PI * width / sr).exp();
        let a = 2.0 * r * (2.0 * std::f32::consts::PI * freq / sr).cos();
        let y = (1.0 - r) * x + a * self.0 - r * r * self.1;
        self.1 = self.0;
        self.0 = y;
        y
    }
}

/// `seconds` of synthetic speech: voiced syllables of changing vowels and pitch with short
/// pauses, at `level_db` dBFS RMS while it sounds.
pub fn speech(level_db: f32, seconds: usize) -> Vec<[f32; FRAME_SAMPLES]> {
    const VOWELS: [[f32; 3]; 4] =
        [[700.0, 1200.0, 2600.0], [400.0, 2000.0, 2700.0], [450.0, 900.0, 2500.0], [320.0, 2300.0, 3000.0]];
    let sr = SAMPLE_RATE as f32;
    let mut f: [Formant; 3] = Default::default();
    let mut phase = 0.0f32;
    let mut all: Vec<f32> = (0..seconds * SAMPLE_RATE as usize)
        .map(|n| {
            let t = n as f32 / sr;
            let (syllable, within) = ((t / 0.25) as usize, (t % 0.25) / 0.25);
            // Every eighth syllable is a pause.
            let on = if syllable % 8 == 7 { 0.0 } else { (within * std::f32::consts::PI).sin().max(0.0).sqrt() };
            let pitch = 125.0 + 20.0 * (2.0 * std::f32::consts::PI * 0.7 * t).sin() - 15.0 * within;
            phase += pitch / sr;
            let pulse = if phase >= 1.0 { phase -= 1.0; 1.0 } else { 0.0 };
            let v = VOWELS[syllable % 4];
            let mut y = 0.0;
            for (k, form) in f.iter_mut().enumerate() {
                y += form.run(pulse * on, v[k], 80.0 + 40.0 * k as f32) / (k + 1) as f32;
            }
            y
        })
        .collect();
    let voiced: Vec<f32> = all.iter().copied().filter(|x| x.abs() > 1e-6).collect();
    let k = 10f32.powf(level_db / 20.0) / (voiced.iter().map(|x| x * x).sum::<f32>() / voiced.len() as f32).sqrt();
    all.iter_mut().for_each(|x| *x = (*x * k).clamp(-1.0, 1.0));
    all.chunks_exact(FRAME_SAMPLES).map(|c| c.try_into().expect("a whole frame")).collect()
}
