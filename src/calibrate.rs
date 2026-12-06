//! `klinke calibrate`: finds how much of a room's start-up buffer can be
//! skipped without dropouts, by playing beeps and listening with a microphone.
//!
//! It measures once without trimming, then trims more and more on a fresh
//! connection each time, until beeps go missing or arrive with a varying
//! delay. One more measurement halfway between the last clean and the first
//! failing trim narrows the limit down. What gets saved keeps a safety
//! distance from the first failure and never exceeds a trim that measured
//! clean. `stream` and `speakers` use it for the room from then on.
//!
//! The same search runs from the command line and, through the running
//! service, from the control panel.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::info;
use serde::{Deserialize, Serialize};

use crate::audio::encoder::Encoder;
use crate::audio::routing::{self, Microphone, OutputSink, SINK_NAME};
use crate::audio::trim::{DEFAULT_SILENCE_WAIT, TrimPlan, settle_time};
use crate::config::Config;
use crate::format::{Encoding, Format};
use crate::measure::{self, Measurement};
use crate::net;
use crate::server::{Broadcast, LISTENER_QUEUE, StreamServer};
use crate::sonos::topology::Room;
use crate::sonos::{Speaker, control};

/// Everything one calibration needs.
pub struct Job<'a> {
    pub room: &'a Room,
    pub encoding: Encoding,
    /// The capture block, as in normal streaming.
    pub block: Duration,
    pub mic: &'a Microphone,
    pub server: &'a StreamServer,
    /// The address of this PC that the speaker fetches the stream from.
    pub local: IpAddr,
}

/// One measurement at one trim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    pub trim_ms: u64,
    /// `None` if the microphone heard nothing.
    pub delay_ms: Option<u64>,
    pub matched: usize,
    pub expected: usize,
    pub spread_ms: u64,
    pub clean: bool,
}

impl Trial {
    fn new(trim: Duration, result: Option<&Measurement>) -> Self {
        Trial {
            trim_ms: trim.as_millis() as u64,
            delay_ms: result.map(|m| m.delay.as_millis() as u64),
            matched: result.map_or(0, |m| m.matched),
            expected: result.map_or(measure::SCHEDULE.len(), |m| m.expected),
            spread_ms: result.map_or(0, |m| m.spread.as_millis() as u64),
            clean: result.is_some_and(Measurement::is_clean),
        }
    }

    /// The line the command line prints for this measurement.
    pub fn describe(&self) -> String {
        match self.delay_ms {
            Some(delay) if self.clean => format!("  trim {:>5} ms: delay {delay:>5} ms   clean", self.trim_ms),
            Some(delay) => format!(
                "  trim {:>5} ms: delay {delay:>5} ms   {} of {} beeps, spread {} ms",
                self.trim_ms, self.matched, self.expected, self.spread_ms
            ),
            None => format!("  trim {:>5} ms: nothing heard", self.trim_ms),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// The delay with nothing trimmed.
    pub untrimmed_ms: u64,
    /// The largest trim that measured clean.
    pub clean_up_to_ms: u64,
    /// The trim to use from now on.
    pub saved_ms: u64,
    /// The delay to expect with that trim.
    pub delay_ms: u64,
}

/// A calibration as the control panel shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub room: String,
    pub format: String,
    pub microphone: String,
    pub running: bool,
    pub trials: Vec<Trial>,
    pub outcome: Option<Outcome>,
    /// Why it ended without a result, in English.
    pub error: Option<String>,
    /// The same as a code with its details, for the panel's own wording:
    /// see `Failure::code`.
    pub error_code: Option<String>,
    pub error_args: BTreeMap<String, String>,
}

/// The ways a measurement ends without a result that the user can do
/// something about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The microphone heard nothing.
    Silent,
    /// It heard some of the beeps, but not all, even with nothing trimmed.
    Faint { matched: usize, expected: usize, snr_db: i32 },
    /// The room is so close behind already that there is nothing to trim.
    NothingToTrim { room: String, delay_ms: u64 },
    /// Even the first, smallest trim made the speaker drop out.
    AlwaysDrops { room: String, first_ms: u64 },
}

