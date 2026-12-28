//! The numbers behind the running streams, for the panel's expert view.
//!
//! They change all the time, so they are kept apart from the snapshot. What
//! cannot be measured is called an estimate here, and in the panel as well:
//! no speaker says how full its buffer is.

use std::net::IpAddr;
use std::time::Duration;

use serde::Serialize;

use crate::format::{Encoding, Format};

/// One stream that is running right now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Live {
    /// The output's name for `pactl`, which tells whose stream this is.
    pub sink: String,
    /// How long it has been running. A smaller number than before means that
    /// it is another stream, whose counters start again.
    pub running_ms: u64,
    /// What is sent, e.g. "WAV PCM 48 kHz".
    pub encoding: String,
    pub sample_rate: u32,
    /// What the encoding takes by its nature, without what goes around it.
    pub nominal_kbps: u64,
    /// Sound is recorded in blocks of this length.
    pub block_ms: u64,
    /// Sound this PC has dropped, or not delivered yet.
    pub missing_ms: u64,
    #[serde(flatten)]
    pub way: Way,
}

/// How the sound gets to the speaker.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "way", rename_all = "kebab-case")]
pub enum Way {
    /// The speaker fetches it from us.
    Sonos(Fetched),
    /// We send it to Music Assistant.
    MusicAssistant(Sent),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Fetched {
    #[serde(flatten)]
    pub traffic: Traffic,
    /// How much of the speaker's start-up buffer is to be skipped, and why
    /// that much.
    pub trim_ms: u64,
    pub trim_source: String,
    /// WAV did not get through, so this is AAC for now.
    pub fallback: bool,
    /// Estimates: how far the speaker is behind the PC now, and how much
    /// sound it still has when nothing more arrives.
    pub delay_ms: u64,
    pub reserve_ms: u64,
}

/// What a speaker has fetched of one stream, over all its connections.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Traffic {
    /// The two ends of the present connection, or of the last one.
    pub speaker: Option<IpAddr>,
    pub local: Option<IpAddr>,
    /// How many there are right now, and have been.
    pub open: usize,
    pub connections: u64,
    pub connected_ms: u64,
    pub sent_bytes: u64,
    /// Sound waiting in this PC because the network did not take it yet: now,
    /// and the most there has been.
    pub waiting_ms: u64,
    pub waiting_most_ms: u64,
    /// How often that was too much.
    pub stalls: u64,
    pub skipped_ms: u64,
}

/// What went to Music Assistant since the output started to play.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sent {
    pub state: String,
    pub server: Option<IpAddr>,
    pub local: Option<IpAddr>,
    pub sent_bytes: u64,
    pub waiting_ms: u64,
    pub waiting_most_ms: u64,
    /// Sound thrown away because the network was stuck or the clocks were
    /// not compared yet.
    pub dropped_ms: u64,
    /// For how long the network has not taken anything.
    pub blocked_ms: u64,
    /// The best of the last run of clock exchanges, there and back.
    pub round_trip_us: Option<u64>,
    /// How often Music Assistant has asked for the sound.
    pub starts: u64,
    /// How far the player is behind: by its rules, not measured.
    pub delay_ms: u64,
}

pub fn ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

/// What a speaker's delay consists of besides its buffer. A Sonos One, 525 ms
/// behind with WAV, ran dry once about 400 ms of that were skipped.
fn besides_the_buffer(format: Format) -> Duration {
    match format {
        Format::Wav => Duration::from_millis(125),
        Format::Aac | Format::Mp3 => Duration::from_millis(300),
    }
}

impl Fetched {
    /// Works out the estimates. `untrimmed` is the speaker's delay with
    /// nothing skipped, and `lost` the sound that never got to it. Both a cut
    /// and a loss come out of its buffer for good; what waits in this PC only
    /// until it arrives.
    pub fn estimate(&mut self, encoding: &Encoding, untrimmed: Duration, lost: Duration) {
        let delay = untrimmed.saturating_sub(Duration::from_millis(self.traffic.skipped_ms) + lost);
        let waiting = Duration::from_millis(self.traffic.waiting_ms);
        self.delay_ms = ms(delay);
        self.reserve_ms = ms(delay.saturating_sub(besides_the_buffer(encoding.format) + waiting));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserve_is_what_nobody_has_taken_from_the_buffer() {
        let wav = Encoding::of(Format::Wav);
        let after = |skipped_ms, waiting_ms, lost| {
            let mut fetched = Fetched { traffic: Traffic { skipped_ms, waiting_ms, ..Traffic::default() }, ..Fetched::default() };
            fetched.estimate(&wav, Duration::from_millis(525), Duration::from_millis(lost));
            (fetched.delay_ms, fetched.reserve_ms)
        };
        assert_eq!(after(0, 0, 0), (525, 400));
        assert_eq!(after(300, 0, 0), (225, 100));
        assert_eq!(after(300, 60, 0), (225, 40), "late sound is still on its way");
        assert_eq!(after(300, 0, 50), (175, 50), "lost sound is not");
        assert_eq!(after(300, 900, 0), (225, 0));
    }

    #[test]
    fn the_way_is_told_next_to_the_numbers() {
        let live = Live {
            sink: "klinke-bad".into(),
            running_ms: 1000,
            encoding: "WAV PCM 48 kHz".into(),
            sample_rate: 48_000,
            nominal_kbps: 1536,
            block_ms: 5,
            missing_ms: 0,
            way: Way::Sonos(Fetched::default()),
        };
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!((json["way"].as_str(), json["stalls"].as_u64()), (Some("sonos"), Some(0)));
    }
}
