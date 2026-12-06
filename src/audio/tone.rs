//! A short, friendly test sound.

use std::f32::consts::TAU;
use std::time::Duration;

/// Silence before the chime. A room only starts when something plays to its
/// output, and whatever is played before the speaker has connected is lost,
/// so the chime waits until it surely has.
pub const LEAD_IN: Duration = Duration::from_secs(4);

/// Three rising notes after `lead_in` of silence, as interleaved 16-bit
/// stereo.
pub fn chime(sample_rate: u32, lead_in: Duration) -> Vec<i16> {
    const NOTES: [(f32, f32); 3] = [(523.25, 0.0), (659.25, 0.28), (783.99, 0.56)];
    const NOTE_SECONDS: f32 = 1.4;
    const LEVEL: f32 = 0.22;
    let rate = sample_rate as f32;
    let lead = (lead_in.as_secs_f32() * rate) as usize;
    let length = lead + ((NOTES[NOTES.len() - 1].1 + NOTE_SECONDS + 0.5) * rate) as usize;
    let mut mono = vec![0.0f32; length];
    for (frequency, start) in NOTES {
        let first = lead + (start * rate) as usize;
        for i in 0..(NOTE_SECONDS * rate) as usize {
            let t = i as f32 / rate;
            // A quick attack and a bell-like decay, with a soft octave on top.
            let envelope = (t / 0.008).min(1.0) * (-t * 3.2).exp();
            let wave = (TAU * frequency * t).sin() + 0.25 * (TAU * frequency * 2.0 * t).sin();
            mono[first + i] += wave * envelope * LEVEL;
        }
    }
    mono.iter()
        .flat_map(|&v| {
            let sample = (v.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
            [sample, sample]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chime_follows_the_silence_and_stays_moderate() {
        let rate = 48_000;
        let samples = chime(rate, Duration::from_secs(1));
        assert_eq!(samples.len() % 2, 0);
        let lead = rate as usize * 2;
        assert!(samples[..lead].iter().all(|&s| s == 0), "the lead-in is silent");
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((4_000..20_000).contains(&peak), "audible but not loud: {peak}");
        assert!(samples[samples.len() - 200..].iter().all(|s| s.unsigned_abs() < 400), "it fades out");
        let seconds = samples.len() as f32 / 2.0 / rate as f32;
        assert!((3.0..4.0).contains(&seconds), "{seconds}");
    }
}
