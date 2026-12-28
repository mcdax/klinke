//! `klinke speakers`, the background service: every Sonos room becomes a
//! sound output, and so does every chosen Music Assistant player (see
//! `ma::players`).
//!
//! Each room gets a permanent virtual output such as "Küche (Sonos)". When
//! there is sound on one, because it is the default output or an application
//! was moved there, Klinke streams it to that room. It releases the speaker
//! a while after the output has gone silent. The output's volume and mute act
//! on the speaker (see `volume`).
//!
//! The service keeps going when things around it change. It waits for the
//! sound server and for the speakers to appear, looks for new rooms from time
//! to time, and applies changed settings without a restart. What it is doing
//! is published as a `Snapshot`, which the control panel and `klinke
//! status` show.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use crate::audio::encoder::Encoder;
use crate::audio::routing::{self, AudioStream, OutputSink, ROOM_SINK_PREFIX, SinkInfo, Watch};
use crate::audio::tone;
use crate::audio::trim::{TrimPlan, settle_time};
use crate::calibrate;
use crate::config::{Config, DelayMode, TrimSource};
use crate::doctor;
use crate::format::{Encoding, Format};
use crate::ma::api::{Api, Player, Problem};
use crate::live::{self, Fetched, Live, Way};
use crate::ma::players::{MusicAssistantStatus, Players};
use crate::net;
use crate::probe::{self, Probe};
use crate::server::{Broadcast, LISTENER_QUEUE, StreamServer};
use crate::sonos::topology::{self, Room, Zone};
use crate::sonos::{Speaker, control, ssdp};
use crate::volume::VolumeLink;

/// Re-read streams and outputs at least this often, events or not.
const REFRESH: Duration = Duration::from_secs(5);
/// A speaker that has been away this long is asked whether it moved on.
const AWAY_GRACE: Duration = Duration::from_secs(10);
/// Wait before trying again after a room failed to start.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(15);
/// An output has to be quiet this long before a released room can be taken again.
pub(crate) const YIELD_QUIET: Duration = Duration::from_secs(3);
/// How soon to search again while no speaker has answered.
const SEARCH_AGAIN: Duration = Duration::from_secs(15);
/// A room has to be missing from this many searches in a row to be dropped.
const MISSING_SEARCHES: u32 = 3;
/// How often to look whether the sound server is back.
const SOUND_RETRY: Duration = Duration::from_secs(3);
/// How often to look whether the settings file was edited.
const SETTINGS_CHECK: Duration = Duration::from_secs(2);
/// A speaker that has not fetched the stream after this long gets a warning.
const FETCH_GRACE: Duration = Duration::from_secs(10);
/// A speaker that is stopped again this soon after being started again was
/// stopped by a person.
const AGAIN_MEANS_STOP: Duration = Duration::from_secs(60);
/// A speaker that stops by itself this soon after it started has run out of
/// buffer: the trim was too deep for it, and is lowered.
const EARLY_STOP: Duration = Duration::from_secs(3 * 60);
/// At most this many times in a row the trim is lowered, until a stream
/// lasts past `EARLY_STOP` or the playback ends.
const BACKOFF_LIMIT: u32 = 6;
/// How long the panel says that a room's trim was lowered, or that the PC
/// dropped sound.
const LOWERED_SHOWN: Duration = Duration::from_secs(60 * 60);
/// A room is measured by itself this long after it was last used.
const MEASURE_AFTER: Duration = Duration::from_secs(3);
/// How long the test sound may take to claim the speaker without sound.
pub(crate) const TEST_SOUND_CLAIM: Duration = Duration::from_secs(20);
/// A WAV stream that falls behind this often within `FALLBACK_WINDOW` is
/// switched to AAC, if the settings allow it.
const FALLBACK_STALLS: usize = 3;
const FALLBACK_WINDOW: Duration = Duration::from_secs(10 * 60);
/// After a fallback, WAV is considered again this much later; after the next
/// fallbacks twice, four and at most eight times as long.
const FALLBACK_RETRY: Duration = Duration::from_secs(5 * 60);
/// From then on the network is checked this often, until it would carry WAV.
const PROBE_EVERY: Duration = Duration::from_secs(60);
/// How long one check sends.
const PROBE_FOR: Duration = Duration::from_secs(3);
/// WAV is tried again at a quiet moment, such as between two songs, so the
/// switch is not heard: this long without sound on the output.
const SWITCH_QUIET: Duration = Duration::from_millis(700);
/// Without a quiet moment, it switches anyway this much later.
const SWITCH_ANYWAY: Duration = Duration::from_secs(5 * 60);
/// A WAV session this old, with no stall in the last `FALLBACK_WINDOW`, makes
/// the next fallback wait the shortest time again. Older stalls do not
/// count: the network has evidently recovered.
const FALLBACK_FORGIVEN: Duration = Duration::from_secs(30 * 60);

/// What wakes the service.
pub enum Msg {
    /// An output or a playback stream changed.
    Sound,
    /// `pactl subscribe` ended: the sound server stopped or restarted.
    SoundServerLost,
    /// A search for rooms finished; empty if nothing answered.
    Zones(Vec<Zone>),
    /// Music Assistant's players, or why they could not be read.
    Players {
        api: Api,
        result: Result<Vec<Player>, Problem>,
    },
    /// Something asked for in the background is done.
    Wake,
    Command(Command),
}

#[derive(Debug)]
pub enum Command {
    /// The settings in `Shared` changed.
    Reload,
    /// Search for rooms now.
    Rescan,
    /// Play the test sound in a room.
    TestSound(String),
    /// Play the test sound on a Music Assistant player, by its id.
    TestPlayer(String),
    /// The panel has set the volume or mute of a Music Assistant player.
    PlayerLevel {
        id: String,
        volume: Option<u8>,
        muted: Option<bool>,
    },
    /// Read Music Assistant's players now.
    ReadPlayers,
    /// Measure a room: with this microphone, or silently.
    Calibrate {
        room: String,
        mic: Option<String>,
    },
    CancelCalibration,
    /// Sent by the calibration itself when it is over.
    CalibrationEnded,
    /// Start Klinke afresh, in the same process.
    Restart,
    Quit,
}

/// How the service came to an end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Stopped,
    Restart,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    #[default]
    Starting,
    /// No speaker has answered yet.
    Searching,
    Ready,
    /// The sound server is not running; waiting for it.
    NoSoundServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomState {
    /// Not offered as an output.
    Disabled,
    /// Offered; nothing is playing to it.
    Idle,
    /// Told to play, but the speaker has not fetched the stream yet.
    Connecting,
    Playing,
    /// Someone picked another source on the speaker; left alone for now.
    Released,
    Calibrating,
    /// Could not be started; tried again shortly.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomStatus {
    pub name: String,
    /// Offered as a sound output, according to the settings.
    pub enabled: bool,
    pub state: RoomState,
    /// The output's name for `pactl`, e.g. "klinke-kueche".
    pub sink: Option<String>,
    /// The output's name in the sound settings, e.g. "Küche (Sonos)".
    pub output: Option<String>,
    /// The desktop's default output is this room.
    pub is_default: bool,
    /// The group that is playing, when the room is grouped: "Küche + Bad".
    pub group: Option<String>,
    pub error: Option<String>,
    /// When streaming started, in seconds since 1970.
    pub playing_since: Option<u64>,
    /// The trim that applies, and where it comes from.
    pub trim_ms: u64,
    pub trim_source: String,
    /// The room's own trim, or the built-in one: what the "balanced" delay
    /// mode takes its margin off.
    pub base_trim_ms: u64,
    /// A rough delay to expect with that trim.
    pub delay_ms: u64,
    pub max_volume: u8,
    /// Not seen in the last search.
    pub missing: bool,
    /// The room's player, for volume control.
    pub address: String,
    pub port: u16,
    pub uuid: String,
}

impl RoomStatus {
    pub fn player(&self) -> Option<Speaker> {
        Some(Speaker {
            name: self.name.clone(),
            ip: self.address.parse().ok()?,
            port: self.port,
            uuid: self.uuid.clone(),
        })
    }
}

/// Something the user should know about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// "settings", "port", "firewall", "stream-server": the panel has its
    /// own wording for these.
    pub code: String,
    /// The explanation in English.
    pub text: String,
    pub room: Option<String>,
    pub port: Option<u16>,
    /// A command that puts it right, if there is one.
    pub fix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalOutput {
    pub name: String,
    pub description: String,
}

/// What the service is doing right now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub phase: Phase,
    pub rooms: Vec<RoomStatus>,
    /// The port the speakers fetch from.
    pub port: Option<u16>,
    /// What is sent, e.g. "WAV PCM 48 kHz".
    pub encoding: String,
    pub notices: Vec<Notice>,
    /// The output of this PC that was the default before a room was chosen.
    pub local_output: Option<LocalOutput>,
    /// None unless there is an address for it in the settings.
    #[serde(default)]
    pub music_assistant: Option<MusicAssistantStatus>,
}

/// What the service shares with the control panel and the tray icon.
pub struct Shared {
    config: Mutex<Config>,
    config_error: Mutex<Option<String>>,
    snapshot: Mutex<Snapshot>,
    /// The numbers behind the running streams.
    live: Mutex<Vec<Live>>,
    calibration: Mutex<Option<calibrate::Status>>,
    /// The default output the user had chosen before one of Klinke's was
    /// picked, in the panel or from the tray.
    own_output: Mutex<Option<routing::ChosenDefault>>,
    sender: Mutex<Sender<Msg>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn config(&self) -> Config {
        lock(&self.config).clone()
    }

    /// Why the settings file is not in use, if it is not.
    pub fn config_error(&self) -> Option<String> {
        lock(&self.config_error).clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        lock(&self.snapshot).clone()
    }

    pub fn live(&self) -> Vec<Live> {
        lock(&self.live).clone()
    }

    pub fn calibration(&self) -> Option<calibrate::Status> {
        lock(&self.calibration).clone()
    }

    pub fn note_own_output(&self, chosen: routing::ChosenDefault) {
        *lock(&self.own_output) = Some(chosen);
    }

    pub fn take_own_output(&self) -> Option<routing::ChosenDefault> {
        lock(&self.own_output).take()
    }

    pub fn command(&self, command: Command) {
        self.send(Msg::Command(command));
    }

    pub(crate) fn send(&self, msg: Msg) -> bool {
        lock(&self.sender).send(msg).is_ok()
    }

    /// Saves new settings and has the service apply them.
    pub fn apply(&self, config: Config) -> Result<()> {
        config.validate()?;
        config.save()?;
        *lock(&self.config) = config;
        *lock(&self.config_error) = None;
        self.command(Command::Reload);
        Ok(())
    }

    /// Changes the settings in place, saves and applies them.
    pub fn update(&self, change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        let mut config = self.config();
        change(&mut config)?;
        self.apply(config)
    }
}

pub struct Service {
    shared: Arc<Shared>,
    receiver: Receiver<Msg>,
    only_rooms: Vec<String>,
}

