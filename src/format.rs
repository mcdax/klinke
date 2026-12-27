//! Output formats Sonos accepts from a plain HTTP stream.

use std::time::Duration;

use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::audio::framing::adts_frames;

pub const CHANNELS: u16 = 2;
/// Bytes per stereo sample frame of 16-bit PCM.
pub const PCM_FRAME_BYTES: usize = CHANNELS as usize * 2;
/// Sample rates every Sonos plays in all three formats.
pub const SAMPLE_RATES: [u32; 2] = [44_100, 48_000];
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
/// Samples per channel in one AAC-LC frame.
const AAC_FRAME_SAMPLES: usize = 1024;

pub const MP3_BITRATES: [u32; 8] = [96, 112, 128, 160, 192, 224, 256, 320];
pub const AAC_BITRATE_RANGE: std::ops::RangeInclusive<u32> = 64..=320;
pub const DEFAULT_AAC_BITRATE: u32 = 256;
pub const DEFAULT_MP3_BITRATE: u32 = 320;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// AAC-LC in ADTS frames. Sonos plays it as internet radio; the most forgiving choice.
    Aac,
    /// MP3, also played as internet radio.
    Mp3,
    /// Lossless 16-bit PCM in a streaming WAV container (about 1.5 Mbit/s, less Sonos buffering).
    #[default]
    Wav,
}

impl Format {
    /// The name used on the command line and in the configuration.
    pub fn key(self) -> &'static str {
        match self {
            Format::Aac => "aac",
            Format::Mp3 => "mp3",
            Format::Wav => "wav",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Format::Aac => "audio/aac",
            Format::Mp3 => "audio/mpeg",
            Format::Wav => "audio/wav",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Aac => ".aac",
            Format::Mp3 => ".mp3",
            Format::Wav => ".wav",
        }
    }

    pub fn is_pcm(self) -> bool {
        matches!(self, Format::Wav)
    }

    /// `x-rincon-mp3radio://` makes Sonos treat the URL as a radio stream and
    /// skip the file-format probing that fails on a live compressed stream.
    /// Sonos rejects that scheme for WAV (UPnP error 714), so PCM goes out as a
    /// plain `http://` URL and the speaker goes by the Content-Type instead.
    pub fn uses_radio_scheme(self) -> bool {
        !self.is_pcm()
    }

    /// Validates a requested bitrate in kbps, filling in the default.
    pub fn resolve_bitrate(self, requested: Option<u32>) -> Result<Option<u32>> {
        match (self, requested) {
            (Format::Wav, None) => Ok(None),
            (Format::Wav, Some(_)) => bail!("--bitrate does not apply to wav, which is uncompressed"),
            (Format::Aac, None) => Ok(Some(DEFAULT_AAC_BITRATE)),
            (Format::Aac, Some(kbps)) if AAC_BITRATE_RANGE.contains(&kbps) => Ok(Some(kbps)),
            (Format::Aac, Some(kbps)) => bail!("AAC bitrate must be between 64 and 320 kbps, got {kbps}"),
            (Format::Mp3, None) => Ok(Some(DEFAULT_MP3_BITRATE)),
            (Format::Mp3, Some(kbps)) if MP3_BITRATES.contains(&kbps) => Ok(Some(kbps)),
            (Format::Mp3, Some(kbps)) => {
                bail!("MP3 bitrate must be one of {MP3_BITRATES:?} kbps, got {kbps}")
            }
        }
    }

    /// How much of the Sonos start-up buffer to skip once playback runs (see
    /// `audio::trim`).
    ///
    /// Measured acoustically on a Sonos One stereo pair: WAV starts with 525 ms
    /// of delay and drops out once more than about 400 ms is skipped. AAC
    /// starts at 7.1 s and was stable with 6.7 s skipped.
    ///
    /// Other models buffer less WAV: a Beam and a Play:1 stop by themselves
    /// from 150-170 ms on, and a buffer that low is likely to drop out before
    /// that. So WAV is not trimmed until the room has been measured, which
    /// the service does by itself after the first use (see `calibrate`).
    pub fn default_trim(self) -> Duration {
        match self {
            Format::Wav => Duration::ZERO,
            Format::Aac => Duration::from_millis(6500),
            Format::Mp3 => Duration::ZERO,
        }
    }

    /// Extra buffer the "balanced" delay mode leaves in the speaker, on top
    /// of what the trim already keeps, for networks with the odd hiccup.
    pub fn balanced_margin(self) -> Duration {
        match self {
            Format::Wav => Duration::from_millis(100),
            Format::Aac => Duration::from_millis(300),
            Format::Mp3 => Duration::ZERO,
        }
    }

    /// How much less to trim after a speaker ran dry with the trim.
    pub fn trim_step(self) -> Duration {
        match self {
            Format::Wav => Duration::from_millis(50),
            Format::Aac => Duration::from_millis(250),
            Format::Mp3 => Duration::ZERO,
        }
    }

    /// The delay a listener gets when nothing is trimmed, for estimates
    /// shown to the user as long as the room has not been measured (it was a
    /// Sonos One pair).
    pub fn untrimmed_delay(self) -> Duration {
        match self {
            Format::Wav => Duration::from_millis(525),
            Format::Aac | Format::Mp3 => Duration::from_millis(7100),
        }
    }

    pub fn supports_trim(self) -> bool {
        !matches!(self, Format::Mp3)
    }
}