impl Failure {
    pub fn code(&self) -> &'static str {
        match self {
            Failure::Silent => "silent",
            Failure::Faint { .. } => "faint",
            Failure::NothingToTrim { .. } => "nothing-to-trim",
            Failure::AlwaysDrops { .. } => "always-drops",
        }
    }

    /// The details the wording needs.
    pub fn args(&self) -> BTreeMap<String, String> {
        let pairs: Vec<(&str, String)> = match self {
            Failure::Silent => Vec::new(),
            Failure::Faint { matched, expected, snr_db } => {
                vec![("matched", matched.to_string()), ("expected", expected.to_string()), ("snr", snr_db.to_string())]
            }
            Failure::NothingToTrim { room, delay_ms } => vec![("room", room.clone()), ("delay", delay_ms.to_string())],
            Failure::AlwaysDrops { room, first_ms } => vec![("room", room.clone()), ("first", first_ms.to_string())],
        };
        pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Silent => write!(f, "the microphone did not hear the beeps. Put it near the speaker or turn the speaker up"),
            Failure::Faint { matched, expected, snr_db } => write!(
                f,
                "the microphone heard only {matched} of {expected} beeps ({snr_db} dB above the noise). Put it closer to the \
                 speaker or turn the speaker up, then try again"
            ),
            Failure::NothingToTrim { room, delay_ms } => {
                write!(f, "{room} is only {delay_ms} ms behind as it is; there is nothing left to trim")
            }
            Failure::AlwaysDrops { room, first_ms } => {
                write!(f, "even {first_ms} ms of trimming caused dropouts; keep the default or turn trimming off for {room}")
            }
        }
    }
}

impl std::error::Error for Failure {}

/// Search steps, and the distance kept from the first trim that failed.
struct Plan {
    first: Duration,
    step: Duration,
    safety: Duration,
}

fn plan(format: Format, untrimmed: Duration) -> Result<Plan> {
    let ms = Duration::from_millis;
    match format {
        Format::Wav => Ok(Plan { first: ms(200), step: ms(50), safety: ms(100) }),
        // AAC starts with about 7 s of buffer; begin 1.5 s short of the
        // measured delay so the search stays short.
        Format::Aac => Ok(Plan {
            first: untrimmed.saturating_sub(ms(1500)).max(ms(250)),
            step: ms(250),
            safety: ms(200),
        }),
        Format::Mp3 => bail!("mp3 is not trimmed, so there is nothing to calibrate; use wav or aac"),
    }
}

pub fn find_microphone(query: Option<&str>) -> Result<Microphone> {
    let mics = routing::list_microphones()?;
    let names = || mics.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join(", ");
    match query {
        Some(query) => {
            let q = query.to_lowercase();
            if let Some(exact) = mics.iter().find(|m| m.name == query) {
                return Ok(exact.clone());
            }
            let found: Vec<&Microphone> = mics
                .iter()
                .filter(|m| m.name.to_lowercase().contains(&q) || m.description.to_lowercase().contains(&q))
                .collect();
            match found.as_slice() {
                [one] => Ok((*one).clone()),
                [] => bail!("no microphone matches \"{query}\". Microphones: {}", names()),
                _ => bail!(
                    "\"{query}\" matches several microphones: {}",
                    found.iter().map(|m| m.description.as_str()).collect::<Vec<_>>().join(", ")
                ),
            }
        }
        None => {
            let default = routing::default_source()?;
            mics.iter()
                .find(|m| m.name == default)
                .cloned()
                .with_context(|| format!("the default input is not a microphone; choose one with --mic ({})", names()))
        }
    }
}

/// Stops the speaker and withdraws the last trial's stream, however the
/// calibration ends.
struct Cleanup<'a> {
    server: &'a StreamServer,
    speaker: &'a Speaker,
    label: &'a str,
    path: Option<String>,
}

impl Cleanup<'_> {
    /// Replaces the stream on offer and returns the new one's path.
    fn offer(&mut self, path: String) -> &str {
        if let Some(previous) = self.path.replace(path) {
            self.server.remove_stream(&previous);
        }
        self.path.as_deref().unwrap_or_default()
    }
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            control::stop_if_playing(self.speaker, &path, self.label);
            self.server.remove_stream(&path);
        }
    }
}

