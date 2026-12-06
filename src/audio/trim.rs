//! Skips most of the Sonos start-up buffer once playback is running.
//!
//! A Sonos fills a buffer before it starts playing an HTTP stream: about
//! 0.4 s for WAV, and about 7 s for AAC, which it treats as internet radio.
//! After that it plays whatever arrives and never builds the buffer up again,
//! because a live stream only arrives in real time. Leaving a piece of the
//! stream out once playback has started shrinks the buffer, and the delay with
//! it, for the rest of the connection.
//!
//! Measured on a Sonos One stereo pair with a microphone in the room:
//! - WAV: 525 ms with nothing skipped, 215 ms with 300 ms skipped, 166 ms with 350 ms skipped
//! - AAC: 7.1 s with nothing skipped, 0.39 s with 6.7 s skipped
//!
//! Skipping too much empties the buffer and the speaker drops out (WAV with
//! 400 ms skipped). The skip prefers silence. Only if nothing quiet comes
//! along within a few seconds does it cut into the audio, with short fades
//! for PCM so that the cut does not click.

use std::time::{Duration, Instant};

use super::framing::adts_frames;
use crate::format::{Encoding, Format, PCM_FRAME_BYTES};

const AAC_FRAME_SAMPLES: u64 = 1024;
/// Peak level below which PCM counts as silence (about -54 dBFS).
const QUIET_PCM_PEAK: i16 = 64;
/// ffmpeg's AAC encoder writes 13-byte frames for digital silence; frames
/// carrying music are hundreds of bytes at any bitrate Klinke offers.
const QUIET_AAC_FRAME_BYTES: usize = 32;
/// How long to wait for silence before cutting into the audio, by default.
pub const DEFAULT_SILENCE_WAIT: Duration = Duration::from_secs(3);

/// How one connection's start-up buffer is trimmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrimPlan {
    /// How much audio to skip.
    pub amount: Duration,
    /// How long to wait for silence before cutting into the audio.
    pub silence_wait: Duration,
}

impl TrimPlan {
    #[cfg(test)]
    pub const NONE: TrimPlan = TrimPlan {
        amount: Duration::ZERO,
        silence_wait: DEFAULT_SILENCE_WAIT,
    };

    pub fn new(amount: Duration, silence_wait: Duration) -> Self {
        TrimPlan { amount, silence_wait }
    }
}

/// Time after connecting by which the speaker has surely filled its buffer
/// and started playing. Skipping earlier would only make it wait longer.
pub fn settle_time(format: Format) -> Duration {
    match format {
        Format::Wav => Duration::from_millis(1500),
        Format::Aac | Format::Mp3 => Duration::from_secs(9),
    }
}

pub struct Trimmer {
    format: Format,
    sample_rate: u32,
    /// Sample frames still to skip.
    remaining: u64,
    skipped: u64,
    start: Instant,
    deadline: Instant,
    cutting: bool,
    /// Length of the 5 ms fades around a cut into PCM audio, in sample frames.
    fade_frames: u32,
    fade_out_left: u32,
    fade_in_left: u32,
}

impl Trimmer {
    pub fn new(encoding: Encoding, plan: TrimPlan, connected: Instant) -> Self {
        let remaining = if encoding.format.supports_trim() { encoding.frames(plan.amount) } else { 0 };
        let start = connected + settle_time(encoding.format);
        Trimmer {
            format: encoding.format,
            sample_rate: encoding.sample_rate,
            remaining,
            skipped: 0,
            start,
            deadline: start + plan.silence_wait,
            cutting: false,
            fade_frames: encoding.sample_rate / 200,
            fade_out_left: 0,
            fade_in_left: 0,
        }
    }

    pub fn is_done(&self) -> bool {
        self.remaining == 0 && self.fade_out_left == 0 && self.fade_in_left == 0
    }

    pub fn skipped(&self) -> Duration {
        Duration::from_micros(self.skipped * 1_000_000 / u64::from(self.sample_rate))
    }

    /// Appends the part of `chunk` that should be sent to `out`.
    pub fn process(&mut self, chunk: &[u8], now: Instant, out: &mut Vec<u8>) {
        if self.is_done() || now < self.start {
            out.extend_from_slice(chunk);
            return;
        }
        let deadline_passed = now >= self.deadline;
        match self.format {
            Format::Wav => self.process_pcm(chunk, deadline_passed, out),
            Format::Aac => self.process_aac(chunk, deadline_passed, out),
            Format::Mp3 => out.extend_from_slice(chunk),
        }
    }

    fn process_aac(&mut self, chunk: &[u8], deadline_passed: bool, out: &mut Vec<u8>) {
        let (frames, rest) = adts_frames(chunk);
        for frame in frames {
            if self.remaining > 0 && (deadline_passed || frame.len() <= QUIET_AAC_FRAME_BYTES) {
                self.remaining = self.remaining.saturating_sub(AAC_FRAME_SAMPLES);
                self.skipped += AAC_FRAME_SAMPLES;
            } else {
                out.extend_from_slice(frame);
            }
        }
        out.extend_from_slice(rest);
    }