impl Service {
    /// `only_rooms` limits the rooms offered to those named on the command
    /// line; empty means every room that is enabled in the settings.
    pub fn new(config: Config, config_error: Option<String>, only_rooms: Vec<String>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            config: Mutex::new(config),
            config_error: Mutex::new(config_error),
            snapshot: Mutex::new(Snapshot::default()),
            live: Mutex::new(Vec::new()),
            calibration: Mutex::new(None),
            own_output: Mutex::new(None),
            sender: Mutex::new(sender),
        });
        Service { shared, receiver, only_rooms }
    }

    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Runs until `stop` is set or a command ends it, then cleans up.
    pub fn run(self, stop: &AtomicBool) -> Exit {
        let Service { shared, receiver, only_rooms } = self;
        let (rescan, trigger) = mpsc::channel();
        spawn_discovery(Arc::clone(&shared), trigger);
        let mut daemon = Daemon::new(shared, only_rooms, rescan);
        let exit = loop {
            if stop.load(Ordering::SeqCst) {
                info!("Stopping");
                break Exit::Stopped;
            }
            let mut woken = false;
            match receiver.recv_timeout(Duration::from_millis(500)) {
                Ok(Msg::Sound) => {
                    daemon.sound_pending.store(false, Ordering::SeqCst);
                    woken = true;
                }
                Ok(Msg::SoundServerLost) => daemon.sound_lost(),
                Ok(Msg::Zones(zones)) => daemon.found(zones),
                Ok(Msg::Players { api, result }) => {
                    daemon.players.answered(&api, result);
                    daemon.sync_players(Instant::now());
                }
                Ok(Msg::Wake) => {}
                Ok(Msg::Command(command)) => match command {
                    Command::Reload => daemon.reload(),
                    Command::Rescan => {
                        let _ = daemon.rescan.send(());
                        daemon.players.poll();
                    }
                    Command::TestSound(room) => daemon.test_sound(&room),
                    Command::TestPlayer(id) => daemon.players.test_sound(&id, Instant::now()),
                    Command::PlayerLevel { id, volume, muted } => daemon.players.level_set(&id, volume, muted),
                    Command::ReadPlayers => daemon.players.poll(),
                    Command::Calibrate { room, mic } => daemon.start_calibration(&room, mic),
                    Command::CancelCalibration => daemon.give_up_calibration(),
                    Command::CalibrationEnded => daemon.calibration_ended(),
                    Command::Restart => {
                        info!("Restarting");
                        break Exit::Restart;
                    }
                    Command::Quit => {
                        info!("Stopping");
                        break Exit::Stopped;
                    }
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break Exit::Stopped,
            }
            let now = Instant::now();
            daemon.tick(woken, now);
            if daemon.restart_at.is_some_and(|at| now >= at) {
                info!("Restarting to apply the control panel's new settings");
                break Exit::Restart;
            }
        };
        daemon.shutdown();
        exit
    }
}

/// Searches for rooms in the background: at once, then every
/// `outputs.rescan_minutes`, sooner while nothing has answered, and whenever
/// asked through `trigger`.
fn spawn_discovery(shared: Arc<Shared>, trigger: Receiver<()>) {
    let search = move || {
        loop {
            let zones = discover();
            let found = !zones.is_empty();
            if !shared.send(Msg::Zones(zones)) {
                return;
            }
            let minutes = shared.config().outputs.rescan_minutes;
            let asked = if !found {
                trigger.recv_timeout(SEARCH_AGAIN)
            } else if minutes == 0 {
                trigger.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                trigger.recv_timeout(Duration::from_secs(minutes * 60))
            };
            if asked == Err(RecvTimeoutError::Disconnected) {
                return;
            }
            while trigger.try_recv().is_ok() {}
        }
    };
    if let Err(e) = thread::Builder::new().name("discovery".into()).spawn(search) {
        warn!("Could not start searching for speakers: {e}");
    }
}

/// For trying the service out against a stand-in speaker, in debug builds
/// only: `KLINKE_FAKE_ZONES="Test=127.0.0.1:1400;Other=127.0.0.1:1401"`.
#[cfg(debug_assertions)]
fn fake_zones() -> Option<Vec<Zone>> {
    let spec = std::env::var("KLINKE_FAKE_ZONES").ok()?;
    let zones = spec
        .split(';')
        .filter_map(|entry| {
            let (name, address) = entry.split_once('=')?;
            let address: std::net::SocketAddr = address.parse().ok()?;
            let uuid = format!("RINCON_FAKE{}", address.port());
            Some(Zone {
                name: name.to_string(),
                uuids: vec![uuid.clone()],
                speaker: Speaker { name: name.to_string(), ip: address.ip(), port: address.port(), uuid },
            })
        })
        .collect();
    Some(zones)
}

/// How long after a room's `count`th fallback WAV is tried again. Debug
/// builds take the first wait from `KLINKE_FALLBACK_RETRY_SECONDS`, for
/// trying it out.
fn fallback_retry(count: u32) -> Duration {
    #[cfg(debug_assertions)]
    let first = std::env::var("KLINKE_FALLBACK_RETRY_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(FALLBACK_RETRY, Duration::from_secs);
    #[cfg(not(debug_assertions))]
    let first = FALLBACK_RETRY;
    first * (1 << count.saturating_sub(1).min(3))
}

#[cfg(not(debug_assertions))]
fn fake_zones() -> Option<Vec<Zone>> {
    None
}

fn discover() -> Vec<Zone> {
    if let Some(zones) = fake_zones() {
        return zones;
    }
    match ssdp::scan(Duration::from_secs(3)) {
        Ok(speakers) if speakers.is_empty() => Vec::new(),
        Ok(speakers) => topology::zones(&topology::fetch_groups(&speakers), &speakers),
        Err(e) => {
            debug!("Searching for speakers failed: {e:#}");
            Vec::new()
        }
    }
}

pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Brings the list of known rooms up to date after a search. A room that
/// did not answer stays for a few searches, because a lost UDP packet or a
/// speaker that is restarting is no reason to take its output away.
fn merge_zones(known: Vec<Zone>, found: Vec<Zone>, missing: &mut HashMap<String, u32>) -> Vec<Zone> {
    let mut zones = found;
    missing.retain(|name, _| !zones.iter().any(|z| same_name(&z.name, name)));
    for old in known {
        if zones.iter().any(|z| same_name(&z.name, &old.name)) {
            continue;
        }
        let searches = missing.entry(old.name.to_lowercase()).or_insert(0);
        *searches += 1;
        if *searches < MISSING_SEARCHES {
            zones.push(old);
        } else {
            missing.remove(&old.name.to_lowercase());
        }
    }
    zones.sort_by_key(|z| z.name.to_lowercase());
    zones
}

/// The output name for a room: lower case ASCII, e.g. "klinke-kueche".
/// It has to stay the same from run to run, because the desktop remembers
/// the chosen default output by name.
pub fn sink_name(room: &str) -> String {
    let mut slug = String::new();
    for c in room.to_lowercase().chars() {
        match c {
            'ä' => slug.push_str("ae"),
            'ö' => slug.push_str("oe"),
            'ü' => slug.push_str("ue"),
            'ß' => slug.push_str("ss"),
            c if c.is_ascii_alphanumeric() => slug.push(c),
            _ if !slug.is_empty() && !slug.ends_with('-') => slug.push('-'),
            _ => {}
        }
    }
    let slug = slug.trim_end_matches('-');
    format!("{ROOM_SINK_PREFIX}{}", if slug.is_empty() { "room" } else { slug })
}

/// `name`, or `name-2`, `name-3`… if it is taken.
pub(crate) fn unique(name: String, taken: &[String]) -> String {
    let mut candidate = name.clone();
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{name}-{n}");
        n += 1;
    }
    candidate
}

pub(crate) fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

fn trim_source_key(source: TrimSource) -> &'static str {
    match source {
        TrimSource::Unsupported => "unsupported",
        TrimSource::Flag | TrimSource::Fixed => "fixed",
        TrimSource::Off => "off",
        TrimSource::Room => "room",
        TrimSource::Default => "default",
    }
}