/// Everything that describes the encoded stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoding {
    pub format: Format,
    /// kbps; `None` for WAV.
    pub bitrate: Option<u32>,
    pub sample_rate: u32,
}

impl Encoding {
    /// How many bytes one second of the stream takes, roughly for the
    /// compressed formats.
    pub fn bytes_per_second(&self) -> u64 {
        match (self.format, self.bitrate) {
            (Format::Wav, _) => u64::from(self.sample_rate) * PCM_FRAME_BYTES as u64,
            (_, Some(kbps)) => u64::from(kbps) * 1000 / 8,
            (_, None) => 32_000,
        }
    }

    /// How long the sound in a chunk of the stream lasts, as the framer
    /// publishes them; `None` for MP3, whose chunks are not whole frames.
    pub fn playing_time(&self, chunk: &[u8]) -> Option<Duration> {
        let frames = match self.format {
            Format::Wav => chunk.len() / PCM_FRAME_BYTES,
            Format::Aac => adts_frames(chunk).0.len() * AAC_FRAME_SAMPLES,
            Format::Mp3 => return None,
        };
        Some(Duration::from_nanos(frames as u64 * 1_000_000_000 / u64::from(self.sample_rate)))
    }

    pub fn describe(&self) -> String {
        let khz = if self.sample_rate.is_multiple_of(1000) {
            format!("{} kHz", self.sample_rate / 1000)
        } else {
            format!("{:.1} kHz", f64::from(self.sample_rate) / 1000.0)
        };
        match (self.format, self.bitrate) {
            (Format::Wav, _) => format!("WAV PCM {khz}"),
            (Format::Aac, Some(kbps)) => format!("AAC {kbps} kbps"),
            (Format::Mp3, Some(kbps)) => format!("MP3 {kbps} kbps"),
            (Format::Aac, None) => "AAC".to_string(),
            (Format::Mp3, None) => "MP3".to_string(),
        }
    }

    /// Sample frames in `duration`.
    pub fn frames(&self, duration: Duration) -> u64 {
        (duration.as_micros() * u128::from(self.sample_rate) / 1_000_000) as u64
    }

    /// ffmpeg output options that turn stereo input into this format on stdout.
    pub fn ffmpeg_output_args(&self) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-ac".into(),
            CHANNELS.to_string(),
            "-ar".into(),
            self.sample_rate.to_string(),
        ];
        let bitrate = |default: u32| format!("{}k", self.bitrate.unwrap_or(default));
        match self.format {
            Format::Aac => {
                args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), bitrate(DEFAULT_AAC_BITRATE)]);
                args.extend(["-f".into(), "adts".into()]);
            }
            Format::Mp3 => {
                args.extend(["-c:a".into(), "libmp3lame".into(), "-b:a".into(), bitrate(DEFAULT_MP3_BITRATE)]);
                // No ID3 tag or Xing header: they only make sense at the start of
                // a file, and listeners join this stream at arbitrary points.
                args.extend(["-id3v2_version", "0", "-write_xing", "0", "-f", "mp3"].map(String::from));
            }
            Format::Wav => {
                // Raw samples; the server puts a WAV header in front of every connection.
                args.extend(["-c:a", "pcm_s16le", "-f", "s16le"].map(String::from));
            }
        }
        args.extend(["-flush_packets", "1", "pipe:1"].map(String::from));
        args
    }
}