/// Runs the search and returns what to save. `report` is called after every
/// measurement.
pub fn calibrate(job: &Job, stop: &AtomicBool, report: &mut dyn FnMut(&Trial)) -> Result<Outcome> {
    let format = job.encoding.format;
    if !format.supports_trim() {
        bail!("mp3 is not trimmed, so there is nothing to calibrate; use wav or aac");
    }
    let mic_port = measure::capture_port(&job.mic.name)?;
    let speaker = &job.room.coordinator;

    let sink = OutputSink::create(SINK_NAME, "Klinke calibration", job.encoding.sample_rate)?;
    let broadcast = Broadcast::new(LISTENER_QUEUE);
    let _encoder = Encoder::start(&sink.name, job.encoding, job.block, Arc::clone(&broadcast))?;
    let beeps = measure::render_beeps();
    let mut cleanup = Cleanup {
        server: job.server,
        speaker,
        label: &job.room.name,
        path: None,
    };

    let mut trial = |trim: Duration, max_delay: Duration| -> Result<Option<Measurement>> {
        // A new path each time, so the speaker connects afresh and the trim
        // applies to a full start-up buffer.
        let plan = TrimPlan::new(trim, DEFAULT_SILENCE_WAIT);
        let path = cleanup.offer(job.server.add_stream(job.encoding, plan, Arc::clone(&broadcast)));
        let url = job.server.url(path, job.local);
        control::set_uri_and_play(speaker, &url, format, "Klinke calibration")?;
        // Until the speaker plays and the trim has gone through: skipping
        // live silence takes as long as the silence lasts.
        wait(settle_time(format) + trim + Duration::from_secs(2), stop)?;
        let recording = measure::Recording::start(&sink.name, &mic_port)?;
        thread::sleep(Duration::from_millis(200));
        measure::play(&sink.name, &beeps, stop)?;
        wait(max_delay, stop)?;
        let measured = measure::analyze(&recording.finish(), max_delay);
        report(&Trial::new(trim, measured.as_ref()));
        Ok(measured)
    };

    let untrimmed_max = match format {
        Format::Wav => Duration::from_secs(2),
        _ => Duration::from_secs(10),
    };
    let baseline = match trial(Duration::ZERO, untrimmed_max)? {
        Some(m) if m.is_clean() => m,
        Some(m) => {
            return Err(Failure::Faint {
                matched: m.matched,
                expected: m.expected,
                snr_db: m.snr_db.round() as i32,
            }
            .into());
        }
        None => return Err(Failure::Silent.into()),
    };

    let plan = plan(format, baseline.delay)?;
    let mut clean = None;
    let mut failed = None;
    let mut measure_at = |trim: Duration| -> Result<bool> {
        let expected = baseline.delay.saturating_sub(trim);
        Ok(trial(trim, expected + Duration::from_secs(1))?.is_some_and(|m| m.is_clean()))
    };
    let mut trim = plan.first;
    // Stop well before the delay would reach zero.
    while baseline.delay.saturating_sub(trim) >= Duration::from_millis(60) {
        if !measure_at(trim)? {
            failed = Some(trim);
            break;
        }
        clean = Some(trim);
        trim += plan.step;
    }
    if clean.is_none() && failed.is_none() {
        return Err(Failure::NothingToTrim {
            room: job.room.name.clone(),
            delay_ms: baseline.delay.as_millis() as u64,
        }
        .into());
    }
    if let (Some(ok), Some(bad)) = (clean, failed) {
        let middle = ok + (bad - ok) / 2;
        if measure_at(middle)? {
            clean = Some(middle);
        } else {
            failed = Some(middle);
        }
    }

    let Some(chosen) = choose(clean, failed, plan.safety) else {
        return Err(Failure::AlwaysDrops {
            room: job.room.name.clone(),
            first_ms: plan.first.as_millis() as u64,
        }
        .into());
    };
    info!("Calibration finished");
    Ok(Outcome {
        untrimmed_ms: baseline.delay.as_millis() as u64,
        clean_up_to_ms: clean.unwrap_or_default().as_millis() as u64,
        saved_ms: chosen.as_millis() as u64,
        delay_ms: baseline.delay.saturating_sub(chosen).as_millis() as u64,
    })
}

