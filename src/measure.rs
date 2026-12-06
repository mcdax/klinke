//! Acoustic delay measurement: beeps go into an output, a microphone listens
//! to the speaker, and the time between the two is the delay.
//!
//! The output's monitor and the microphone are recorded as the two channels
//! of one `pw-record` stream, linked by hand with `pw-link`, so both share one
//! PipeWire clock and line up sample for sample.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::debug;

/// The rate the beeps are rendered and recorded at. PipeWire converts to and
/// from whatever rate the stream itself uses.
const SAMPLE_RATE: u32 = 48_000;
const BEEP_HZ: f32 = 2000.0;
const BEEP_MS: f32 = 40.0;
const FADE_MS: f32 = 5.0;
const LEVEL: f32 = 0.35;
/// Envelope resolution.
const FRAME: usize = SAMPLE_RATE as usize / 1000;
const RECORDER_NODE: &str = "klinke-calibration";

/// Beep start times in seconds. The gaps are deliberately irregular, so a
/// beep cannot be matched to the wrong one even when the delay is longer
/// than a gap.
pub const SCHEDULE: [f32; 8] = [0.5, 1.8, 3.4, 4.5, 6.3, 7.4, 9.1, 10.9];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measurement {
    pub delay: Duration,
    pub matched: usize,
    pub expected: usize,
    /// Difference between the shortest and the longest beep delay.
    pub spread: Duration,
    /// Microphone peak over its noise floor.
    pub snr_db: f32,
}

impl Measurement {
    /// Every beep arrived, all with the same delay: no dropouts, no rebuffering.
    pub fn is_clean(&self) -> bool {
        self.matched == self.expected && self.spread <= Duration::from_millis(20)
    }
}

/// The beep sequence as interleaved 16-bit stereo.
pub fn render_beeps() -> Vec<i16> {
    let rate = SAMPLE_RATE as f32;
    let length = ((SCHEDULE[SCHEDULE.len() - 1] + 0.5) * rate) as usize;
    let mut samples = vec![0i16; length * 2];
    let beep = (BEEP_MS / 1000.0 * rate) as usize;
    let fade = FADE_MS / 1000.0 * rate;
    for start in SCHEDULE {
        let first = (start * rate) as usize;
        for i in 0..beep {
            let gain = (i as f32 / fade).min((beep - i) as f32 / fade).min(1.0);
            let value = (2.0 * std::f32::consts::PI * BEEP_HZ * i as f32 / rate).sin() * LEVEL * gain;
            let sample = (value * f32::from(i16::MAX)) as i16;
            samples[(first + i) * 2] = sample;
            samples[(first + i) * 2 + 1] = sample;
        }
    }
    samples
}

/// Plays interleaved stereo into an output and waits until it has finished,
/// or until `stop` is set.
pub fn play(sink: &str, samples: &[i16], stop: &AtomicBool) -> Result<()> {
    let mut child = Command::new("pw-play")
        .args(["--raw", "--target", sink, "--format", "s16", "--channels", "2", "--rate"])
        .arg(SAMPLE_RATE.to_string())
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .context("could not run pw-play (part of PipeWire)")?;
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut stdin = child.stdin.take().context("pw-play has no stdin")?;
    // pw-play takes the samples as fast as it plays them. A tenth of a
    // second at a time, so that an interruption does not have to wait for
    // the whole sequence.
    for piece in bytes.chunks(SAMPLE_RATE as usize * 4 / 10) {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("interrupted");
        }
        stdin.write_all(piece)?;
    }
    drop(stdin);
    child.wait()?;
    Ok(())
}

/// Records the monitor of `sink` (left) and the microphone `mic_port` (right).
pub struct Recording {
    child: Child,
    reader: Option<JoinHandle<Vec<u8>>>,
}

impl Recording {
    pub fn start(sink: &str, mic_port: &str) -> Result<Self> {
        let mut child = Command::new("pw-record")
            .args(["--raw", "--target", "0", "--format", "s16", "--channels", "2", "--latency", "256", "--rate"])
            .arg(SAMPLE_RATE.to_string())
            .args(["-P", &format!("{{ node.name = {RECORDER_NODE} }}"), "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .context("could not run pw-record (part of PipeWire)")?;
        let mut stdout = child.stdout.take().context("pw-record has no stdout")?;
        let reader = thread::spawn(move || {
            let mut data = Vec::new();
            let _ = stdout.read_to_end(&mut data);
            data
        });
        let recording = Recording { child, reader: Some(reader) };

        let input = |channel: &str| format!("{RECORDER_NODE}:input_{channel}");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ports("-i")?.contains(&input("FR")) {
            if Instant::now() > deadline {
                bail!("the recorder did not appear in PipeWire");
            }
            thread::sleep(Duration::from_millis(50));
        }
        link(&format!("{sink}:monitor_FL"), &input("FL"))?;
        link(mic_port, &input("FR"))?;
        Ok(recording)
    }

    /// Stops recording and returns the interleaved samples.
    pub fn finish(mut self) -> Vec<i16> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let bytes = self.reader.take().and_then(|reader| reader.join().ok()).unwrap_or_default();
        bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect()
    }
}

impl Drop for Recording {
    /// Also ends a recording that was abandoned, for example on Ctrl+C.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ports(direction: &str) -> Result<Vec<String>> {
    let output = Command::new("pw-link").arg(direction).output().context("could not run pw-link (part of PipeWire)")?;
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(|l| l.trim().to_string()).collect())
}