    fn process_pcm(&mut self, chunk: &[u8], deadline_passed: bool, out: &mut Vec<u8>) {
        let (frames, tail) = chunk.as_chunks::<PCM_FRAME_BYTES>();
        if !self.cutting && self.remaining > 0 {
            if is_quiet_pcm(chunk) {
                // Nobody hears silence go missing.
                let n = (frames.len() as u64).min(self.remaining);
                self.remaining -= n;
                self.skipped += n;
                out.extend_from_slice(&chunk[n as usize * PCM_FRAME_BYTES..]);
                return;
            }
            if !deadline_passed {
                out.extend_from_slice(chunk);
                return;
            }
            self.cutting = true;
            self.fade_out_left = self.fade_frames;
        }
        for frame in frames {
            if self.fade_out_left > 0 {
                push_scaled(out, frame, self.fade_out_left as f32 / self.fade_frames as f32);
                self.fade_out_left -= 1;
            } else if self.remaining > 0 {
                self.remaining -= 1;
                self.skipped += 1;
                if self.remaining == 0 {
                    self.fade_in_left = self.fade_frames;
                }
            } else if self.fade_in_left > 0 {
                push_scaled(out, frame, 1.0 - self.fade_in_left as f32 / self.fade_frames as f32);
                self.fade_in_left -= 1;
            } else {
                out.extend_from_slice(frame);
            }
        }
        out.extend_from_slice(tail);
    }
}

/// Whether a chunk from the framer is silence: PCM below the threshold, or
/// only the tiny frames the AAC encoder writes for digital silence. MP3
/// frames have one size whatever they carry, so MP3 never counts as quiet.
pub fn is_quiet(format: Format, chunk: &[u8]) -> bool {
    match format {
        Format::Wav => is_quiet_pcm(chunk),
        Format::Aac => {
            let (frames, rest) = adts_frames(chunk);
            rest.is_empty() && frames.iter().all(|frame| frame.len() <= QUIET_AAC_FRAME_BYTES)
        }
        Format::Mp3 => false,
    }
}

fn samples(bytes: &[u8]) -> impl Iterator<Item = i16> + '_ {
    bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b))
}

fn is_quiet_pcm(chunk: &[u8]) -> bool {
    samples(chunk).all(|s| s.unsigned_abs() <= QUIET_PCM_PEAK.unsigned_abs())
}