#[cfg(test)]
impl Encoding {
    /// Checks the bitrate and sample rate, filling in the format's default
    /// bitrate. Outside tests an encoding comes from the checked settings.
    pub fn new(format: Format, bitrate: Option<u32>, sample_rate: u32) -> Result<Self> {
        if !SAMPLE_RATES.contains(&sample_rate) {
            bail!("the sample rate must be 44100 or 48000, not {sample_rate}");
        }
        Ok(Encoding {
            format,
            bitrate: format.resolve_bitrate(bitrate)?,
            sample_rate,
        })
    }

    /// The format at 48 kHz with its default bitrate.
    pub fn of(format: Format) -> Self {
        Encoding::new(format, None, DEFAULT_SAMPLE_RATE).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_know_how_long_they_play() {
        let wav = Encoding::new(Format::Wav, None, 48_000).unwrap();
        assert_eq!(wav.playing_time(&[0; 960]), Some(Duration::from_millis(5)));
        // Two ADTS frames of 16 bytes each.
        let frame = [0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let aac = Encoding::new(Format::Aac, None, 48_000).unwrap();
        assert_eq!(aac.playing_time(&[frame, frame].concat()), Some(Duration::from_nanos(42_666_666)));
        assert_eq!(Encoding::new(Format::Mp3, None, 48_000).unwrap().playing_time(&[0; 100]), None);
    }

    #[test]
    fn bytes_per_second() {
        assert_eq!(Encoding::of(Format::Wav).bytes_per_second(), 192_000);
        assert_eq!(Encoding::new(Format::Wav, None, 44_100).unwrap().bytes_per_second(), 176_400);
        assert_eq!(Encoding::of(Format::Aac).bytes_per_second(), 32_000);
    }

    #[test]
    fn content_types_match_what_sonos_decodes() {
        assert_eq!(Format::Aac.content_type(), "audio/aac");
        assert_eq!(Format::Mp3.content_type(), "audio/mpeg");
        assert_eq!(Format::Wav.content_type(), "audio/wav");
    }

    #[test]
    fn only_compressed_formats_use_the_radio_scheme() {
        assert!(Format::Aac.uses_radio_scheme());
        assert!(Format::Mp3.uses_radio_scheme());
        assert!(!Format::Wav.uses_radio_scheme());
    }

    #[test]
    fn bitrate_defaults_and_limits() {
        assert_eq!(Format::Aac.resolve_bitrate(None).unwrap(), Some(256));
        assert_eq!(Format::Aac.resolve_bitrate(Some(128)).unwrap(), Some(128));
        assert!(Format::Aac.resolve_bitrate(Some(512)).is_err());
        assert_eq!(Format::Mp3.resolve_bitrate(None).unwrap(), Some(320));
        assert!(Format::Mp3.resolve_bitrate(Some(250)).is_err());
        assert_eq!(Format::Wav.resolve_bitrate(None).unwrap(), None);
        assert!(Format::Wav.resolve_bitrate(Some(256)).is_err());
    }

    #[test]
    fn encodings_check_the_sample_rate() {
        assert!(Encoding::new(Format::Wav, None, 44_100).is_ok());
        assert!(Encoding::new(Format::Wav, None, 96_000).is_err());
        assert_eq!(Encoding::of(Format::Wav).describe(), "WAV PCM 48 kHz");
        assert_eq!(Encoding::new(Format::Wav, None, 44_100).unwrap().describe(), "WAV PCM 44.1 kHz");
        assert_eq!(Encoding::of(Format::Aac).describe(), "AAC 256 kbps");
        assert_eq!(Encoding::of(Format::Wav).frames(Duration::from_millis(300)), 14_400);
    }

    #[test]
    fn ffmpeg_args_select_the_right_muxer() {
        let aac = Encoding::new(Format::Aac, Some(192), 48_000).unwrap().ffmpeg_output_args().join(" ");
        assert!(aac.contains("-c:a aac -b:a 192k -f adts"), "{aac}");
        assert!(aac.ends_with("pipe:1"));

        let mp3 = Encoding::of(Format::Mp3).ffmpeg_output_args().join(" ");
        assert!(mp3.contains("-c:a libmp3lame -b:a 320k"), "{mp3}");
        assert!(mp3.contains("-write_xing 0"));

        let wav = Encoding::new(Format::Wav, None, 44_100).unwrap().ffmpeg_output_args().join(" ");
        assert!(wav.contains("-c:a pcm_s16le -f s16le"), "{wav}");
        assert!(wav.contains("-ac 2 -ar 44100"));
    }
}