fn link(output: &str, input: &str) -> Result<()> {
    let status = Command::new("pw-link").args([output, input]).status()?;
    if !status.success() {
        bail!("could not connect {output} to {input}");
    }
    Ok(())
}

/// The first capture port of a PipeWire source node, e.g.
/// `alsa_input.usb-…mono-fallback:capture_MONO`.
pub fn capture_port(node: &str) -> Result<String> {
    let prefix = format!("{node}:capture_");
    ports("-o")?
        .into_iter()
        .find(|p| p.starts_with(&prefix))
        .with_context(|| format!("{node} has no capture port"))
}

/// Finds the delay between the beeps in the left channel (what was sent) and
/// in the right channel (what the microphone heard).
pub fn analyze(interleaved: &[i16], max_delay: Duration) -> Option<Measurement> {
    let reference: Vec<f32> = interleaved.iter().step_by(2).map(|&s| f32::from(s)).collect();
    let mic: Vec<f32> = interleaved.iter().skip(1).step_by(2).map(|&s| f32::from(s)).collect();
    let reference = envelope(&reference);
    let mic = envelope(&mic);

    let ref_peak = reference.iter().copied().fold(0.0, f32::max);
    if ref_peak <= 0.0 {
        return None;
    }
    let sent = onsets(&reference, ref_peak * 0.3);

    let mut sorted = mic.clone();
    sorted.sort_by(f32::total_cmp);
    let noise = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0).max(1.0);
    let mic_peak = sorted.last().copied().unwrap_or(0.0);
    // Beeps arrive at different levels (two speakers in a room interfere),
    // so the threshold sits well below the loudest one.
    let heard = onsets(&mic, (noise * 8.0).max(mic_peak * 0.06));

    let max_ms = max_delay.as_millis() as i64;
    let deltas: Vec<i64> = sent
        .iter()
        .flat_map(|&s| heard.iter().map(move |&h| h as i64 - s as i64))
        .filter(|&d| d > 0 && d < max_ms)
        .collect();
    let mode = *deltas.iter().max_by_key(|&&d| deltas.iter().filter(|&&x| (x - d).abs() <= 10).count())?;

    // With the delay known from the clear beeps, check every beep where it
    // should be. A beep counts as heard if it stands out from the noise at
    // all, however quiet it is next to the others (a person moving in the
    // room changes how the two speakers of a pair interfere). Its onset is
    // taken relative to its own level. Only a beep that is really missing,
    // or late, means the speaker dropped out.
    let present = noise * 6.0;
    let mut matched: Vec<i64> = sent
        .iter()
        .filter_map(|&s| {
            let from = usize::try_from(s as i64 + mode - 30).ok()?;
            let window = mic.get(from..(from + 80).min(mic.len()))?;
            let level = window.iter().copied().fold(0.0, f32::max);
            if level < present {
                return None;
            }
            let onset = window.iter().position(|&v| v >= (level * 0.3).max(present))?;
            Some((from + onset) as i64 - s as i64)
        })
        .collect();
    matched.sort_unstable();
    let median = *matched.get(matched.len() / 2)?;
    Some(Measurement {
        delay: Duration::from_millis(median as u64),
        matched: matched.len(),
        expected: sent.len(),
        spread: Duration::from_millis((matched[matched.len() - 1] - matched[0]) as u64),
        snr_db: 20.0 * (mic_peak / noise).log10(),
    })
}