/// `klinke calibrate`: runs the search with its own stream server, prints
/// the measurements and saves the result.
pub fn run(room: &Room, config: &Config, mic: Option<&str>, stop: &AtomicBool) -> Result<()> {
    let encoding = config.encoding();
    if !encoding.format.supports_trim() {
        bail!("mp3 is not trimmed, so there is nothing to calibrate; use wav or aac");
    }
    let mic = find_microphone(mic.or(config.calibrate.mic.as_deref()))?;
    let speaker = &room.coordinator;
    let local = match config.fixed_address() {
        Some(address) => IpAddr::V4(address),
        None => net::local_ip_for(speaker.ip)?,
    };
    let server = StreamServer::start(local, config.network.port)?;
    println!(
        "Calibrating {} for {} with the microphone \"{}\". This beeps for a few minutes.",
        room.name,
        encoding.describe(),
        mic.description
    );
    let job = Job {
        room,
        encoding,
        block: config.capture_block(),
        mic: &mic,
        server: &server,
        local,
    };
    let outcome = calibrate(&job, stop, &mut |trial| println!("{}", trial.describe()))?;

    // The settings as they are on disk: options given on the command line
    // for this run are not saved with them.
    let mut settings = Config::load_for_editing()?;
    settings.room_mut(&speaker.name).set_trim(encoding.format, Some(Duration::from_millis(outcome.saved_ms)));
    let path = settings.save()?;
    println!(
        "Clean up to {} ms. Saved {} ms for {} ({}), for a delay of about {} ms. ({})",
        outcome.clean_up_to_ms,
        outcome.saved_ms,
        speaker.name,
        encoding.describe(),
        outcome.delay_ms,
        path.display()
    );
    Ok(())
}

/// The trim to save: `safety` short of the first failure, but never more
/// than a trim that measured clean.
fn choose(clean: Option<Duration>, failed: Option<Duration>, safety: Duration) -> Option<Duration> {
    let clean = clean?;
    Some(match failed {
        Some(failed) => clean.min(failed.saturating_sub(safety)),
        None => clean,
    })
}

fn wait(duration: Duration, stop: &AtomicBool) -> Result<()> {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if stop.load(Ordering::SeqCst) {
            bail!("interrupted");
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_steps_per_format() {
        let wav = plan(Format::Wav, Duration::from_millis(520)).unwrap();
        assert_eq!((wav.first.as_millis(), wav.step.as_millis(), wav.safety.as_millis()), (200, 50, 100));
        let aac = plan(Format::Aac, Duration::from_millis(7100)).unwrap();
        assert_eq!(aac.first.as_millis(), 5600);
        assert!(plan(Format::Mp3, Duration::ZERO).is_err());
    }

    #[test]
    fn keeps_a_safety_distance_from_the_first_failure() {
        let ms = Duration::from_millis;
        // The Sonos One pair: clean at 375, dropouts at 400.
        assert_eq!(choose(Some(ms(375)), Some(ms(400)), ms(100)), Some(ms(300)));
        // AAC: clean at 6703, dropouts at 6828.
        assert_eq!(choose(Some(ms(6703)), Some(ms(6828)), ms(200)), Some(ms(6628)));
        // Never more than what measured clean.
        assert_eq!(choose(Some(ms(200)), Some(ms(250)), ms(20)), Some(ms(200)));
        // Clean all the way down to the floor.
        assert_eq!(choose(Some(ms(450)), None, ms(100)), Some(ms(450)));
        // Not even the first step was clean.
        assert_eq!(choose(None, Some(ms(200)), ms(100)), None);
    }

    #[test]
    fn failures_carry_a_code_and_details_for_the_panel() {
        let faint = Failure::Faint { matched: 5, expected: 8, snr_db: 12 };
        assert_eq!(faint.code(), "faint");
        assert_eq!(faint.args()["matched"], "5");
        assert!(faint.to_string().contains("only 5 of 8 beeps (12 dB"));
        let error: anyhow::Error = Failure::NothingToTrim { room: "Bad".into(), delay_ms: 38 }.into();
        assert_eq!(error.downcast_ref::<Failure>().map(Failure::code), Some("nothing-to-trim"));
        assert_eq!(format!("{error:#}"), "Bad is only 38 ms behind as it is; there is nothing left to trim");
        assert_eq!(Failure::Silent.args().len(), 0);
        assert_eq!(Failure::AlwaysDrops { room: "Bad".into(), first_ms: 200 }.args()["first"], "200");
    }

    #[test]
    fn trials_are_described_as_the_command_line_prints_them() {
        let measured = Measurement {
            delay: Duration::from_millis(235),
            matched: 6,
            expected: 8,
            spread: Duration::from_millis(3),
            snr_db: 30.0,
        };
        let trial = Trial::new(Duration::from_millis(6833), Some(&measured));
        assert!(!trial.clean);
        assert_eq!(trial.describe(), "  trim  6833 ms: delay   235 ms   6 of 8 beeps, spread 3 ms");
        let clean = Measurement { matched: 8, ..measured };
        assert_eq!(Trial::new(Duration::ZERO, Some(&clean)).describe(), "  trim     0 ms: delay   235 ms   clean");
        assert_eq!(Trial::new(Duration::from_millis(200), None).describe(), "  trim   200 ms: nothing heard");
    }
}