/// Shows a desktop notification, if the user wants them.
pub fn notify(config: &Config, summary: &str, body: &str) {
    if !config.desktop.notifications {
        return;
    }
    let (summary, body) = (summary.to_string(), body.to_string());
    let _ = thread::Builder::new().name("notify".into()).spawn(move || {
        let _ = Process::new("notify-send")
            .args(["--app-name=Klinke", "--icon=audio-speakers", &summary, &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

/// What a room needs from the service to start and supervise a stream.
struct Ctx<'a> {
    server: &'a StreamServer,
    config: &'a Config,
}

/// A calibration in progress.
struct Calibration {
    room: String,
    /// Started by the service itself: it gives way to any sound.
    automatic: bool,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct Daemon {
    shared: Arc<Shared>,
    /// The settings in use.
    config: Config,
    only_rooms: Vec<String>,
    rescan: Sender<()>,

    server: Option<Arc<StreamServer>>,
    server_error: Option<String>,
    server_tried: Option<Instant>,

    /// Rooms from the searches so far, including those not offered.
    zones: Vec<Zone>,
    searched: bool,
    missing: HashMap<String, u32>,
    outputs: Vec<RoomOutput>,
    /// An output could not be created; try again shortly.
    outputs_retry: Option<Instant>,
    output_errors: HashMap<String, String>,
    /// The outputs of Music Assistant's players.
    players: Players,

    watch: Option<Watch>,
    sound_pending: Arc<AtomicBool>,
    sound_ok: bool,
    sound_tried: Option<Instant>,
    streams: Vec<AudioStream>,
    sinks: Vec<SinkInfo>,
    default_output: Option<String>,
    local_output: Option<LocalOutput>,
    refreshed_at: Option<Instant>,

    settings_stamp: Option<(SystemTime, u64)>,
    settings_checked: Instant,

    calibration: Option<Calibration>,
    /// Asked for while the service was measuring by itself: comes next.
    next_calibration: Option<(String, Option<String>)>,
    /// Rooms the service has tried to measure in vain, or was told not to.
    measured_in_vain: HashSet<String>,
    /// When to start afresh, after a change that needs it.
    restart_at: Option<Instant>,
}

impl Daemon {
    fn new(shared: Arc<Shared>, only_rooms: Vec<String>, rescan: Sender<()>) -> Self {
        let config = shared.config();
        let mut players = Players::new(Arc::clone(&shared), only_rooms.clone());
        players.configure(&config, &config);
        Daemon {
            config,
            shared,
            only_rooms,
            rescan,
            server: None,
            server_error: None,
            server_tried: None,
            zones: Vec::new(),
            searched: false,
            missing: HashMap::new(),
            outputs: Vec::new(),
            outputs_retry: None,
            output_errors: HashMap::new(),
            players,
            watch: None,
            sound_pending: Arc::new(AtomicBool::new(false)),
            sound_ok: false,
            sound_tried: None,
            streams: Vec::new(),
            sinks: Vec::new(),
            default_output: None,
            local_output: None,
            refreshed_at: None,
            settings_stamp: settings_stamp(),
            settings_checked: Instant::now(),
            calibration: None,
            next_calibration: None,
            measured_in_vain: HashSet::new(),
            restart_at: None,
        }
    }

    fn tick(&mut self, woken: bool, now: Instant) {
        self.watch_settings(now);
        if !self.sound_ok {
            self.recover_sound(now);
        }
        if self.server.is_none() {
            self.open_server(now);
        }
        if self.sound_ok {
            let due = woken || self.refreshed_at.is_none_or(|at| now.duration_since(at) >= REFRESH);
            let fresh = due && self.refresh(now);
            if self.outputs_retry.is_some_and(|at| now >= at) {
                self.sync_outputs(now);
            }
            if let Some(server) = &self.server {
                let ctx = Ctx { server, config: &self.config };
                for output in &mut self.outputs {
                    output.update(&self.streams, fresh.then_some(self.sinks.as_slice()), &ctx, now);
                }
            }
            if self.players.wants_sync(now) {
                self.sync_players(now);
            }
            self.players.update(&self.streams, fresh.then_some(self.sinks.as_slice()), &self.config, now);
            self.save_lowered();
            self.measure_by_itself(now);
        }
        self.publish();
        let live = self.live(now);
        *lock(&self.shared.live) = live;
    }

    /// The numbers behind everything that is playing.
    fn live(&self, now: Instant) -> Vec<Live> {
        let rooms = self.outputs.iter().filter_map(|output| {
            let (State::Playing(session), Some(server)) = (&output.state, &self.server) else { return None };
            let encoding = session.ear.encoding;
            let missing = session.ear.broadcast.missing().saturating_sub(session.missing_before);
            let mut fetched = Fetched {
                traffic: server.traffic(&session.path),
                trim_ms: live::ms(session.trim),
                trim_source: trim_source_key(session.trim_source).to_string(),
                fallback: output.fallback.is_some(),
                ..Fetched::default()
            };
            fetched.estimate(&encoding, session.untrimmed_delay, missing);
            Some(Live {
                sink: output.sink.name.clone(),
                running_ms: live::ms(now.saturating_duration_since(session.started)),
                encoding: encoding.describe(),
                sample_rate: encoding.sample_rate,
                nominal_kbps: encoding.bytes_per_second() * 8 / 1000,
                block_ms: live::ms(self.config.capture_block()),
                missing_ms: live::ms(missing),
                way: Way::Sonos(fetched),
            })
        });
        rooms.chain(self.players.live(&self.config, now)).collect()
    }

    /// Saves the trims that rooms lowered because their speaker ran dry, so
    /// that they start right the next time. The settings in use change the
    /// same way, so this restarts nothing.
    fn save_lowered(&mut self) {
        let lowered: Vec<(String, Format, Duration)> = self
            .outputs
            .iter_mut()
            .filter_map(|o| o.lowered.take())
            .map(|l| (l.room, l.format, l.stored))
            .collect();
        if lowered.is_empty() {
            return;
        }
        let change = |config: &mut Config| {
            for (room, format, trim) in &lowered {
                config.room_mut(room).set_trim(*format, Some(*trim));
            }
        };
        if let Err(e) = self.shared.update(|config| {
            change(config);
            Ok(())
        }) {
            warn!("Could not save the lowered trim; it is used until Klinke restarts: {e:#}");
        }
        change(&mut self.config);
    }

    /// Reads the sound server's streams, outputs and default output.
    fn refresh(&mut self, now: Instant) -> bool {
        match routing::list_streams().and_then(|streams| Ok((streams, routing::list_sinks()?))) {
            Ok((streams, sinks)) => {
                self.streams = streams;
                self.sinks = sinks;
                self.refreshed_at = Some(now);
                self.default_output = routing::default_sink().ok();
                if let Some(default) = &self.default_output
                    && !routing::is_ours(default)
                    && let Some(sink) = self.sinks.iter().find(|s| &s.name == default)
                {
                    self.local_output = Some(LocalOutput {
                        name: sink.name.clone(),
                        description: sink.description.clone(),
                    });
                }
                // Started with a room as the default output: any output of
                // the PC's own is better than none to go back to.
                if self.local_output.is_none()
                    && let Some(sink) = self.sinks.iter().find(|s| !routing::is_ours(&s.name))
                {
                    self.local_output = Some(LocalOutput {
                        name: sink.name.clone(),
                        description: sink.description.clone(),
                    });
                }
                true
            }
            Err(e) => {
                debug!("Could not read the sound server's state: {e:#}");
                false
            }
        }
    }

    fn open_server(&mut self, now: Instant) {
        if self.server_tried.is_some_and(|at| now.duration_since(at) < REFRESH) {
            return;
        }
        self.server_tried = Some(now);
        let bind = self.config.fixed_address().map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpAddr::V4);
        match StreamServer::start(bind, self.config.network.port) {
            Ok(server) => {
                self.server = Some(Arc::new(server));
                self.server_error = None;
            }
            Err(e) => {
                let text = format!("{e:#}");
                if self.server_error.as_deref() != Some(&text) {
                    warn!("Could not open the stream server: {text}");
                }
                self.server_error = Some(text);
            }
        }
    }

    /// The sound server went away, and Klinke's outputs with it.
    fn sound_lost(&mut self) {
        if !self.sound_ok {
            return;
        }
        warn!("The sound server has stopped; waiting for it to come back");
        self.sound_ok = false;
        self.watch = None;
        self.cancel_calibration();
        if let Some(server) = &self.server {
            for output in &mut self.outputs {
                output.release(server, true);
            }
        }
        for output in &mut self.outputs {
            output.sink.forget();
        }
        self.outputs.clear();
        self.players.sound_lost();
        self.streams.clear();
        self.sinks.clear();
        self.refreshed_at = None;
        self.sound_tried = Some(Instant::now());
    }

    fn recover_sound(&mut self, now: Instant) {
        if self.sound_tried.is_some_and(|at| now.duration_since(at) < SOUND_RETRY) {
            return;
        }
        self.sound_tried = Some(now);
        if !routing::server_alive() {
            return;
        }
        // Outputs of ours that are still there belong to nobody now.
        if let Err(e) = routing::remove_leftovers() {
            debug!("Could not remove old outputs: {e:#}");
        }
        let (shared, pending) = (Arc::clone(&self.shared), Arc::clone(&self.sound_pending));
        let ended = Arc::clone(&self.shared);
        let watch = Watch::start(
            move || {
                // One pending wake-up is enough; bursts of events collapse into it.
                if !pending.swap(true, Ordering::SeqCst) {
                    shared.send(Msg::Sound);
                }
            },
            move || {
                ended.send(Msg::SoundServerLost);
            },
        );
        match watch {
            Ok(watch) => {
                self.watch = Some(watch);
                self.sound_ok = true;
                self.sound_pending.store(false, Ordering::SeqCst);
                self.sync_outputs(now);
                self.sync_players(now);
            }
            Err(e) => warn!("{e:#}"),
        }
    }

    /// Picks up a settings file that was edited by hand.
    fn watch_settings(&mut self, now: Instant) {
        if now.duration_since(self.settings_checked) < SETTINGS_CHECK {
            return;
        }
        self.settings_checked = now;
        let stamp = settings_stamp();
        if stamp == self.settings_stamp {
            return;
        }
        self.settings_stamp = stamp;
        let loaded = Config::load();
        if let Some(error) = loaded.error {
            if self.shared.config_error().as_deref() != Some(&error) {
                warn!("{error}");
            }
            *lock(&self.shared.config_error) = Some(error);
            return;
        }
        *lock(&self.shared.config_error) = None;
        // The panel saves what it has already handed over; nothing to do then.
        if loaded.exists && loaded.config != self.shared.config() {
            info!("The settings file changed");
            *lock(&self.shared.config) = loaded.config;
            self.reload();
        }
    }

    /// Applies the settings in `Shared`.
    fn reload(&mut self) {
        let new = self.shared.config();
        if new == self.config {
            return;
        }
        let old = std::mem::replace(&mut self.config, new);
        let new = &self.config;
        info!("Applying the changed settings");
        let server_differs = old.network != new.network;
        let outputs_differ = old.encoding.sample_rate != new.encoding.sample_rate || old.outputs.name != new.outputs.name;
        let rescan_differs = old.outputs.rescan_minutes != new.outputs.rescan_minutes;
        let panel_differs = old.panel != new.panel;

        // A room whose stream is affected starts again at once, with the new
        // settings; the others play on.
        if let Some(server) = &self.server {
            for output in &mut self.outputs {
                let affected = match &output.state {
                    State::Playing(session) => {
                        let (room, coordinator) = (&output.zone.name, &session.speaker.name);
                        server_differs
                            || outputs_differ
                            || stream_settings(&old, room, coordinator) != stream_settings(new, room, coordinator)
                    }
                    _ => false,
                };
                if affected {
                    output.release(server, true);
                }
                if old.encoding != new.encoding {
                    // New sound settings: WAV gets another chance.
                    output.fallback = None;
                    output.fallbacks = 0;
                }
                if old.encoding != new.encoding || old.latency != new.latency {
                    output.listen_afresh();
                }
                output.retry_at = None;
            }
        }
        if panel_differs {
            // The panel listens on its port for as long as the process
            // lives. Give the request that changed it time to be answered.
            self.restart_at = Some(Instant::now() + Duration::from_millis(700));
        }
        if server_differs {
            self.server = None;
            self.server_tried = None;
        }
        if outputs_differ {
            self.outputs.clear();
        }
        self.players.configure(&old, &self.config);
        self.sync_outputs(Instant::now());
        self.sync_players(Instant::now());
        if rescan_differs {
            let _ = self.rescan.send(());
        }
    }

    /// A search for rooms finished.
    fn found(&mut self, found: Vec<Zone>) {
        let first = !self.searched;
        self.searched = true;
        if found.is_empty() {
            // Nothing answered at all: the network is down or still coming
            // up. That says nothing about the rooms we know.
            if first {
                info!("No Sonos speaker has answered yet; searching on");
            }
            return;
        }
        let known = std::mem::take(&mut self.zones);
        let before: Vec<String> = known.iter().map(|z| z.name.clone()).collect();
        self.zones = merge_zones(known, found, &mut self.missing);
        let names: Vec<&str> = self.zones.iter().map(|z| z.name.as_str()).collect();
        if names != before {
            info!("Sonos rooms: {}", names.join(", "));
        }
        if first {
            for wanted in &self.only_rooms {
                if !names.iter().any(|n| same_name(n, wanted)) {
                    warn!("There is no room called \"{wanted}\". Rooms: {}", names.join(", "));
                }
            }
        }
        self.sync_outputs(Instant::now());
    }

    /// Whether a room is to be offered as an output.
    fn offered(&self, room: &str) -> bool {
        self.config.room_enabled(room) && (self.only_rooms.is_empty() || self.only_rooms.iter().any(|r| same_name(r, room)))
    }

    /// Creates and removes outputs until there is one for every room on offer.
    fn sync_outputs(&mut self, now: Instant) {
        self.outputs_retry = None;
        if !self.sound_ok {
            return;
        }
        // Remove what is no longer wanted. A room that vanished while it was
        // playing keeps its output until it stops.
        let mut index = 0;
        while index < self.outputs.len() {
            let name = self.outputs[index].zone.name.clone();
            let known = self.zones.iter().any(|z| same_name(&z.name, &name));
            let busy = matches!(self.outputs[index].state, State::Playing(_) | State::Calibrating(_));
            if !self.offered(&name) || (!known && !busy) {
                let mut output = self.outputs.remove(index);
                if let Some(server) = &self.server {
                    output.release(server, true);
                }
                info!("Removed the output {}", output.description);
            } else {
                index += 1;
            }
        }
        // The rooms may have moved to other addresses.
        for output in &mut self.outputs {
            if let Some(zone) = self.zones.iter().find(|z| same_name(&z.name, &output.zone.name)) {
                output.zone = zone.clone();
            }
        }
        let wanted: Vec<Zone> = self
            .zones
            .iter()
            .filter(|z| self.offered(&z.name) && !self.outputs.iter().any(|o| same_name(&o.zone.name, &z.name)))
            .cloned()
            .collect();
        for zone in wanted {
            let taken: Vec<String> = self.outputs.iter().map(|o| o.sink.name.clone()).chain(self.players.sinks()).collect();
            let name = unique(sink_name(&zone.name), &taken);
            let description = self.config.output_description(&zone.name);
            match OutputSink::create(&name, &description, self.config.encoding.sample_rate) {
                Ok(sink) => {
                    info!("{description} is available as a sound output");
                    self.output_errors.remove(&zone.name);
                    self.outputs.push(RoomOutput::new(zone, sink, description));
                }
                Err(e) => {
                    warn!("Could not create the output {description}: {e:#}");
                    self.output_errors.insert(zone.name.clone(), format!("{e:#}"));
                    self.outputs_retry = Some(now + RETRY_AFTER);
                }
            }
        }
        self.outputs.sort_by_key(|o| o.zone.name.to_lowercase());
    }

    /// The same for the players of Music Assistant.
    fn sync_players(&mut self, now: Instant) {
        if self.sound_ok {
            let taken = self.outputs.iter().map(|o| o.sink.name.clone()).collect();
            self.players.sync(&self.config, taken, now);
        }
    }

    fn test_sound(&mut self, room: &str) {
        let Some(output) = self.outputs.iter_mut().find(|o| same_name(&o.zone.name, room)) else {
            warn!("Cannot play the test sound: {room} is not offered as an output");
            return;
        };
        info!("Playing the test sound in {}", output.zone.name);
        // It begins with silence, so that the speaker is there for the first
        // note; the speaker must not wait for that note to be taken.
        output.claim_until = Some(Instant::now() + TEST_SOUND_CLAIM);
        let (sink, rate) = (output.sink.name.clone(), self.config.encoding.sample_rate);
        let _ = thread::Builder::new().name("test-sound".into()).spawn(move || {
            if let Err(e) = routing::play(&sink, rate, &tone::chime(rate, tone::LEAD_IN)) {
                warn!("Could not play the test sound: {e:#}");
            }
        });
    }

    /// Measures a room that has been used and has no trim of its own yet,
    /// silently, and gives way as soon as there is something to play.
    fn measure_by_itself(&mut self, now: Instant) {
        if let Some(running) = &self.calibration {
            if !running.automatic {
                return;
            }
            let output = self.outputs.iter().find(|o| same_name(&o.zone.name, &running.room));
            let needed = output.is_none_or(|output| match &output.state {
                State::Calibrating(Some(ear)) => ear.hears_something(),
                State::Calibrating(None) => output.busy(&self.streams),
                _ => true,
            });
            if needed || !self.config.measures_by_itself() {
                running.cancel.store(true, Ordering::SeqCst);
            }
            return;
        }
        let config = &self.config;
        let due = self.outputs.iter_mut().find_map(|output| {
            let quiet = match &output.state {
                State::Idle => true,
                State::Listening(ear) => !ear.hears_something(),
                _ => false,
            };
            if !quiet || output.used.as_ref().is_none_or(|used| now.duration_since(used.until) < MEASURE_AFTER) {
                return None;
            }
            let used = output.used.take()?;
            let unmeasured = config.trim(None, Some(&used.coordinator), Format::Wav).1 == TrimSource::Default;
            (config.measures_by_itself() && unmeasured && !self.measured_in_vain.contains(&output.zone.name))
                .then(|| (output.zone.name.clone(), used.path))
        });
        if let Some((room, path)) = due {
            self.begin_calibration(&room, None, Some(path));
        }
    }

    /// The user asks for a calibration.
    fn start_calibration(&mut self, room: &str, mic: Option<String>) {
        match &self.calibration {
            Some(running) if running.automatic => {
                running.cancel.store(true, Ordering::SeqCst);
                self.next_calibration = Some((room.to_string(), mic));
            }
            Some(_) => {}
            None => self.begin_calibration(room, mic, None),
        }
    }

    /// `after` is the stream the speaker played last, if the service measures
    /// by itself: it only does while the speaker still has that selected.
    fn begin_calibration(&mut self, room: &str, mic: Option<String>, after: Option<String>) {
        let automatic = after.is_some();
        let mut status = calibrate::Status {
            room: room.to_string(),
            format: self.config.encoding().describe(),
            automatic,
            ..Default::default()
        };
        if let Err(e) = self.prepare_calibration(room, mic, after, &mut status) {
            warn!("Cannot calibrate {room}: {e:#}");
            if automatic {
                self.measured_in_vain.insert(room.to_string());
                return;
            }
            status.error = Some(format!("{e:#}"));
            *lock(&self.shared.calibration) = Some(status);
        }
    }

    fn prepare_calibration(
        &mut self,
        room: &str,
        mic: Option<String>,
        after: Option<String>,
        status: &mut calibrate::Status,
    ) -> Result<()> {
        let encoding = self.config.encoding();
        if !encoding.format.supports_trim() {
            bail!("mp3 is not trimmed, so there is nothing to calibrate; choose wav or aac first");
        }
        let zone = self.zones.iter().find(|z| same_name(&z.name, room)).cloned().context("that room is not known")?;
        let server = self.server.clone().context("the stream server is not running")?;
        let chosen = mic.is_some();
        // Only WAV can be measured without a microphone.
        let mic = if chosen || encoding.format != Format::Wav {
            Some(calibrate::find_microphone(mic.as_deref().or(self.config.calibrate.mic.as_deref()))?)
        } else {
            None
        };
        status.microphone = mic.as_ref().map(|m| m.description.clone()).unwrap_or_default();
        let target = current_room(&zone);
        let local = match self.config.fixed_address() {
            Some(address) => IpAddr::V4(address),
            None => net::local_ip_for(target.coordinator.ip)?,
        };
        let automatic = after.is_some();
        let block = self.config.capture_block();
        let mic_name = mic.as_ref().map(|m| m.name.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let (begin, begun) = mpsc::channel::<()>();
        let (shared, stop) = (Arc::clone(&self.shared), Arc::clone(&cancel));
        let stream_server = Arc::clone(&server);
        let work = move || {
            // Until the service has let go of the room and shows the status.
            let _ = begun.recv();
            let job = calibrate::Job {
                room: &target,
                encoding,
                block,
                mic: mic.as_ref(),
                server: &stream_server,
                local,
            };
            let progress = Arc::clone(&shared);
            let free = match &after {
                Some(path) if !control::plays(&target.coordinator, path) => {
                    Err(calibrate::Failure::Interrupted { room: target.name.clone() }.into())
                }
                _ => Ok(()),
            };
            let result = free.and_then(|()| {
                calibrate::calibrate(&job, &stop, &mut |trial| {
                    debug!("{}: {}", target.name, trial.describe().trim());
                    if let Some(status) = lock(&progress.calibration).as_mut() {
                        status.trials.push(*trial);
                    }
                })
            });
            let saved = result.and_then(|outcome| {
                shared.update(|config| {
                    outcome.save(config.room_mut(&target.coordinator.name), encoding.format);
                    Ok(())
                })?;
                info!(
                    "{}: skipping {} ms from now on; the sound is about {} ms behind",
                    target.name, outcome.saved_ms, outcome.delay_ms
                );
                Ok(outcome)
            });
            if let Some(status) = lock(&shared.calibration).as_mut() {
                status.running = false;
                match saved {
                    Ok(outcome) => status.outcome = Some(outcome),
                    Err(_) if stop.load(Ordering::SeqCst) => {
                        status.error = Some("cancelled".to_string());
                        status.error_code = Some("cancelled".to_string());
                    }
                    Err(e) => {
                        if let Some(failure) = e.downcast_ref::<calibrate::Failure>() {
                            status.error_code = Some(failure.code().to_string());
                            status.error_args = failure.args();
                        }
                        status.error = Some(format!("{e:#}"));
                    }
                }
            }
            shared.command(Command::CalibrationEnded);
        };
        let handle = thread::Builder::new().name("calibration".into()).spawn(work).context("could not start the calibration")?;
        // The room is busy from here on; whatever plays to its output waits.
        // The service listens on if it measures by itself, to give way.
        if let Some(output) = self.outputs.iter_mut().find(|o| same_name(&o.zone.name, room)) {
            output.used = None;
            let ear = match std::mem::replace(&mut output.state, State::Idle) {
                State::Listening(ear) if automatic => Some(ear),
                state => {
                    output.state = state;
                    output.release(&server, true);
                    None
                }
            };
            output.state = State::Calibrating(ear);
        }
        self.calibration = Some(Calibration { room: room.to_string(), automatic, cancel, handle });
        *lock(&self.shared.calibration) = Some(calibrate::Status { running: true, ..status.clone() });
        let _ = begin.send(());
        if automatic {
            info!("{room}: measuring how much of the speaker's buffer can be skipped; there is nothing to hear");
        } else {
            info!("Calibrating {room}");
        }
        // Remember a microphone that was picked, for next time.
        if chosen && self.config.calibrate.mic != mic_name {
            let remembered = self.shared.update(|config| {
                config.calibrate.mic = mic_name;
                Ok(())
            });
            if let Err(e) = remembered {
                debug!("Could not remember the microphone: {e:#}");
            }
        }
        Ok(())
    }

    fn cancel_calibration(&mut self) {
        self.next_calibration = None;
        if let Some(running) = &self.calibration {
            running.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// The user cancels it: the service does not start over by itself.
    fn give_up_calibration(&mut self) {
        if let Some(running) = self.calibration.as_ref().filter(|c| c.automatic) {
            self.measured_in_vain.insert(running.room.clone());
        }
        self.cancel_calibration();
    }

    fn calibration_ended(&mut self) {
        let Some(ended) = self.calibration.take() else {
            return;
        };
        let _ = ended.handle.join();
        for output in &mut self.outputs {
            output.state = match std::mem::replace(&mut output.state, State::Idle) {
                State::Calibrating(ear) => {
                    output.retry_at = None;
                    ear.map_or(State::Idle, State::Listening)
                }
                other => other,
            };
        }
        if ended.automatic {
            let mut status = lock(&self.shared.calibration);
            if let Some(error) = status.as_ref().and_then(|s| s.error.clone()) {
                // Nobody asked for it, so nobody is told. If something came
                // in between, it is tried again after the next use.
                let code = status.as_ref().and_then(|s| s.error_code.clone());
                info!("{}: not measured: {error}", ended.room);
                if !matches!(code.as_deref(), Some("cancelled" | "interrupted")) {
                    self.measured_in_vain.insert(ended.room);
                }
                *status = None;
            }
        }
        if let Some((room, mic)) = self.next_calibration.take() {
            self.begin_calibration(&room, mic, None);
        }
    }

    /// Publishes what the service is doing.
    fn publish(&self) {
        let config = &self.config;
        let format = config.encoding.format;
        let rooms = self
            .zones
            .iter()
            .map(|zone| {
                let output = self.outputs.iter().find(|o| same_name(&o.zone.name, &zone.name));
                let format = output.map_or(format, |o| o.encoding(config).format);
                let enabled = self.offered(&zone.name);
                let session = output.and_then(|o| match &o.state {
                    State::Playing(session) => Some(session),
                    _ => None,
                });
                // While playing, what the stream really uses; otherwise what it would.
                let (trim, source) = match session {
                    Some(session) => (session.trim, session.trim_source),
                    None => config.trim(None, Some(&zone.name), format),
                };
                let state = match output.map(|o| &o.state) {
                    None if !enabled => RoomState::Disabled,
                    None if self.output_errors.contains_key(&zone.name) => RoomState::Error,
                    None => RoomState::Idle,
                    Some(State::Playing(session)) if session.connected => RoomState::Playing,
                    Some(State::Playing(_)) => RoomState::Connecting,
                    Some(State::Released { .. }) => RoomState::Released,
                    Some(State::Calibrating(_)) => RoomState::Calibrating,
                    Some(State::Idle | State::Listening(_)) if output.is_some_and(|o| o.error.is_some()) => RoomState::Error,
                    // Listening for sound looks like being ready: it is.
                    Some(State::Idle | State::Listening(_)) => RoomState::Idle,
                };
                RoomStatus {
                    name: zone.name.clone(),
                    enabled,
                    state,
                    sink: output.map(|o| o.sink.name.clone()),
                    output: output.map(|o| o.description.clone()),
                    is_default: output.is_some_and(|o| self.default_output.as_deref() == Some(o.sink.name.as_str())),
                    group: session.filter(|s| !same_name(&s.label, &zone.name)).map(|s| s.label.clone()),
                    error: output.and_then(|o| o.error.clone()).or_else(|| self.output_errors.get(&zone.name).cloned()),
                    playing_since: session.map(|s| unix_seconds(s.started_at)),
                    trim_ms: trim.as_millis() as u64,
                    trim_source: trim_source_key(source).to_string(),
                    base_trim_ms: config
                        .room(&zone.name)
                        .and_then(|r| r.trim(format))
                        .unwrap_or_else(|| format.default_trim())
                        .as_millis() as u64,
                    delay_ms: match session {
                        Some(session) => session.delay,
                        None => config.untrimmed_delay(&zone.name, format).saturating_sub(trim),
                    }
                    .as_millis() as u64,
                    max_volume: config.max_volume(&zone.name),
                    missing: self.missing.contains_key(&zone.name.to_lowercase()),
                    address: zone.speaker.ip.to_string(),
                    port: zone.speaker.port,
                    uuid: zone.speaker.uuid.clone(),
                }
            })
            .collect();

        let mut notices = Vec::new();
        if let Some(text) = self.shared.config_error() {
            notices.push(Notice { code: "settings".into(), text, room: None, port: None, fix: None });
        }
        let port = self.server.as_ref().map(|s| s.local_addr().port());
        if let Some(text) = &self.server_error {
            notices.push(Notice {
                code: "stream-server".into(),
                text: format!("The stream server could not be started: {text}"),
                room: None,
                port: Some(config.network.port),
                fix: None,
            });
        }
        if let Some(port) = port.filter(|&p| p != config.network.port) {
            notices.push(Notice {
                code: "port".into(),
                text: format!(
                    "Port {} was in use, so the speakers fetch from port {port} for now. A firewall may not let that through.",
                    config.network.port
                ),
                room: None,
                port: Some(port),
                fix: None,
            });
        }
        for output in self.outputs.iter().filter(|o| o.fallback.is_some()) {
            notices.push(Notice {
                code: "fallback".into(),
                text: format!(
                    "The network to {} did not keep up with WAV, so it plays AAC for now, about 0.6 s behind. Klinke tries WAV again in a while.",
                    output.zone.name
                ),
                room: Some(output.zone.name.clone()),
                port: None,
                fix: None,
            });
        }
        for output in self.outputs.iter().filter(|o| o.lowered_at.is_some_and(|at| at.elapsed() < LOWERED_SHOWN)) {
            notices.push(Notice {
                code: "trim-lowered".into(),
                text: format!(
                    "The speaker in {} stopped right after the start, so Klinke now skips less of its buffer there; the sound arrives a little later.",
                    output.zone.name
                ),
                room: Some(output.zone.name.clone()),
                port: None,
                fix: None,
            });
        }
        for output in self.outputs.iter().filter(|o| o.starved_at.is_some_and(|at| at.elapsed() < LOWERED_SHOWN)) {
            notices.push(Notice {
                code: "pc-dropouts".into(),
                text: format!(
                    "The speaker in {} stopped because this PC was too busy to deliver the sound in time. Klinke started it again; its delay is unchanged.",
                    output.zone.name
                ),
                room: Some(output.zone.name.clone()),
                port: None,
                fix: None,
            });
        }
        for output in &self.outputs {
            if let State::Playing(session) = &output.state
                && session.warned
                && !session.connected
            {
                notices.push(Notice {
                    code: "firewall".into(),
                    text: firewall_hint(&session.label, port.unwrap_or(config.network.port), session.firewall_fix.as_deref()),
                    room: Some(session.label.clone()),
                    port,
                    fix: session.firewall_fix.clone(),
                });
            }
        }

        let phase = if !self.sound_ok {
            if self.sound_tried.is_none() { Phase::Starting } else { Phase::NoSoundServer }
        } else if self.zones.is_empty() && !self.players.any() {
            if self.searched { Phase::Searching } else { Phase::Starting }
        } else {
            Phase::Ready
        };
        let speakers: Vec<(&str, &str)> = self.zones.iter().map(|z| (z.speaker.uuid.as_str(), z.name.as_str())).collect();
        let snapshot = Snapshot {
            phase,
            rooms,
            port,
            encoding: config.encoding().describe(),
            notices,
            local_output: self.local_output.clone(),
            music_assistant: self.players.status(config, self.default_output.as_deref(), &speakers),
        };
        let mut published = lock(&self.shared.snapshot);
        if *published != snapshot {
            *published = snapshot;
        }
    }

    fn shutdown(&mut self) {
        if let Some(running) = self.calibration.take() {
            running.cancel.store(true, Ordering::SeqCst);
            let _ = running.handle.join();
        }
        if let Some(server) = &self.server {
            for output in &mut self.outputs {
                output.release(server, true);
            }
        }
        self.watch = None;
        if !self.sound_ok || !routing::server_alive() {
            for output in &mut self.outputs {
                output.sink.forget();
            }
            self.players.sound_lost();
        }
        // The outputs are removed as they drop.
        self.outputs.clear();
        self.players.clear();
        self.server = None;
    }
}

/// Everything a running stream depends on. If it differs after the settings
/// changed, the stream has to start again.
/// After a speaker ran dry with `trim`: the trim to use instead, and the
/// room value that gives it with these settings. None if the trim is not
/// the room's own or the built-in one, or there is nothing left to lower.
fn backed_off(config: &Config, format: Format, trim: Duration, source: TrimSource) -> Option<(Duration, Duration)> {
    if !matches!(source, TrimSource::Room | TrimSource::Default) || trim.is_zero() {
        return None;
    }
    let lower = trim.saturating_sub(format.trim_step());
    let margin = if config.latency.mode == DelayMode::Balanced { format.balanced_margin() } else { Duration::ZERO };
    Some((lower, lower + margin))
}

fn stream_settings(config: &Config, room: &str, coordinator: &str) -> impl PartialEq {
    (
        config.encoding.clone(),
        config.latency.clone(),
        config.network.clone(),
        config.outputs.title.clone(),
        config.volume.sync,
        config.max_volume(room),
        config.trim(None, Some(coordinator), config.encoding.format),
    )
}

fn settings_stamp() -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(Config::path()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The command that lets a speaker through this PC's firewall, if one is on.
pub fn firewall_fix(port: u16, speaker: IpAddr) -> Option<String> {
    let firewall = doctor::firewall()?;
    let mut command = doctor::firewall_command(firewall, port, doctor::subnet_of(speaker).as_deref()).join(" ");
    if firewall == doctor::Firewall::Firewalld {
        command.push_str(" && sudo firewall-cmd --reload");
    }
    Some(command)
}

pub fn firewall_hint(room: &str, port: u16, fix: Option<&str>) -> String {
    match fix {
        Some(fix) => format!(
            "{room} has not fetched the stream yet. This PC's firewall is probably keeping it out. Let the speakers in: {fix}"
        ),
        None => format!(
            "{room} has not fetched the stream yet. If a firewall is active, allow incoming TCP on port {port}, \
             and check that this PC and the speaker are on the same network."
        ),
    }
}

/// The room or group a zone is in right now. A grouped room plays through
/// its group's coordinator, and the whole group hears it.
fn current_room(zone: &Zone) -> Room {
    let rooms = topology::fetch_zone_group_state(&zone.speaker)
        .and_then(|xml| topology::parse_zone_group_state(&xml))
        .map(|groups| topology::rooms_from_groups(&groups))
        .unwrap_or_else(|e| {
            debug!("No topology from {}: {e:#}", zone.speaker.ip);
            Vec::new()
        });
    topology::room_of(&rooms, zone).cloned().unwrap_or_else(|| Room::single(zone.speaker.clone()))
}

struct RoomOutput {
    zone: Zone,
    sink: OutputSink,
    /// The output's name in the sound settings.
    description: String,
    state: State,
    retry_at: Option<Instant>,
    /// Why the room could not be started the last time it was tried.
    error: Option<String>,
    /// Take the speaker without waiting for sound, as the test sound needs;
    /// forgotten again at this time.
    claim_until: Option<Instant>,
    /// The network did not keep up with WAV: the room plays AAC until it is
    /// time to try WAV again, or the sound settings change.
    fallback: Option<Fallback>,
    /// Fallbacks lately, which make the next wait for WAV longer.
    fallbacks: u32,
    /// The speaker ran dry right after the start, and the room's trim was
    /// lowered: used until the service has saved it to the settings.
    lowered: Option<Lowered>,
    /// Started over in a row after the speaker ran dry right after the start,
    /// with or without a lower trim, and without a stream lasting since.
    backoffs: u32,
    /// When the trim was last lowered, for the panel.
    lowered_at: Option<Instant>,
    /// When the speaker last ran dry because the PC dropped sound, for the
    /// panel.
    starved_at: Option<Instant>,
    /// WAV was played, and the speaker has been released since.
    used: Option<Used>,
}

/// What a room was used for last.
struct Used {
    /// Who played it: the room, or the coordinator of its group.
    coordinator: String,
    path: String,
    until: Instant,
}

/// A trim lowered because the speaker ran dry.
struct Lowered {
    /// The room it is filed under: the coordinator's, as for any trim.
    room: String,
    format: Format,
    /// The trim to use now.
    trim: Duration,
    /// The room value that gives it with the delay mode in use.
    stored: Duration,
}

/// A room playing AAC because its network did not keep up with WAV.
struct Fallback {
    /// Before this, WAV is not considered.
    retry_at: Instant,
    /// When to check the network next.
    probe_at: Instant,
    probe: Option<JoinHandle<std::io::Result<Probe>>>,
    /// Since when WAV may come back: the network passed a check, or cannot
    /// be checked. It switches at the next quiet moment.
    ready_since: Option<Instant>,
}

impl Fallback {
    fn new(retry_at: Instant) -> Self {
        Fallback { retry_at, probe_at: retry_at, probe: None, ready_since: None }
    }

    /// Checks the network to `speaker` once it is time, and notes when a
    /// check has passed. True once WAV may come back.
    fn ready(&mut self, label: &str, speaker: IpAddr, wav: &Encoding, now: Instant) -> bool {
        if now < self.retry_at {
            return false;
        }
        if self.ready_since.is_some() {
            return true;
        }
        match self.probe.take() {
            Some(running) if !running.is_finished() => self.probe = Some(running),
            Some(done) => match done.join() {
                Ok(Ok(result)) if result.passed() => {
                    info!(
                        "{label}: the network would carry WAV again ({} of {} pings answered, {} late)",
                        result.answered, result.sent, result.late
                    );
                    self.ready_since = Some(now);
                }
                Ok(Ok(result)) => {
                    debug!("{label}: the network is still too slow for WAV ({result:?})");
                    self.probe_at = now + PROBE_EVERY;
                }
                Ok(Err(e)) => {
                    info!("{label}: cannot check the network ({e}); trying WAV again without");
                    self.ready_since = Some(now);
                }
                Err(_) => self.ready_since = Some(now),
            },
            None if now >= self.probe_at => {
                let rate = wav.bytes_per_second();
                self.probe = thread::Builder::new()
                    .name("probe".into())
                    .spawn(move || probe::run(speaker, rate, PROBE_FOR))
                    .ok();
                if self.probe.is_none() {
                    self.ready_since = Some(now);
                }
            }
            None => {}
        }
        self.ready_since.is_some()
    }
}

enum State {
    /// Nothing is playing to the output.
    Idle,
    /// An application has a stream open on the output, but there has been
    /// no sound yet. The speaker is left alone until there is something to
    /// hear: some programs keep a silent stream open for ever
    /// (speech-dispatcher does), and that must neither take the speaker away
    /// from whoever is using it nor hold it for good.
    Listening(Box<Ear>),
    Playing(Box<Session>),
    /// Someone picked another source on the speaker. It is left alone until
    /// the output has gone quiet and something new starts.
    Released { ear: Option<Box<Ear>>, quiet_since: Option<Instant> },
    /// A calibration has the room; the output waits. If the service measures
    /// by itself while a silent stream is open, it goes on listening.
    Calibrating(Option<Box<Ear>>),
}

/// The encoder recording an output, and with it the knowledge of whether
/// there is sound on it.
pub(crate) struct Ear {
    pub(crate) encoder: Encoder,
    pub(crate) broadcast: Arc<Broadcast>,
    pub(crate) encoding: Encoding,
    /// Sound from before this moment does not count as new.
    pub(crate) since: Instant,
}

impl Ear {
    pub(crate) fn start(sink: &str, encoding: Encoding, config: &Config, now: Instant) -> Result<Self> {
        let broadcast = Broadcast::new(LISTENER_QUEUE);
        let encoder = Encoder::start(sink, encoding, config.capture_block(), Arc::clone(&broadcast))?;
        debug!("Listening for sound on {sink}");
        Ok(Ear { encoder, broadcast, encoding, since: now })
    }

    /// Whether there has been sound since it started listening afresh.
    pub(crate) fn hears_something(&self) -> bool {
        self.broadcast.last_sound().is_some_and(|at| at >= self.since)
    }

    /// How long it has been silent, counted from `since` at the earliest.
    pub(crate) fn quiet_for(&self, now: Instant) -> Duration {
        let last = self.broadcast.last_sound().map_or(self.since, |at| at.max(self.since));
        now.saturating_duration_since(last)
    }

    /// Listening afresh from `now`: what was heard before no longer counts.
    pub(crate) fn afresh(mut self, now: Instant) -> Self {
        self.since = now;
        self
    }
}

struct Session {
    ear: Ear,
    /// Who plays it: the coordinator of the group the room is in.
    speaker: Speaker,
    /// The room, or the group it is in ("Küche + Bad").
    label: String,
    title: String,
    url: String,
    path: String,
    volume: Option<VolumeLink>,
    trim: Duration,
    trim_source: TrimSource,
    /// How far the speaker is behind before its buffer has been trimmed,
    /// and after.
    untrimmed_delay: Duration,
    delay: Duration,
    /// How long after the start the trim is over at the latest.
    trimmed_after: Duration,
    started: Instant,
    started_at: SystemTime,
    /// Since when no application has had an unpaused stream on the output.
    no_streams_since: Option<Instant>,
    connected: bool,
    warned: bool,
    /// What to run if a firewall keeps the speaker out; looked up when the
    /// warning is given.
    firewall_fix: Option<String>,
    away_since: Option<Instant>,
    /// When a speaker that had stopped on its own was last started again.
    restarted_at: Option<Instant>,
    /// It was stopped again right after that: someone wants it quiet.
    leave_stopped: bool,
    /// The stream's stalls counted so far, and when the recent ones were
    /// noticed.
    stalls_seen: u64,
    stalls: VecDeque<Instant>,
    /// What the recording lacked when the session started, and when the
    /// speaker last went away.
    missing_before: Duration,
    missing_when_gone: Duration,
}

/// What `RoomOutput::claim` hands over when a speaker has taken the stream.
struct Claim {
    speaker: Speaker,
    label: String,
    /// What the Sonos app shows as playing.
    title: String,
    url: String,
    path: String,
    volume: Option<VolumeLink>,
    trim: Duration,
    trim_source: TrimSource,
}

impl RoomOutput {
    fn new(zone: Zone, sink: OutputSink, description: String) -> Self {
        RoomOutput {
            zone,
            sink,
            description,
            state: State::Idle,
            retry_at: None,
            error: None,
            claim_until: None,
            fallback: None,
            fallbacks: 0,
            lowered: None,
            backoffs: 0,
            lowered_at: None,
            starved_at: None,
            used: None,
        }
    }

    /// Whether an application has an unpaused stream on the output.
    fn busy(&self, streams: &[AudioStream]) -> bool {
        streams.iter().any(|s| s.sink == self.sink.index && !s.corked)
    }

    /// Notes that `session` is over because there is nothing to play.
    fn note_use(&mut self, session: &Session, now: Instant) {
        self.used = (session.ear.encoding.format == Format::Wav && session.connected).then(|| Used {
            coordinator: session.speaker.name.clone(),
            path: session.path.clone(),
            until: now,
        });
    }

    /// What the room is sent: the settings' encoding, or AAC after a fallback.
    fn encoding(&self, config: &Config) -> Encoding {
        if self.fallback.is_some() { config.fallback_encoding() } else { config.encoding() }
    }

    /// Notes a failed start, tells the user once, and sets the next try.
    fn failed(&mut self, ctx: &Ctx, now: Instant, error: &anyhow::Error) {
        warn!("{}: could not start streaming: {error:#}", self.zone.name);
        if self.error.is_none() {
            notify(ctx.config, &format!("{} could not be started", self.zone.name), &format!("{error:#}"));
        }
        self.error = Some(format!("{error:#}"));
        self.retry_at = Some(now + RETRY_AFTER);
    }

    /// `sinks` is only passed when it was just read, so a stale volume is
    /// never sent to the speaker.
    fn update(&mut self, streams: &[AudioStream], sinks: Option<&[SinkInfo]>, ctx: &Ctx, now: Instant) {
        let busy = self.busy(streams);
        if self.fallback.as_ref().is_some_and(|f| now >= f.retry_at) && !matches!(self.state, State::Playing(_) | State::Calibrating(_)) {
            // Not playing: whatever plays next starts with WAV. An ear that
            // records AAC is let go, so a new one records WAV.
            info!("{}: trying WAV again", self.zone.name);
            self.fallback = None;
            self.state = match std::mem::replace(&mut self.state, State::Idle) {
                State::Released { quiet_since, .. } => State::Released { ear: None, quiet_since },
                State::Listening(_) => State::Idle,
                other => other,
            };
        }
        if self.claim_until.is_some_and(|until| now >= until) {
            self.claim_until = None;
        }
        let may_try = self.retry_at.is_none_or(|at| now >= at);
        self.state = match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle if busy && may_try => match Ear::start(&self.sink.name, self.encoding(ctx.config), ctx.config, now) {
                Ok(ear) => State::Listening(Box::new(ear)),
                Err(e) => {
                    self.failed(ctx, now, &e);
                    State::Idle
                }
            },
            State::Idle => {
                if !busy {
                    // Nothing wants the room any more, so there is nothing to report.
                    self.error = None;
                    self.retry_at = None;
                }
                State::Idle
            }
            State::Listening(mut ear) => {
                if !busy {
                    self.error = None;
                    self.retry_at = None;
                    State::Idle
                } else if !ear.encoder.is_running() {
                    warn!("{}: the encoder stopped; trying again shortly", self.zone.name);
                    self.error = Some("ffmpeg stopped unexpectedly".to_string());
                    self.retry_at = Some(now + RETRY_AFTER);
                    State::Idle
                } else if may_try && (ear.hears_something() || self.claim_until.is_some()) {
                    match self.claim(&ear, ctx) {
                        Ok(claim) => {
                            self.error = None;
                            self.claim_until = None;
                            self.used = None;
                            State::Playing(Box::new(Session::new((*ear).afresh(now), claim, ctx.config, now)))
                        }
                        Err(e) => {
                            self.failed(ctx, now, &e);
                            State::Listening(ear)
                        }
                    }
                } else {
                    State::Listening(ear)
                }
            }
            State::Released { ear, quiet_since } => self.released(ear, quiet_since, busy, ctx, now),
            State::Calibrating(ear) => State::Calibrating(ear),
            State::Playing(mut session) => {
                if let Some(volume) = &mut session.volume {
                    if let Some(info) = sinks.and_then(|s| s.iter().find(|s| s.index == self.sink.index)) {
                        volume.sink_changed(info);
                    }
                    volume.poll(now);
                }
                session.no_streams_since = if busy { None } else { Some(session.no_streams_since.unwrap_or(now)) };
                self.supervise(session, ctx, now)
            }
        };
    }

    /// Someone picked another source on the speaker. Once the output has been
    /// quiet for a moment, whatever plays next may have the speaker again.
    fn released(&mut self, ear: Option<Box<Ear>>, quiet_since: Option<Instant>, busy: bool, ctx: &Ctx, now: Instant) -> State {
        if !busy {
            // No stream is open: go by that, as there is nothing to listen to.
            let since = quiet_since.unwrap_or(now);
            return if now.duration_since(since) >= YIELD_QUIET {
                State::Idle
            } else {
                State::Released { ear: None, quiet_since: Some(since) }
            };
        }
        // A stream is open; whether it is quiet is for the ear to say.
        let mut ear = ear;
        let alive = ear.as_mut().is_some_and(|ear| ear.encoder.is_running());
        let ear = match ear {
            Some(ear) if alive => ear,
            _ => match Ear::start(&self.sink.name, self.encoding(ctx.config), ctx.config, now) {
                Ok(ear) => Box::new(ear),
                Err(e) => {
                    debug!("{}: cannot listen for sound: {e:#}", self.zone.name);
                    return State::Released { ear: None, quiet_since: None };
                }
            },
        };
        if self.claim_until.is_some() || ear.quiet_for(now) >= YIELD_QUIET {
            State::Listening(Box::new((*ear).afresh(now)))
        } else {
            State::Released { ear: Some(ear), quiet_since: None }
        }
    }

    fn supervise(&mut self, mut session: Box<Session>, ctx: &Ctx, now: Instant) -> State {
        // The speaker is still playing what it has buffered when the output
        // goes quiet, so the end of a sound must not be cut off. Early on,
        // before the trim, that buffer is the whole start-up buffer.
        let trimmed = now.duration_since(session.started) >= session.trimmed_after;
        let idle = ctx.config.idle() + if trimmed { session.delay } else { session.untrimmed_delay };
        if session.no_streams_since.is_some_and(|since| now.duration_since(since) >= idle) {
            info!("{}: nothing playing any more; releasing the speaker", session.label);
            self.backoffs = 0;
            self.note_use(&session, now);
            self.end(*session, ctx.server, true);
            return State::Idle;
        }
        if !session.ear.encoder.is_running() {
            warn!("{}: the encoder stopped; trying again shortly", session.label);
            self.end(*session, ctx.server, true);
            self.error = Some("ffmpeg stopped unexpectedly".to_string());
            self.retry_at = Some(now + RETRY_AFTER);
            return State::Idle;
        }
        // A stream is still open, but nothing has come out of it for a
        // while: give the speaker back, and keep listening for sound.
        if session.ear.quiet_for(now) >= idle {
            info!("{}: silent for a while; releasing the speaker until there is sound again", session.label);
            self.backoffs = 0;
            self.note_use(&session, now);
            let ear = self.unplug(*session, ctx.server, true);
            return State::Listening(Box::new(ear.afresh(now)));
        }
        if ctx.server.client_count(&session.path) > 0 {
            session.connected = true;
            session.away_since = None;
        } else if !session.connected {
            if !session.warned && now.duration_since(session.started) > FETCH_GRACE {
                session.warned = true;
                let port = ctx.server.local_addr().port();
                session.firewall_fix = firewall_fix(port, session.speaker.ip);
                let hint = firewall_hint(&session.label, port, session.firewall_fix.as_deref());
                warn!("{hint}");
                notify(ctx.config, &format!("{} stays silent", session.label), &hint);
            }
        } else {
            // The speaker was listening and has gone. It normally comes back
            // within a second or two.
            if session.away_since.is_none() {
                session.missing_when_gone = session.ear.broadcast.missing();
                debug!(
                    "{} went away; {} ms of sound missing since the start",
                    session.label,
                    session.missing_when_gone.saturating_sub(session.missing_before).as_millis()
                );
            }
            let since = *session.away_since.get_or_insert(now);
            if now.duration_since(since) >= AWAY_GRACE {
                session.away_since = Some(now);
                if !control::plays(&session.speaker, &session.path) {
                    info!("{} has switched to another source; leaving it alone", session.label);
                    let ear = self.unplug(*session, ctx.server, false);
                    return State::Released { ear: Some(Box::new(ear)), quiet_since: None };
                }
                if self.revive(&mut session, ctx, now) {
                    return match session.starved() {
                        Some(lost) => self.start_over(*session, lost, ctx, now),
                        None => self.back_off(*session, ctx, now),
                    };
                }
            }
        }
        if self.falls_behind(&mut session, ctx, now) {
            return self.fall_back(*session, ctx, now);
        }
        let wav = ctx.config.encoding();
        if let Some(fallback) = &mut self.fallback
            && fallback.ready(&session.label, session.speaker.ip, &wav, now)
            && fallback.ready_since.is_some_and(|since| {
                session.ear.quiet_for(now) >= SWITCH_QUIET || now >= since + SWITCH_ANYWAY
            })
        {
            info!("{}: trying WAV again", session.label);
            self.fallback = None;
            return self.switch(*session, ctx, now);
        }
        if self.fallbacks > 0
            && session.ear.encoding.format == Format::Wav
            && session.stalls.is_empty()
            && now.duration_since(session.started) >= FALLBACK_FORGIVEN
        {
            debug!("{}: WAV has kept up for a while", session.label);
            self.fallbacks = 0;
        }
        if self.backoffs > 0 && now.duration_since(session.started) >= EARLY_STOP {
            self.backoffs = 0;
        }
        State::Playing(session)
    }

    /// Whether a WAV stream has fallen behind so often lately that the
    /// network to the speaker evidently does not keep up.
    fn falls_behind(&self, session: &mut Session, ctx: &Ctx, now: Instant) -> bool {
        let stalls = ctx.server.stalls(&session.path);
        while session.stalls_seen < stalls {
            session.stalls_seen += 1;
            session.stalls.push_back(now);
        }
        while session.stalls.front().is_some_and(|&at| now.duration_since(at) > FALLBACK_WINDOW) {
            session.stalls.pop_front();
        }
        ctx.config.encoding.fallback
            && session.ear.encoding.format == Format::Wav
            && session.stalls.len() >= FALLBACK_STALLS
    }

    /// Plays the room as AAC for a while, which needs a fraction of WAV's
    /// bandwidth and has more buffer.
    fn fall_back(&mut self, session: Session, ctx: &Ctx, now: Instant) -> State {
        self.fallbacks += 1;
        let wait = fallback_retry(self.fallbacks);
        let label = &session.label;
        warn!(
            "{label}: the network does not keep up with WAV; switching to AAC, and checking for WAV again in {} min",
            wait.as_secs().div_ceil(60)
        );
        notify(
            ctx.config,
            &format!("{label} switched to AAC"),
            "The network did not keep up with WAV, so the sound now arrives about 0.6 s late instead of 0.2 s. Klinke tries WAV again in a while.",
        );
        self.fallback = Some(Fallback::new(now + wait));
        self.switch(session, ctx, now)
    }

    /// The speaker ran out of buffer right after the start: the trim was too
    /// deep for it. Lowers it a step, has the service save that for the
    /// room, and starts the speaker again.
    fn back_off(&mut self, session: Session, ctx: &Ctx, now: Instant) -> State {
        let format = session.ear.encoding.format;
        let Some((trim, stored)) = backed_off(ctx.config, format, session.trim, session.trim_source) else {
            return State::Playing(Box::new(session));
        };
        self.backoffs += 1;
        let label = &session.label;
        let delay = session.untrimmed_delay.saturating_sub(trim);
        warn!(
            "{label}: the speaker stopped soon after the start, so the trim was too deep for it; trimming {} ms instead of {} ms from now on",
            trim.as_millis(),
            session.trim.as_millis()
        );
        notify(
            ctx.config,
            &format!("{label}: a little more delay"),
            &format!(
                "The speaker stopped right after the start, so Klinke now skips less of its buffer. The sound arrives about {:.1} s late.",
                delay.as_secs_f64()
            ),
        );
        self.lowered = Some(Lowered { room: session.speaker.name.clone(), format, trim, stored });
        self.lowered_at = Some(now);
        self.switch(session, ctx, now)
    }

    /// The speaker ran out of buffer right after the start because the PC
    /// dropped sound. The trim is not to blame and stays; a new session
    /// fills the buffer again.
    fn start_over(&mut self, session: Session, lost: Duration, ctx: &Ctx, now: Instant) -> State {
        self.backoffs += 1;
        let label = &session.label;
        warn!(
            "{label}: the speaker stopped because this PC dropped {} ms of sound; starting it again with the same trim",
            lost.as_millis()
        );
        // Once per run of them: the sound breaking off says the rest.
        if self.backoffs == 1 {
            notify(
                ctx.config,
                &format!("{label}: this PC drops sound"),
                "It is too busy to deliver the sound in time, so the speaker ran dry. Klinke starts it again.",
            );
        }
        self.starved_at = Some(now);
        self.switch(session, ctx, now)
    }

    /// Ends the session and starts a new one in the room's current encoding.
    fn switch(&mut self, session: Session, ctx: &Ctx, now: Instant) -> State {
        // The speaker is pointed at the new stream right away, so it is not stopped.
        self.end(session, ctx.server, false);
        let ear = match Ear::start(&self.sink.name, self.encoding(ctx.config), ctx.config, now) {
            Ok(ear) => ear,
            Err(e) => {
                self.failed(ctx, now, &e);
                return State::Idle;
            }
        };
        match self.claim(&ear, ctx) {
            Ok(claim) => State::Playing(Box::new(Session::new(ear, claim, ctx.config, now))),
            Err(e) => {
                self.failed(ctx, now, &e);
                State::Listening(Box::new(ear))
            }
        }
    }

    /// The speaker still has our stream selected but is not fetching it. If
    /// it stopped by itself while there is sound to play, start it again.
    ///
    /// A speaker stops by itself when its buffer runs dry, which a trimmed
    /// buffer does sooner or later: the PC's clock and the speaker's are
    /// never quite the same. It also stops when someone presses stop. The
    /// two look alike, so it is started again once; if it is stopped again
    /// within a minute, that was a person, and it is left alone until
    /// something new plays.
    ///
    /// Within a few minutes of the start, though, either the PC dropped sound
    /// or the trim was simply too deep for this speaker: then this says so,
    /// and the caller starts over, in the second case with a lower trim.
    fn revive(&self, session: &mut Session, ctx: &Ctx, now: Instant) -> bool {
        let sound_lately = session.ear.quiet_for(now) < Duration::from_secs(3);
        if session.leave_stopped || !sound_lately {
            return false;
        }
        match control::transport_state(&session.speaker).as_deref() {
            Ok("STOPPED") => {}
            // Paused by someone, or busy connecting: not ours to touch.
            Ok(state) => {
                debug!("{} is {state}; waiting for it", session.label);
                return false;
            }
            Err(e) => {
                debug!("{}: could not ask what it is doing: {e:#}", session.label);
                return false;
            }
        }
        if now.duration_since(session.started) < EARLY_STOP
            && self.backoffs < BACKOFF_LIMIT
            && (session.starved().is_some()
                || backed_off(ctx.config, session.ear.encoding.format, session.trim, session.trim_source).is_some())
        {
            return true;
        }
        if session.restarted_at.is_some_and(|at| now.duration_since(at) < AGAIN_MEANS_STOP) {
            info!("{} was stopped again; leaving it alone until something new plays", session.label);
            session.leave_stopped = true;
            return false;
        }
        info!("{} has stopped although there is sound to play; starting it again", session.label);
        session.restarted_at = Some(now);
        let format = session.ear.encoding.format;
        if let Err(e) = control::set_uri_and_play(&session.speaker, &session.url, format, &session.title) {
            warn!("{}: could not start it again: {e:#}", session.label);
        }
        false
    }

    /// Has the room's speaker, or its group's, take the stream.
    fn claim(&self, ear: &Ear, ctx: &Ctx) -> Result<Claim> {
        let config = ctx.config;
        let room = current_room(&self.zone);
        let (speaker, label) = (room.coordinator, room.name);

        let encoding = ear.encoding;
        let (trim, trim_source) = config.trim(None, Some(&speaker.name), encoding.format);
        let (trim, trim_source) = match &self.lowered {
            Some(lowered) if lowered.format == encoding.format && lowered.trim < trim => (lowered.trim, TrimSource::Room),
            _ => (trim, trim_source),
        };
        let local = match config.fixed_address() {
            Some(address) => IpAddr::V4(address),
            None => net::local_ip_for(speaker.ip)?,
        };
        let plan = TrimPlan::new(trim, config.silence_wait());
        let path = ctx.server.add_stream(encoding, plan, Arc::clone(&ear.broadcast));
        let url = ctx.server.url(&path, local);
        let title = config.title(&net::hostname());
        if let Err(e) = control::set_uri_and_play(&speaker, &url, encoding.format, &title) {
            ctx.server.remove_stream(&path);
            return Err(e);
        }
        info!("{label}: streaming ({}, trimming {} ms)", encoding.describe(), trim.as_millis());
        let volume = config
            .volume
            .sync
            .then(|| VolumeLink::start(&self.sink.name, speaker.clone(), config.max_volume(&self.zone.name)));
        Ok(Claim { speaker, label, title, url, path, volume, trim, trim_source })
    }

    /// Takes the stream away from the speaker and returns the ear, which
    /// goes on recording the output.
    fn unplug(&self, session: Session, server: &StreamServer, stop_speaker: bool) -> Ear {
        if stop_speaker {
            control::stop_if_playing(&session.speaker, &session.path, &session.label);
        }
        server.remove_stream(&session.path);
        session.ear
    }

    fn end(&self, session: Session, server: &StreamServer, stop_speaker: bool) {
        let mut ear = self.unplug(session, server, stop_speaker);
        ear.encoder.stop();
    }

    /// Ends the stream and stops listening. A calibration keeps the room.
    fn release(&mut self, server: &StreamServer, stop_speaker: bool) {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Playing(session) => self.end(*session, server, stop_speaker),
            State::Calibrating(ear) => self.state = State::Calibrating(ear),
            // Dropping the ear stops its encoder.
            State::Idle | State::Listening(_) | State::Released { .. } => {}
        }
    }

    /// Stops listening with the old settings; a room that has been released
    /// stays so.
    fn listen_afresh(&mut self) {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Released { quiet_since, .. } => self.state = State::Released { ear: None, quiet_since },
            State::Listening(_) => {}
            State::Calibrating(_) => self.state = State::Calibrating(None),
            other => self.state = other,
        }
    }
}

impl Session {
    fn new(ear: Ear, claim: Claim, config: &Config, now: Instant) -> Self {
        let format = ear.encoding.format;
        let missing = ear.broadcast.missing();
        let untrimmed_delay = config.untrimmed_delay(&claim.speaker.name, format);
        Session {
            ear,
            speaker: claim.speaker,
            label: claim.label,
            title: claim.title,
            url: claim.url,
            path: claim.path,
            volume: claim.volume,
            trim: claim.trim,
            trim_source: claim.trim_source,
            untrimmed_delay,
            delay: untrimmed_delay.saturating_sub(claim.trim),
            // The trim starts once the speaker surely plays, waits for
            // silence at most so long, and skipping live audio takes as long
            // as the audio skipped.
            trimmed_after: settle_time(format) + config.silence_wait() + claim.trim + Duration::from_secs(1),
            started: now,
            started_at: SystemTime::now(),
            no_streams_since: None,
            connected: false,
            warned: false,
            firewall_fix: None,
            away_since: None,
            restarted_at: None,
            leave_stopped: false,
            stalls_seen: 0,
            stalls: VecDeque::new(),
            missing_before: missing,
            missing_when_gone: missing,
        }
    }

    /// How much sound the PC dropped between the start of the session and
    /// the moment the speaker went away, if that was enough to blame it for
    /// the speaker running dry.
    fn starved(&self) -> Option<Duration> {
        dropped(self.ear.encoding.format, self.missing_before, self.missing_when_gone, self.ear.broadcast.missing())
    }
}

/// How much sound the recording lost during a session, if it matters: the
/// speaker never refills its buffer, so whatever is missing comes out of it.
/// From a trim step on, that is more than a lower trim would give back.
///
/// What is lacking is measured when the speaker goes away and again `later`,
/// as sound that was only late at that moment has arrived by then.
fn dropped(format: Format, before: Duration, gone: Duration, later: Duration) -> Option<Duration> {
    let lost = gone.min(later).saturating_sub(before);
    (!lost.is_zero() && lost >= format.trim_step()).then_some(lost)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str, last: u8) -> Zone {
        Zone {
            name: name.into(),
            uuids: vec![format!("RINCON_{last}")],
            speaker: Speaker {
                name: name.into(),
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, last)),
                port: 1400,
                uuid: format!("RINCON_{last}"),
            },
        }
    }

    fn names(zones: &[Zone]) -> Vec<&str> {
        zones.iter().map(|z| z.name.as_str()).collect()
    }

    #[test]
    fn output_names_are_stable_ascii() {
        assert_eq!(sink_name("Küche"), "klinke-kueche");
        assert_eq!(sink_name("Arbeitszimmer"), "klinke-arbeitszimmer");
        assert_eq!(sink_name("Living Room (TV)"), "klinke-living-room-tv");
        assert_eq!(sink_name("Straße"), "klinke-strasse");
        assert_eq!(sink_name("  "), "klinke-room");
    }

    #[test]
    fn duplicate_names_get_a_number() {
        let mut taken = Vec::new();
        for (room, expected) in [("Bad", "klinke-bad"), ("bad", "klinke-bad-2"), ("BAD", "klinke-bad-3")] {
            let name = unique(sink_name(room), &taken);
            assert_eq!(name, expected);
            taken.push(name);
        }
    }

    #[test]
    fn a_room_that_does_not_answer_stays_for_a_few_searches() {
        let mut missing = HashMap::new();
        let all = vec![zone("Bad", 1), zone("Küche", 2)];
        let known = merge_zones(Vec::new(), all.clone(), &mut missing);
        assert_eq!(names(&known), ["Bad", "Küche"]);

        // Küche misses two searches and is kept, at its last known address.
        let known = merge_zones(known, vec![zone("Bad", 1)], &mut missing);
        let known = merge_zones(known, vec![zone("Bad", 1)], &mut missing);
        assert_eq!(names(&known), ["Bad", "Küche"]);
        assert_eq!(missing.get("küche"), Some(&2));

        // It answers again, from a new address, and counts as present.
        let known = merge_zones(known, vec![zone("Bad", 1), zone("küche", 9)], &mut missing);
        assert!(missing.is_empty());
        assert_eq!(known[1].speaker.ip.to_string(), "192.168.1.9");

        // Three misses in a row and it is gone.
        let mut known = known;
        for _ in 0..MISSING_SEARCHES {
            known = merge_zones(known, vec![zone("Bad", 1)], &mut missing);
        }
        assert_eq!(names(&known), ["Bad"]);
        assert!(missing.is_empty());

        // A new room appears, sorted in.
        let known = merge_zones(known, vec![zone("Bad", 1), zone("Arbeitszimmer", 3)], &mut missing);
        assert_eq!(names(&known), ["Arbeitszimmer", "Bad"]);
    }

    #[test]
    fn snapshots_survive_json() {
        let snapshot = Snapshot {
            phase: Phase::NoSoundServer,
            rooms: vec![RoomStatus {
                name: "Küche".into(),
                enabled: true,
                state: RoomState::Connecting,
                sink: Some("klinke-kueche".into()),
                output: Some("Küche (Sonos)".into()),
                is_default: true,
                group: Some("Küche + Bad".into()),
                error: None,
                playing_since: Some(1_800_000_000),
                trim_ms: 275,
                trim_source: "room".into(),
                base_trim_ms: 275,
                delay_ms: 250,
                max_volume: 60,
                missing: false,
                address: "192.168.1.5".into(),
                port: 1400,
                uuid: "RINCON_1".into(),
            }],
            port: Some(8000),
            encoding: "WAV PCM 48 kHz".into(),
            notices: vec![Notice {
                code: "firewall".into(),
                text: "x".into(),
                room: Some("Küche".into()),
                port: Some(8000),
                fix: Some("sudo ufw allow 8000/tcp".into()),
            }],
            local_output: Some(LocalOutput { name: "alsa".into(), description: "Speakers".into() }),
            music_assistant: Some(MusicAssistantStatus { connected: false, problem: Some(Problem::new("token", "x")), players: Vec::new() }),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("\"phase\":\"no-sound-server\""), "{json}");
        assert!(json.contains("\"state\":\"connecting\""), "{json}");
        assert_eq!(serde_json::from_str::<Snapshot>(&json).unwrap(), snapshot);
        assert_eq!(snapshot.rooms[0].player().unwrap().url("/x"), "http://192.168.1.5:1400/x");
    }

    #[test]
    fn a_speaker_that_ran_dry_gets_less_trimmed() {
        let mut config = Config::default();
        config.latency.mode = DelayMode::Low;

        // Without a value of its own a room is not trimmed: nothing to lower.
        let (trim, source) = config.trim(None, Some("Schlafzimmer"), Format::Wav);
        assert_eq!((trim, source), (Duration::ZERO, TrimSource::Default));
        assert!(backed_off(&config, Format::Wav, trim, source).is_none());

        // 300 ms becomes 250 ms, saved as such.
        config.room_mut("Schlafzimmer").set_trim(Format::Wav, Some(Duration::from_millis(300)));
        let (trim, source) = config.trim(None, Some("Schlafzimmer"), Format::Wav);
        let (lower, stored) = backed_off(&config, Format::Wav, trim, source).unwrap();
        assert_eq!((lower, stored), (Duration::from_millis(250), Duration::from_millis(250)));
        config.room_mut("Schlafzimmer").set_trim(Format::Wav, Some(stored));
        assert_eq!(config.trim(None, Some("schlafzimmer"), Format::Wav), (lower, TrimSource::Room));

        // AAC goes down in bigger steps, and nothing goes below zero.
        let aac = backed_off(&config, Format::Aac, Duration::from_millis(100), TrimSource::Room).unwrap();
        assert_eq!(aac.0, Duration::ZERO);
        assert!(backed_off(&config, Format::Wav, Duration::ZERO, TrimSource::Room).is_none());

        // A trim from the command line or the fixed setting is the user's: left alone.
        for source in [TrimSource::Flag, TrimSource::Fixed, TrimSource::Off, TrimSource::Unsupported] {
            assert!(backed_off(&config, Format::Wav, Duration::from_millis(300), source).is_none());
        }

        // "balanced" takes its margin off the room value, so the saved value
        // keeps that margin and gives the lowered trim.
        config.latency.mode = DelayMode::Balanced;
        config.room_mut("Küche").set_trim(Format::Wav, Some(Duration::from_millis(300)));
        let (trim, source) = config.trim(None, Some("Küche"), Format::Wav);
        let (lower, stored) = backed_off(&config, Format::Wav, trim, source).unwrap();
        config.room_mut("Küche").set_trim(Format::Wav, Some(stored));
        assert_eq!(config.trim(None, Some("Küche"), Format::Wav), (lower, TrimSource::Room));
        assert_eq!(lower, trim - Duration::from_millis(50));
    }

    #[test]
    fn sound_the_pc_dropped_is_told_from_a_trim_too_deep() {
        let ms = Duration::from_millis;
        // Nothing missing, or less than a step: the trim is to blame.
        assert_eq!(dropped(Format::Wav, ms(0), ms(0), ms(0)), None);
        assert_eq!(dropped(Format::Wav, ms(0), ms(49), ms(49)), None);
        assert_eq!(dropped(Format::Wav, ms(0), ms(200), ms(200)), Some(ms(200)));
        // What was lost before the session never reached this speaker.
        assert_eq!(dropped(Format::Wav, ms(180), ms(200), ms(200)), None);
        // Late when the speaker went away, but it arrived.
        assert_eq!(dropped(Format::Wav, ms(0), ms(300), ms(5)), None);
        // Lost only after the speaker had gone.
        assert_eq!(dropped(Format::Wav, ms(0), ms(5), ms(300)), None);
        // AAC has the bigger step.
        assert_eq!(dropped(Format::Aac, ms(0), ms(200), ms(200)), None);
        assert_eq!(dropped(Format::Aac, ms(0), ms(250), ms(250)), Some(ms(250)));
        assert_eq!(dropped(Format::Mp3, ms(0), ms(0), ms(0)), None);
    }

    #[test]
    fn settings_reach_the_service_through_shared() {
        let service = Service::new(Config::default(), Some("broken".into()), Vec::new());
        let shared = service.shared();
        assert_eq!(shared.config_error().as_deref(), Some("broken"));
        assert_eq!(shared.snapshot().phase, Phase::Starting);
        shared.command(Command::Rescan);
        assert!(matches!(service.receiver.try_recv(), Ok(Msg::Command(Command::Rescan))));
        assert!(shared.calibration().is_none());
    }
}