/// 1 ms peak envelope of the signal band-passed around the beep frequency.
fn envelope(signal: &[f32]) -> Vec<f32> {
    let filtered = bandpass(&bandpass(signal));
    filtered
        .chunks(FRAME)
        .map(|frame| frame.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        .collect()
}

/// RBJ band-pass (constant 0 dB peak) at the beep frequency.
fn bandpass(signal: &[f32]) -> Vec<f32> {
    let w0 = 2.0 * std::f32::consts::PI * BEEP_HZ / SAMPLE_RATE as f32;
    let alpha = w0.sin() / (2.0 * 8.0);
    let a0 = 1.0 + alpha;
    let (b0, b2) = (alpha / a0, -alpha / a0);
    let (a1, a2) = (-2.0 * w0.cos() / a0, (1.0 - alpha) / a0);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    signal
        .iter()
        .map(|&x| {
            let y = b0 * x + b2 * x2 - a1 * y1 - a2 * y2;
            x2 = x1;
            x1 = x;
            y2 = y1;
            y1 = y;
            y
        })
        .collect()
}

/// Frame indexes (= milliseconds) where the envelope rises above `threshold`
/// after at least 150 ms below it.
fn onsets(envelope: &[f32], threshold: f32) -> Vec<usize> {
    let mut found = Vec::new();
    let mut quiet = usize::MAX / 2;
    for (i, &level) in envelope.iter().enumerate() {
        if level >= threshold {
            if quiet >= 150 {
                found.push(i);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    debug!("{} onsets above {threshold:.0}", found.len());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The beeps on the left, a delayed, quieter, noisy copy on the right.
    fn recording(delay_ms: usize, drop_beep: Option<usize>) -> Vec<i16> {
        let beeps = render_beeps();
        let delay = delay_ms * SAMPLE_RATE as usize / 1000;
        let frames = beeps.len() / 2 + delay + SAMPLE_RATE as usize;
        let mut out = vec![0i16; frames * 2];
        let mut noise: u32 = 12345;
        for i in 0..frames {
            noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let hiss = ((noise >> 16) % 64) as i16 - 32;
            out[i * 2] = beeps.get(i * 2).copied().unwrap_or(0);
            let source = i.checked_sub(delay).and_then(|j| beeps.get(j * 2)).copied().unwrap_or(0);
            let muted = drop_beep.is_some_and(|b| {
                let t = i.saturating_sub(delay) as f32 / SAMPLE_RATE as f32;
                (t - SCHEDULE[b]).abs() < 0.2
            });
            out[i * 2 + 1] = if muted { hiss } else { source / 4 + hiss };
        }
        out
    }

    #[test]
    fn beeps_follow_the_schedule() {
        let beeps = render_beeps();
        let left: Vec<f32> = beeps.iter().step_by(2).map(|&s| f32::from(s)).collect();
        let env = envelope(&left);
        let peak = env.iter().copied().fold(0.0, f32::max);
        let found = onsets(&env, peak * 0.3);
        let expected: Vec<usize> = SCHEDULE.iter().map(|t| (t * 1000.0) as usize).collect();
        assert_eq!(found.len(), expected.len());
        for (f, e) in found.iter().zip(&expected) {
            assert!(f.abs_diff(*e) <= 3, "{f} vs {e}");
        }
    }

    #[test]
    fn finds_the_delay() {
        let m = analyze(&recording(237, None), Duration::from_secs(2)).unwrap();
        assert!(m.delay.as_millis().abs_diff(237) <= 3, "{m:?}");
        assert_eq!(m.matched, SCHEDULE.len());
        assert!(m.is_clean(), "{m:?}");
        assert!(m.snr_db > 30.0, "{m:?}");
    }

    #[test]
    fn finds_delays_longer_than_the_gaps() {
        let m = analyze(&recording(6800, None), Duration::from_secs(10)).unwrap();
        assert!(m.delay.as_millis().abs_diff(6800) <= 3, "{m:?}");
        assert!(m.is_clean());
    }

    #[test]
    fn a_quiet_beep_still_counts() {
        let mut rec = recording(300, None);
        // Make the third beep a tenth as loud as the rest, but still well above the hiss.
        let delay = 300 * SAMPLE_RATE as usize / 1000;
        let start = (SCHEDULE[2] * SAMPLE_RATE as f32) as usize + delay;
        for i in start..start + SAMPLE_RATE as usize / 10 {
            rec[i * 2 + 1] /= 10;
        }
        let m = analyze(&rec, Duration::from_secs(2)).unwrap();
        assert_eq!(m.matched, SCHEDULE.len(), "{m:?}");
        assert!(m.is_clean(), "{m:?}");
    }

    #[test]
    fn a_missing_beep_is_not_clean() {
        let m = analyze(&recording(300, Some(4)), Duration::from_secs(2)).unwrap();
        assert_eq!(m.matched, SCHEDULE.len() - 1);
        assert!(!m.is_clean());
    }

    #[test]
    fn silence_gives_no_measurement() {
        assert_eq!(analyze(&vec![0i16; 96_000], Duration::from_secs(2)), None);
    }
}