fn push_scaled(out: &mut Vec<u8>, frame: &[u8], gain: f32) {
    for sample in samples(frame) {
        out.extend_from_slice(&((f32::from(sample) * gain) as i16).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 48; // sample frames per millisecond at 48 kHz
    const FADE_FRAMES: u32 = 240;

    fn trimmer(format: Format, ms: u64, connected: Instant) -> Trimmer {
        Trimmer::new(Encoding::of(format), TrimPlan::new(Duration::from_millis(ms), DEFAULT_SILENCE_WAIT), connected)
    }

    fn pcm(frames: u64, value: i16) -> Vec<u8> {
        (0..frames * 2).flat_map(|_| value.to_le_bytes()).collect()
    }

    /// Feeds `input` in 5 ms chunks at `now` and returns what came out.
    fn run(trimmer: &mut Trimmer, input: &[u8], chunk: usize, now: Instant) -> Vec<u8> {
        let mut out = Vec::new();
        for piece in input.chunks(chunk) {
            trimmer.process(piece, now, &mut out);
        }
        out
    }

    #[test]
    fn nothing_is_skipped_before_the_speaker_plays() {
        let t0 = Instant::now();
        let mut trimmer = trimmer(Format::Wav, 300, t0);
        let input = pcm(100 * MS, 0);
        assert_eq!(run(&mut trimmer, &input, 960, t0 + Duration::from_secs(1)), input);
        assert!(!trimmer.is_done());
    }

    #[test]
    fn silence_is_skipped_first() {
        let t0 = Instant::now();
        let mut trimmer = trimmer(Format::Wav, 300, t0);
        let now = t0 + Duration::from_secs(2);
        let out = run(&mut trimmer, &pcm(500 * MS, 3), 960, now);
        assert_eq!(out.len(), (200 * MS) as usize * PCM_FRAME_BYTES);
        assert!(trimmer.is_done());
        assert_eq!(trimmer.skipped(), Duration::from_millis(300));
    }

    #[test]
    fn audio_is_kept_while_waiting_for_silence() {
        let t0 = Instant::now();
        let mut trimmer = trimmer(Format::Wav, 300, t0);
        let loud = pcm(100 * MS, 10_000);
        assert_eq!(run(&mut trimmer, &loud, 960, t0 + Duration::from_secs(2)), loud);
        assert_eq!(trimmer.skipped(), Duration::ZERO);
    }

    #[test]
    fn audio_is_cut_with_fades_after_the_grace_period() {
        let t0 = Instant::now();
        let mut trimmer = trimmer(Format::Wav, 300, t0);
        let input = pcm(1000 * MS, 10_000);
        let out = run(&mut trimmer, &input, 960, t0 + Duration::from_secs(5));
        assert!(trimmer.is_done());
        assert_eq!(out.len(), input.len() - (300 * MS) as usize * PCM_FRAME_BYTES);

        let left: Vec<i16> = samples(&out).step_by(2).collect();
        let fade = FADE_FRAMES as usize;
        assert_eq!(left[0], 10_000, "the fade-out starts at full level");
        assert!(left[fade - 1] < 100, "and ends near silence: {}", left[fade - 1]);
        assert!(left[fade] < 100, "the fade-in starts near silence: {}", left[fade]);
        assert!(left[2 * fade - 1] > 9_000, "and ends near full level");
        assert!(left[2 * fade..].iter().all(|&s| s == 10_000));
    }

    fn adts(payload_len: usize) -> Vec<u8> {
        let total = 7 + payload_len;
        let mut frame = vec![
            0xFF,
            0xF1,
            0x50,
            0x80 | ((total >> 11) & 0x03) as u8,
            ((total >> 3) & 0xFF) as u8,
            (((total & 0x07) << 5) | 0x1F) as u8,
            0xFC,
        ];
        frame.resize(total, 0x11);
        frame
    }

    #[test]
    fn aac_skips_quiet_frames_then_cuts_at_the_deadline() {
        let t0 = Instant::now();
        let mut trimmer = trimmer(Format::Aac, 100, t0); // 4.7 frames
        let quiet = adts(6);
        let loud = adts(600);
        let playing = t0 + Duration::from_secs(10);

        let mut out = Vec::new();
        let chunk: Vec<u8> = [loud.clone(), quiet.clone(), quiet.clone(), loud.clone()].concat();
        trimmer.process(&chunk, playing, &mut out);
        assert_eq!(out, [loud.clone(), loud.clone()].concat(), "only the quiet frames go");

        // 2 quiet frames covered 2048 of 4800 samples; whole frames go, so 3 more.
        let mut out = Vec::new();
        let chunk: Vec<u8> = [loud.clone(), loud.clone(), loud.clone(), loud.clone()].concat();
        trimmer.process(&chunk, t0 + Duration::from_secs(13), &mut out);
        assert_eq!(out, loud, "after the deadline loud frames go too");
        assert!(trimmer.is_done());
        assert_eq!(trimmer.skipped(), Duration::from_micros(5 * 1024 * 1_000_000 / 48_000));
    }

    #[test]
    fn the_wait_for_silence_and_the_sample_rate_are_configurable() {
        let t0 = Instant::now();
        let encoding = Encoding::new(Format::Wav, None, 44_100).unwrap();
        let plan = TrimPlan::new(Duration::from_millis(100), Duration::ZERO);
        let mut trimmer = Trimmer::new(encoding, plan, t0);
        // With no wait, loud audio is cut as soon as the speaker plays.
        let input = pcm(44_100, 10_000);
        let out = run(&mut trimmer, &input, 882, t0 + Duration::from_secs(2));
        assert!(trimmer.is_done());
        assert_eq!(out.len(), input.len() - 4410 * PCM_FRAME_BYTES, "100 ms at 44.1 kHz is 4410 frames");
        assert_eq!(trimmer.skipped(), Duration::from_millis(100));
    }

    #[test]
    fn silence_is_told_from_sound_in_what_the_encoder_writes() {
        assert!(is_quiet(Format::Wav, &pcm(240, 0)));
        assert!(is_quiet(Format::Wav, &pcm(240, 60)), "below -54 dBFS");
        assert!(!is_quiet(Format::Wav, &pcm(240, 500)));
        let (quiet, loud) = (adts(6), adts(600));
        assert!(is_quiet(Format::Aac, &[quiet.clone(), quiet.clone()].concat()));
        assert!(!is_quiet(Format::Aac, &[quiet.clone(), loud].concat()));
        assert!(!is_quiet(Format::Aac, &[quiet, vec![1, 2, 3]].concat()), "what does not parse is not silence");
        assert!(!is_quiet(Format::Mp3, &[0u8; 64]), "MP3 frames do not show it");
    }

    #[test]
    fn mp3_and_zero_amounts_are_left_alone() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(60);
        let data = vec![1u8, 2, 3, 4];

        let mut mp3 = trimmer(Format::Mp3, 500, t0);
        assert!(mp3.is_done());
        assert_eq!(run(&mut mp3, &data, 2, later), data);

        let mut off = trimmer(Format::Wav, 0, t0);
        assert!(off.is_done());
        assert_eq!(run(&mut off, &data, 4, later), data);
    }
}
