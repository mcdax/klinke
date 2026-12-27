//! `klinke calibrate`: finds how much of a room's start-up buffer can be
//! skipped without dropouts. There are two ways.
//!
//! **Silently**, for WAV: it sends noise far too quiet to hear, skips a piece
//! of it, and asks the speaker over the network whether it is still playing.
//! A speaker whose buffer ran dry stops by itself. That finds the size of the
//! buffer without a microphone and without a sound; what gets saved keeps
//! `SILENT_SAFETY` of it. The service does this by itself for a room that has
//! no value of its own, once it has been used.
//!
//! **With a microphone**, for WAV and AAC: it plays beeps and listens. It
//! measures once without trimming, then trims more and more on a fresh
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::{debug, info};
use serde::{Deserialize, Serialize};

use crate::audio::encoder::Encoder;
use crate::audio::routing::{self, Microphone, OutputSink, SINK_NAME};
use crate::audio::trim::{DEFAULT_SILENCE_WAIT, TrimPlan, settle_time};
use crate::config::{Config, RoomConfig};
use crate::format::{Encoding, Format, PCM_FRAME_BYTES};
use crate::measure::{self, Measurement};
use crate::net;
use crate::server::{Broadcast, LISTENER_QUEUE, StreamServer};
use crate::sonos::topology::Room;
use crate::sonos::{Speaker, control};

/// How much of the buffer a silent measurement leaves in the speaker. On the
/// Sonos One pair, the only speaker measured both ways, the sound already
/// dropped out audibly 100 ms before the speaker gave up and stopped. This
/// keeps another 100 ms, as the measurement with a microphone does, and comes
/// to the same trim there.
const SILENT_SAFETY: Duration = Duration::from_millis(200);
/// A silent measurement looks for the limit up to here, this closely.
const SILENT_MAX: Duration = Duration::from_millis(600);
const SILENT_STEP: Duration = Duration::from_millis(20);
/// How far behind the PC a speaker is on top of what it has buffered: the
/// difference between the delay heard on the One pair (525 ms) and the size
/// of its buffer (about 475 ms).
const BEYOND_BUFFER: Duration = Duration::from_millis(50);
/// A speaker that ran dry stops 12.7 s after the skip. One that still plays
/// after this long did not run dry.
const RAN_DRY_BY: Duration = Duration::from_secs(16);
/// One that stops sooner than this was stopped by a person.
const RAN_DRY_FROM: Duration = Duration::from_secs(5);
/// How long the speaker may take to start playing.
const START_WITHIN: Duration = Duration::from_secs(15);
/// Noise published this late may have run the speaker dry by itself.
const NOISE_LATE: Duration = Duration::from_millis(20);

/// Everything one calibration needs.
pub struct Job<'a> {
    pub room: &'a Room,
    pub encoding: Encoding,
    /// The capture block, as in normal streaming.
    pub block: Duration,
    /// The microphone to listen with, or `None` to measure silently.
    pub mic: Option<&'a Microphone>,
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
    /// Measured without a microphone: `clean` says whether the speaker
    /// played on, and there are no beeps and no delay.
    #[serde(default)]
    pub silent: bool,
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
            silent: false,
        }
    }

    fn silent(trim: Duration, clean: bool) -> Self {
        Trial {
            trim_ms: trim.as_millis() as u64,
            delay_ms: None,
            matched: 0,
            expected: 0,
            spread_ms: 0,
            clean,
            silent: true,
        }
    }

    /// The line the command line prints for this measurement.
    pub fn describe(&self) -> String {
        match self.delay_ms {
            _ if self.silent => format!("  trim {:>5} ms: {}", self.trim_ms, if self.clean { "plays on" } else { "runs dry" }),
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
    /// The largest trim that measured clean, or that the speaker survived.
    pub clean_up_to_ms: u64,
    /// The trim to use from now on.
    pub saved_ms: u64,
    /// The delay to expect with that trim.
    pub delay_ms: u64,
}

impl Outcome {
    /// Files the result under the room.
    pub fn save(&self, room: &mut RoomConfig, format: Format) {
        room.set_trim(format, Some(Duration::from_millis(self.saved_ms)));
        if format == Format::Wav {
            room.untrimmed_wav_ms = Some(self.untrimmed_ms);
        }
    }
}

/// A calibration as the control panel shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub room: String,
    pub format: String,
    /// Empty if it measures silently.
    pub microphone: String,
    pub running: bool,
    /// Started by the service itself.
    #[serde(default)]
    pub automatic: bool,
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
    /// Only a microphone can measure this format.
    NeedsMicrophone,
    /// The speaker did not start playing the stream.
    NotPlaying { room: String },
    /// It stops by itself even with nothing trimmed.
    StopsAnyway { room: String },
    /// Someone stopped the speaker or picked another source.
    Interrupted { room: String },
}

impl Failure {
    pub fn code(&self) -> &'static str {
        match self {
            Failure::Silent => "silent",
            Failure::Faint { .. } => "faint",
            Failure::NothingToTrim { .. } => "nothing-to-trim",
            Failure::AlwaysDrops { .. } => "always-drops",
            Failure::NeedsMicrophone => "needs-microphone",
            Failure::NotPlaying { .. } => "not-playing",
            Failure::StopsAnyway { .. } => "stops-anyway",
            Failure::Interrupted { .. } => "interrupted",
        }
    }

    /// The details the wording needs.
    pub fn args(&self) -> BTreeMap<String, String> {
        let pairs: Vec<(&str, String)> = match self {
            Failure::Silent | Failure::NeedsMicrophone => Vec::new(),
            Failure::Faint { matched, expected, snr_db } => {
                vec![("matched", matched.to_string()), ("expected", expected.to_string()), ("snr", snr_db.to_string())]
            }
            Failure::NothingToTrim { room, delay_ms } => vec![("room", room.clone()), ("delay", delay_ms.to_string())],
            Failure::AlwaysDrops { room, first_ms } => vec![("room", room.clone()), ("first", first_ms.to_string())],
            Failure::NotPlaying { room } | Failure::StopsAnyway { room } | Failure::Interrupted { room } => {
                vec![("room", room.clone())]
            }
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
            Failure::NeedsMicrophone => write!(f, "aac can only be measured with a microphone"),
            Failure::NotPlaying { room } => write!(
                f,
                "{room} did not start playing. If a firewall is active on this PC, it may be keeping the speaker out"
            ),
            Failure::StopsAnyway { room } => {
                write!(f, "{room} stops by itself even with nothing trimmed, so there is nothing to measure")
            }
            Failure::Interrupted { room } => write!(f, "someone else is using {room}"),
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
    if !job.encoding.format.supports_trim() {
        bail!("mp3 is not trimmed, so there is nothing to calibrate; use wav or aac");
    }
    match job.mic {
        Some(mic) => by_ear(job, mic, stop, report),
        None if job.encoding.format == Format::Wav => silently(job, stop, report),
        None => Err(Failure::NeedsMicrophone.into()),
    }
}

/// WAV that nobody can hear: every sample is -1, 0 or 1. It must not be pure
/// silence. Given only zeros, a Beam and a Play:1 take 10 s to start and open
/// a second connection that ends by itself.
struct Noise {
    broadcast: Arc<Broadcast>,
    /// The latest a block has been published since last asked, in ms.
    late: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Noise {
    fn start(sample_rate: u32, block: Duration) -> Result<Self> {
        let broadcast = Broadcast::new(LISTENER_QUEUE);
        let late = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (out, lateness, ended) = (Arc::clone(&broadcast), Arc::clone(&late), Arc::clone(&stop));
        let frames = (u128::from(sample_rate) * block.as_micros() / 1_000_000).max(1) as usize;
        let length = Duration::from_secs_f64(frames as f64 / f64::from(sample_rate));
        let work = move || {
            let mut state = 0x9E37_79B9_7F4A_7C15;
            let mut due = Instant::now();
            while !ended.load(Ordering::SeqCst) {
                out.publish(noise(frames, &mut state).into());
                due += length;
                let now = Instant::now();
                match due.checked_duration_since(now) {
                    Some(rest) => thread::sleep(rest),
                    None => {
                        lateness.fetch_max((now - due).as_millis() as u64, Ordering::SeqCst);
                    }
                }
            }
        };
        let thread = thread::Builder::new().name("noise".into()).spawn(work).context("could not start the noise")?;
        Ok(Noise { broadcast, late, stop, thread: Some(thread) })
    }

    /// Whether noise has been published too late since this was last asked.
    fn was_late(&self) -> bool {
        Duration::from_millis(self.late.swap(0, Ordering::SeqCst)) >= NOISE_LATE
    }
}

impl Drop for Noise {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `frames` of 16-bit stereo noise with samples of -1, 0 and 1.
fn noise(frames: usize, state: &mut u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(frames * PCM_FRAME_BYTES);
    for _ in 0..frames * PCM_FRAME_BYTES / 2 {
        // xorshift64
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        let sample = (*state % 3) as i16 - 1;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// The search without a microphone.
fn silently(job: &Job, stop: &AtomicBool, report: &mut dyn FnMut(&Trial)) -> Result<Outcome> {
    let room = &job.room.name;
    let noise = Noise::start(job.encoding.sample_rate, job.block)?;
    let mut cleanup = Cleanup {
        server: job.server,
        speaker: &job.room.coordinator,
        label: room,
        path: None,
    };
    let mut trial = |trim: Duration| -> Result<bool> {
        let mut survived = survives(job, &noise, &mut cleanup, trim, stop)?;
        if !survived && noise.was_late() {
            debug!("{room}: this PC was late with the noise; trying {} ms again", trim.as_millis());
            survived = survives(job, &noise, &mut cleanup, trim, stop)?;
        }
        report(&Trial::silent(trim, survived));
        Ok(survived)
    };

    if !trial(Duration::ZERO)? {
        return Err(Failure::StopsAnyway { room: room.clone() }.into());
    }
    let buffer = search(SILENT_MAX, SILENT_STEP, &mut trial)?;
    info!("{room}: the speaker buffers about {} ms", buffer.as_millis());
    Ok(silent_outcome(buffer))
}

/// What to save for a speaker that survived skipping up to `buffer`.
fn silent_outcome(buffer: Duration) -> Outcome {
    let saved = buffer.saturating_sub(SILENT_SAFETY);
    let untrimmed = buffer + BEYOND_BUFFER;
    Outcome {
        untrimmed_ms: untrimmed.as_millis() as u64,
        clean_up_to_ms: buffer.as_millis() as u64,
        saved_ms: saved.as_millis() as u64,
        delay_ms: (untrimmed - saved).as_millis() as u64,
    }
}

/// Finds the largest trim below `max` that `survives`, to within `step`, by
/// halving. A hiccup on the network fails a trial that would have passed, so
/// the failure that set the limit is tried once more at the end.
fn search(max: Duration, step: Duration, survives: &mut dyn FnMut(Duration) -> Result<bool>) -> Result<Duration> {
    let mut passed = Duration::ZERO;
    // The failures so far, the lowest last. `max` is taken for one untried.
    let mut failed = vec![max];
    while let Some(&lowest) = failed.last() {
        if lowest - passed > step {
            let middle = passed + (lowest - passed) / 2;
            if survives(middle)? {
                passed = middle;
            } else {
                failed.push(middle);
            }
        } else if survives(lowest)? {
            passed = lowest;
            failed.pop();
        } else {
            break;
        }
    }
    Ok(passed)
}

/// Whether the speaker plays on after `trim` has been skipped, on a fresh
/// connection with a full buffer.
fn survives(job: &Job, noise: &Noise, cleanup: &mut Cleanup, trim: Duration, stop: &AtomicBool) -> Result<bool> {
    let (room, speaker) = (&job.room.name, &job.room.coordinator);
    let interrupted = || Failure::Interrupted { room: room.clone() };
    // Someone may have picked another source since the last trial.
    if cleanup.path.as_deref().is_some_and(|path| !control::plays(speaker, path)) {
        return Err(interrupted().into());
    }
    let plan = TrimPlan::new(trim, DEFAULT_SILENCE_WAIT);
    let path = cleanup.offer(job.server.add_stream(job.encoding, plan, Arc::clone(&noise.broadcast))).to_string();
    control::set_uri_and_play(speaker, &job.server.url(&path, job.local), job.encoding.format, "Klinke calibration")?;

    let asked = Instant::now();
    while !(job.server.client_count(&path) > 0 && control::transport_state(speaker).is_ok_and(|s| s == "PLAYING")) {
        if asked.elapsed() >= START_WITHIN {
            return Err(Failure::NotPlaying { room: room.clone() }.into());
        }
        wait(Duration::from_millis(200), stop)?;
    }
    // Quiet noise is skipped at once, which takes as long as it lasts.
    wait(settle_time(job.encoding.format) + trim, stop)?;
    noise.was_late();
    let skipped = Instant::now();
    loop {
        let state = control::transport_state(speaker);
        if !control::plays(speaker, &path) {
            return Err(interrupted().into());
        }
        match state.as_deref() {
            Ok("STOPPED") if skipped.elapsed() >= RAN_DRY_FROM => return Ok(false),
            Ok("STOPPED" | "PAUSED_PLAYBACK") => return Err(interrupted().into()),
            // Not answering for a moment is no reason to give up; for good is.
            Err(_) if skipped.elapsed() >= RAN_DRY_BY => return Err(Failure::NotPlaying { room: room.clone() }.into()),
            _ if skipped.elapsed() >= RAN_DRY_BY => return Ok(true),
            _ => {}
        }
        wait(Duration::from_millis(500), stop)?;
    }
}

/// The search with a microphone.
fn by_ear(job: &Job, mic: &Microphone, stop: &AtomicBool, report: &mut dyn FnMut(&Trial)) -> Result<Outcome> {
    let format = job.encoding.format;
    let mic_port = measure::capture_port(&mic.name)?;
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
/// the measurements and saves the result. It listens with a microphone if one
/// is named (an empty name stands for the usual one) or the format needs it.
pub fn run(room: &Room, config: &Config, mic: Option<&str>, stop: &AtomicBool) -> Result<()> {
    let encoding = config.encoding();
    if !encoding.format.supports_trim() {
        bail!("mp3 is not trimmed, so there is nothing to calibrate; use wav or aac");
    }
    let mic = match mic {
        None if encoding.format == Format::Wav => None,
        mic => Some(find_microphone(mic.filter(|m| !m.is_empty()).or(config.calibrate.mic.as_deref()))?),
    };
    let speaker = &room.coordinator;
    let local = match config.fixed_address() {
        Some(address) => IpAddr::V4(address),
        None => net::local_ip_for(speaker.ip)?,
    };
    let server = StreamServer::start(local, config.network.port)?;
    match &mic {
        Some(mic) => println!(
            "Calibrating {} for {} with the microphone \"{}\". This beeps for a few minutes.",
            room.name,
            encoding.describe(),
            mic.description
        ),
        None => println!(
            "Calibrating {} for {}. This takes about two minutes, and there is nothing to hear.",
            room.name,
            encoding.describe()
        ),
    }
    let job = Job {
        room,
        encoding,
        block: config.capture_block(),
        mic: mic.as_ref(),
        server: &server,
        local,
    };
    let outcome = calibrate(&job, stop, &mut |trial| println!("{}", trial.describe()))?;

    // The settings as they are on disk: options given on the command line
    // for this run are not saved with them.
    let mut settings = Config::load_for_editing()?;
    outcome.save(settings.room_mut(&speaker.name), encoding.format);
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

    /// Runs the search against a speaker that runs dry from `limit` on, and
    /// returns the result with the trims tried.
    fn find(limit: u64, hiccup: Option<usize>) -> (u64, Vec<u64>) {
        let mut tried = Vec::new();
        let found = search(SILENT_MAX, SILENT_STEP, &mut |trim| {
            tried.push(trim.as_millis() as u64);
            Ok(trim < Duration::from_millis(limit) && hiccup != Some(tried.len() - 1))
        });
        (found.unwrap().as_millis() as u64, tried)
    }

    #[test]
    fn the_silent_search_closes_in_on_the_limit() {
        // The One pair, which ran dry between 469 and 488 ms.
        let (found, tried) = find(478, None);
        assert_eq!(found, 468);
        assert_eq!(tried, [300, 450, 525, 487, 468, 487]);
        // The Beam and the Play:1, between 150 and 169 ms.
        assert_eq!(find(160, None).0, 150);
        // One that survives nothing, and one that survives everything.
        assert_eq!(find(1, None).0, 0);
        assert_eq!(find(9999, None).0, 600);
    }

    #[test]
    fn a_hiccup_does_not_set_the_limit() {
        // The very first trial fails for no reason of its own: trying the
        // limit again shows that, and the search goes on above it.
        let (found, tried) = find(478, Some(0));
        assert!((458..478).contains(&found), "{found} after {tried:?}");
        assert!(tried.len() <= 14, "{tried:?}");
    }

    #[test]
    fn a_silent_result_keeps_part_of_the_buffer() {
        // The One pair comes out as with the microphone, which saved 275 ms.
        let one = silent_outcome(Duration::from_millis(469));
        assert_eq!((one.saved_ms, one.untrimmed_ms, one.delay_ms), (269, 519, 250));
        // The Beam has too little to give any away.
        let beam = silent_outcome(Duration::from_millis(150));
        assert_eq!((beam.saved_ms, beam.untrimmed_ms, beam.delay_ms), (0, 200, 200));

        let mut room = RoomConfig::default();
        beam.save(&mut room, Format::Wav);
        assert_eq!((room.trim_wav_ms, room.untrimmed_wav_ms), (Some(0), Some(200)));
        // An AAC result says nothing about WAV.
        let mut room = RoomConfig::default();
        one.save(&mut room, Format::Aac);
        assert_eq!((room.trim_aac_ms, room.untrimmed_wav_ms), (Some(269), None));
    }

    #[test]
    fn the_noise_is_inaudible_but_not_silence() {
        let mut state = 1;
        let samples: Vec<i16> =
            noise(4800, &mut state).as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        assert_eq!(samples.len(), 9600);
        assert!(samples.iter().all(|s| (-1..=1).contains(s)));
        for level in [-1, 0, 1] {
            assert!(samples.iter().filter(|&&s| s == level).count() > 2000, "{level}");
        }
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
        assert_eq!(Trial::silent(Duration::from_millis(150), true).describe(), "  trim   150 ms: plays on");
        assert_eq!(Trial::silent(Duration::from_millis(169), false).describe(), "  trim   169 ms: runs dry");
    }
}
