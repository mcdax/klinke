//! The chosen Music Assistant players as sound outputs.
//!
//! An output here lives like a room's in `speakers`: it listens while an
//! application has a stream open, takes the player once there is sound, and
//! leaves it alone when someone picks something else there. What differs is
//! the way to the speaker: the sound goes to an input of ours at Music
//! Assistant (`source`), which is told over its API to play that input.
//!
//! The API can take seconds to answer, so the service's loop never waits for
//! it. Each output has a worker that does its calls in order, and one poller
//! reads all players' names and volumes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use super::api::{self, Api, Player, Problem};
use super::source::{Source, Status};
use super::{Identity, secret};
use crate::audio::routing::{self, AudioStream, OutputSink, ROOM_SINK_PREFIX, SinkInfo};
use crate::audio::tone;
use crate::config::{Config, config_dir};
use crate::live::{self, Live, Way};
use crate::speakers::{self, Command, Ear, Msg, RETRY_AFTER, RoomState, Shared, TEST_SOUND_CLAIM, YIELD_QUIET};
use crate::volume::{SpeakerControl, VolumeLink};

/// How far a player is behind the PC: half a second of buffer on both sides,
/// and a little for the way.
const DELAY: Duration = Duration::from_millis(1150);
/// How often the players are read: while one of them is playing, and else.
const POLL_PLAYING: Duration = Duration::from_secs(3);
const POLL_IDLE: Duration = Duration::from_secs(20);
/// Music Assistant takes a moment to report a volume it was told to set.
const LEVEL_SETTLES: Duration = Duration::from_secs(4);
/// How long there may be no connection before a player counts as failed.
const CONNECT_GRACE: Duration = Duration::from_secs(10);
/// How long a player may take from being told to play until it does.
const START_GRACE: Duration = Duration::from_secs(20);
/// A stream that has ended may start again at once, as it does when players
/// are grouped. After this long it was a person, or another source.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// A connection lost this soon after a stop was the reason for the stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
/// A lost connection may come back this much later. Music Assistant itself
/// waits a minute for the sound to go on.
const LOST_GRACE: Duration = Duration::from_secs(20);
/// How long the end of the service waits for a player to be stopped.
const LAST_CALLS: Duration = Duration::from_secs(2);

/// What the panel and `klinke status` show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicAssistantStatus {
    /// Its list of players has been read.
    pub connected: bool,
    pub problem: Option<Problem>,
    pub players: Vec<PlayerStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerStatus {
    pub id: String,
    pub name: String,
    /// The name with what tells it from others of the same name.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub via: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub maker: Option<String>,
    /// The Sonos room that is this same speaker, if there is one: it can be
    /// played directly, which is much quicker.
    #[serde(default)]
    pub room: Option<String>,
    /// Offered as a sound output, according to the settings.
    pub enabled: bool,
    pub state: RoomState,
    pub sink: Option<String>,
    pub output: Option<String>,
    pub is_default: bool,
    pub error: Option<String>,
    pub playing_since: Option<u64>,
    pub delay_ms: u64,
    /// Music Assistant cannot reach it now, or does not know it any more.
    pub missing: bool,
    pub group: bool,
    pub volume: Option<u8>,
    pub muted: bool,
}

/// A player's name, with something added if others have the same one: how it
/// is reached, or else what it is, or else a piece of its id.
fn label(player: &Player, all: &[Player]) -> String {
    let twins: Vec<&Player> = all.iter().filter(|p| p.id != player.id && speakers::same_name(&p.name, &player.name)).collect();
    if twins.is_empty() {
        return player.name.clone();
    }
    let telling = |what: fn(&Player) -> &Option<String>| {
        what(player).clone().filter(|_| twins.iter().all(|twin| what(twin) != what(player)))
    };
    let mark = telling(|p| &p.via).or_else(|| telling(|p| &p.model)).unwrap_or_else(|| {
        let letters: Vec<char> = player.id.chars().filter(|c| c.is_alphanumeric()).collect();
        letters[letters.len().saturating_sub(4)..].iter().collect()
    });
    format!("{} · {mark}", player.name)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The connection to one Music Assistant.
struct Link {
    api: Api,
    /// Where it takes sound, `host:port`.
    sendspin: String,
    /// Its players as last read, and why they could not be, if so.
    known: Vec<Player>,
    connected: bool,
    problem: Option<Problem>,
    /// Asks the poller to read the players now; it ends when this is gone.
    poll: Sender<()>,
    playing: Arc<AtomicBool>,
}

impl Link {
    fn new(shared: &Arc<Shared>, api: Api, sendspin: String) -> Self {
        let (poll, asked) = mpsc::channel();
        let playing = Arc::new(AtomicBool::new(false));
        spawn_poller(Arc::clone(shared), api.clone(), asked, Arc::clone(&playing));
        Link { api, sendspin, known: Vec::new(), connected: false, problem: None, poll, playing }
    }
}

fn spawn_poller(shared: Arc<Shared>, api: Api, asked: Receiver<()>, playing: Arc<AtomicBool>) {
    let poll = move || {
        loop {
            let result = api.players().map_err(|e| Problem::of(&e));
            let read = Instant::now();
            if !shared.send(Msg::Players { api: api.clone(), result }) {
                return;
            }
            loop {
                let pause = if playing.load(Ordering::SeqCst) { POLL_PLAYING } else { POLL_IDLE };
                match asked.recv_timeout(Duration::from_millis(500)) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Timeout) if read.elapsed() >= pause => break,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            while asked.try_recv().is_ok() {}
        }
    };
    if let Err(e) = thread::Builder::new().name("ma-players".into()).spawn(poll) {
        warn!("Could not start asking Music Assistant for its players: {e}");
    }
}

/// All there is to Music Assistant in the service.
pub struct Players {
    shared: Arc<Shared>,
    /// The rooms named on the command line, which limit the players too.
    only: Vec<String>,
    link: Option<Link>,
    /// Why there is no link although there is an address.
    unusable: Option<Problem>,
    outputs: Vec<PlayerOutput>,
    /// Every player seen so far. It outlives the link, so that players keep
    /// their names while the settings hold a wrong token, say.
    seen: HashMap<String, Player>,
    /// Players whose output could not be created, and when to try again.
    errors: HashMap<String, String>,
    retry_at: Option<Instant>,
}

impl Players {
    pub fn new(shared: Arc<Shared>, only: Vec<String>) -> Self {
        Players { shared, only, link: None, unusable: None, outputs: Vec::new(), seen: HashMap::new(), errors: HashMap::new(), retry_at: None }
    }

    /// The names of the outputs' sinks.
    pub fn sinks(&self) -> impl Iterator<Item = String> {
        self.outputs.iter().map(|o| o.sink.name.clone())
    }

    pub fn any(&self) -> bool {
        !self.outputs.is_empty()
    }

    /// Follows changed settings, except for which players are offered.
    pub fn configure(&mut self, old: &Config, config: &Config) {
        let settings = &config.music_assistant;
        let server = settings.server();
        self.unusable = (server.is_none() && !settings.address.trim().is_empty())
            .then(|| Problem::new("no-token", "The access token for Music Assistant is missing"));
        let server = server.map(|(base, sendspin)| (Api::new(base, settings.token.clone()), sendspin));
        let same = match (&self.link, &server) {
            (Some(link), Some((api, sendspin))) => link.api == *api && link.sendspin == *sendspin,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.clear();
            self.errors.clear();
            self.link = server.map(|(api, sendspin)| Link::new(&self.shared, api, sendspin));
        }
        let listening_differs = old.encoding != config.encoding || old.latency != config.latency;
        for output in &mut self.outputs {
            if listening_differs || old.volume != config.volume {
                // Starts again at once, if there is sound.
                output.release();
            }
            output.retry_at = None;
        }
    }

    /// The poller has an answer.
    pub fn answered(&mut self, api: &Api, result: Result<Vec<Player>, Problem>) {
        let Some(link) = self.link.as_mut().filter(|link| link.api == *api) else {
            return;
        };
        match result {
            Ok(players) => {
                if !link.connected {
                    let names: Vec<&str> = players.iter().map(|p| p.name.as_str()).collect();
                    info!("Music Assistant's players: {}", names.join(", "));
                }
                self.seen.extend(players.iter().map(|p| (p.id.clone(), p.clone())));
                (link.known, link.connected, link.problem) = (players, true, None);
            }
            Err(e) => {
                if link.problem.as_ref() != Some(&e) {
                    warn!("{e}");
                }
                (link.connected, link.problem) = (false, Some(e));
            }
        }
        for output in &mut self.outputs {
            match link.known.iter().find(|p| p.id == output.player.id) {
                Some(player) => output.heard_of(player),
                None => output.player.available = false,
            }
        }
    }

    pub fn poll(&self) {
        if let Some(link) = &self.link {
            let _ = link.poll.send(());
        }
    }

    fn offered(&self, player: &Player, config: &Config) -> bool {
        config.music_assistant.players.contains(&player.id)
            && (self.only.is_empty() || self.only.iter().any(|name| speakers::same_name(name, &player.name)))
    }

    pub fn wants_sync(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| now >= at)
    }

    /// Creates and removes outputs until there is one for each chosen player.
    /// `taken` are the names other outputs have.
    pub fn sync(&mut self, config: &Config, mut taken: Vec<String>, now: Instant) {
        self.retry_at = None;
        let mut index = 0;
        while index < self.outputs.len() {
            let output = &self.outputs[index];
            let playing = matches!(output.state, State::Playing(_));
            let known = self.link.as_ref().map_or(&[][..], |link| &link.known);
            // When the other one of the same name goes away, this one keeps
            // the name it has, and with it its place in the sound settings.
            let wanted = match label(&output.player, known) {
                plain if plain == output.player.name && output.name == plain => output.label.clone(),
                label => label,
            };
            let renamed = config.music_assistant.name.replace("{room}", &wanted) != output.description;
            // The names are only known once Music Assistant has answered, so
            // an output stays while it does not.
            if !self.offered(&output.player, config)
                || output.sample_rate != config.encoding.sample_rate
                || (renamed && !playing)
            {
                let mut output = self.outputs.remove(index);
                output.release();
                info!("Removed the output {}", output.description);
            } else {
                index += 1;
            }
        }
        let Some(link) = &self.link else {
            return;
        };
        self.errors.retain(|id, _| config.music_assistant.players.contains(id));
        let wanted: Vec<Player> = link
            .known
            .iter()
            .filter(|p| self.offered(p, config) && !self.outputs.iter().any(|o| o.player.id == p.id))
            .cloned()
            .collect();
        taken.extend(self.sinks());
        for player in wanted {
            let label = label(&player, &link.known);
            let slug = speakers::sink_name(&label);
            let name = format!("{ROOM_SINK_PREFIX}ma-{}", slug.strip_prefix(ROOM_SINK_PREFIX).unwrap_or(&slug));
            let name = speakers::unique(name, &taken);
            match PlayerOutput::new(&self.shared, link, &player, label, &name, config) {
                Ok(output) => {
                    info!("{} is available as a sound output", output.description);
                    self.errors.remove(&player.id);
                    taken.push(name);
                    self.outputs.push(output);
                }
                Err(e) => {
                    warn!("Could not create the output for {}: {e:#}", player.name);
                    self.errors.insert(player.id.clone(), format!("{e:#}"));
                    self.retry_at = Some(now + RETRY_AFTER);
                }
            }
        }
        self.outputs.sort_by_key(|o| o.player.name.to_lowercase());
    }

    /// `sinks` is only passed when it was just read.
    pub fn update(&mut self, streams: &[AudioStream], sinks: Option<&[SinkInfo]>, config: &Config, now: Instant) {
        for output in &mut self.outputs {
            output.update(streams, sinks, config, now);
        }
        if let Some(link) = &self.link {
            let playing = self.outputs.iter().any(|o| matches!(o.state, State::Playing(_)));
            if playing && !link.playing.load(Ordering::SeqCst) {
                let _ = link.poll.send(());
            }
            link.playing.store(playing, Ordering::SeqCst);
        }
    }

    pub fn test_sound(&mut self, id: &str, now: Instant) {
        let Some(output) = self.outputs.iter_mut().find(|o| o.player.id == id) else {
            warn!("Cannot play the test sound: that player is not offered as an output");
            return;
        };
        info!("Playing the test sound on {}", output.player.name);
        output.claim_until = Some(now + TEST_SOUND_CLAIM);
        let (sink, rate) = (output.sink.name.clone(), output.sample_rate);
        let _ = thread::Builder::new().name("test-sound".into()).spawn(move || {
            if let Err(e) = routing::play(&sink, rate, &tone::chime(rate, tone::LEAD_IN)) {
                warn!("Could not play the test sound: {e:#}");
            }
        });
    }

    /// The panel has set a player's volume or mute.
    pub fn level_set(&mut self, id: &str, volume: Option<u8>, muted: Option<bool>) {
        if let Some(player) = self.link.as_mut().and_then(|l| l.known.iter_mut().find(|p| p.id == id)) {
            player.volume = volume.or(player.volume);
            player.muted = muted.unwrap_or(player.muted);
        }
        if let Some(output) = self.outputs.iter().find(|o| o.player.id == id) {
            lock(&output.level).note(volume, muted);
        }
    }

    /// Stops what plays and removes all outputs.
    pub fn clear(&mut self) {
        for output in &mut self.outputs {
            output.release();
        }
        self.outputs.clear();
    }

    /// The same when the sound server, and the outputs with it, are gone.
    pub fn sound_lost(&mut self) {
        for output in &mut self.outputs {
            output.sink.forget();
        }
        self.clear();
    }

    /// The numbers behind the outputs that are playing.
    pub fn live(&self, config: &Config, now: Instant) -> impl Iterator<Item = Live> {
        self.outputs.iter().filter_map(move |output| {
            let State::Playing(session) = &output.state else { return None };
            let encoding = session.ear.encoding;
            let mut sent = output.source.sent();
            sent.delay_ms = live::ms(DELAY);
            Some(Live {
                sink: output.sink.name.clone(),
                running_ms: live::ms(now.saturating_duration_since(session.started)),
                encoding: encoding.describe(),
                sample_rate: encoding.sample_rate,
                nominal_kbps: encoding.bytes_per_second() * 8 / 1000,
                block_ms: live::ms(config.capture_block()),
                missing_ms: live::ms(session.ear.broadcast.missing().saturating_sub(session.missing_before)),
                way: Way::MusicAssistant(sent),
            })
        })
    }

    /// `rooms` are the ids and names of the Sonos rooms.
    pub fn status(&self, config: &Config, default_output: Option<&str>, rooms: &[(&str, &str)]) -> Option<MusicAssistantStatus> {
        if config.music_assistant.address.trim().is_empty() {
            return None;
        }
        let Some(link) = &self.link else {
            return Some(MusicAssistantStatus { connected: false, problem: self.unusable.clone(), players: Vec::new() });
        };
        // Chosen players that Music Assistant does not name now, whether it
        // is off or has lost them, stay visible, so they can be deselected.
        let gone = config.music_assistant.players.iter().filter(|id| !link.known.iter().any(|p| p.id == **id)).map(|id| {
            let seen = self.seen.get(id);
            Player {
                id: id.clone(),
                name: seen.map_or(id, |p| &p.name).clone(),
                available: false,
                group: seen.is_some_and(|p| p.group),
                volume: None,
                muted: false,
                via: seen.and_then(|p| p.via.clone()),
                model: seen.and_then(|p| p.model.clone()),
                maker: seen.and_then(|p| p.maker.clone()),
            }
        });
        let players = link.known.iter().cloned().chain(gone).map(|player| {
            let output = self.outputs.iter().find(|o| o.player.id == player.id);
            let enabled = self.offered(&player, config) || config.music_assistant.players.contains(&player.id);
            let failure = output.and_then(PlayerOutput::error).or_else(|| self.errors.get(&player.id).cloned());
            let session = output.and_then(|o| match &o.state {
                State::Playing(session) => Some(session),
                _ => None,
            });
            let state = match output.map(|o| &o.state) {
                None if !enabled => RoomState::Disabled,
                Some(State::Playing(session)) if session.connected => RoomState::Playing,
                Some(State::Playing(_)) => RoomState::Connecting,
                Some(State::Released { .. }) => RoomState::Released,
                _ if failure.is_some() => RoomState::Error,
                _ if output.is_some_and(|o| o.waiting_since.is_some()) => RoomState::Connecting,
                _ => RoomState::Idle,
            };
            let level = output.map(|o| *lock(&o.level));
            PlayerStatus {
                enabled,
                state,
                sink: output.map(|o| o.sink.name.clone()),
                output: output.map(|o| o.description.clone()),
                is_default: output.is_some_and(|o| default_output == Some(o.sink.name.as_str())),
                error: failure,
                playing_since: session.map(|s| speakers::unix_seconds(s.started_at)),
                delay_ms: DELAY.as_millis() as u64,
                missing: !player.available,
                group: player.group,
                volume: level.map_or(player.volume, |l| l.volume),
                muted: level.map_or(player.muted, |l| l.muted),
                label: output.map_or_else(|| label(&player, &link.known), |o| o.label.clone()),
                room: rooms.iter().find(|(id, _)| *id == player.id).map(|(_, name)| name.to_string()),
                via: player.via,
                model: player.model,
                maker: player.maker,
                id: player.id,
                name: player.name,
            }
        });
        Some(MusicAssistantStatus { connected: link.connected, problem: link.problem.clone(), players: players.collect() })
    }
}

/// A player's volume, as last read or set.
#[derive(Clone, Copy, Debug, Default)]
struct Level {
    volume: Option<u8>,
    muted: bool,
    group: bool,
    /// Set by us at this time: what is read right after may be older.
    set_at: Option<Instant>,
    /// Still to be passed on to the player.
    send_volume: Option<u8>,
    send_mute: Option<bool>,
}

impl Level {
    fn note(&mut self, volume: Option<u8>, muted: Option<bool>) {
        self.volume = volume.or(self.volume);
        self.muted = muted.unwrap_or(self.muted);
        self.set_at = Some(Instant::now());
    }

    fn read(&mut self, player: &Player) {
        self.group = player.group;
        if self.set_at.is_none_or(|at| at.elapsed() >= LEVEL_SETTLES) {
            (self.volume, self.muted) = (player.volume, player.muted);
        }
    }
}

/// The player's side of a `VolumeLink`.
struct PlayerVolume {
    name: String,
    level: Arc<Mutex<Level>>,
    jobs: Sender<Job>,
}

impl PlayerVolume {
    fn change(&self, change: impl FnOnce(&mut Level)) -> Result<()> {
        change(&mut lock(&self.level));
        self.jobs.send(Job::Level).map_err(|_| anyhow!("the player's worker has ended"))
    }
}

impl SpeakerControl for PlayerVolume {
    fn name(&self) -> &str {
        &self.name
    }

    fn read(&self) -> Result<(u8, bool)> {
        let level = lock(&self.level);
        Ok((level.volume.context("Music Assistant does not say")?, level.muted))
    }

    fn set_volume(&self, volume: u8) -> Result<()> {
        self.change(|level| {
            level.note(Some(volume), None);
            level.send_volume = Some(volume);
        })
    }

    fn set_mute(&self, muted: bool) -> Result<()> {
        self.change(|level| {
            level.note(None, Some(muted));
            level.send_mute = Some(muted);
        })
    }
}

enum Job {
    /// Have our input let in.
    Approve(Sender<Result<()>>),
    /// Have the player play our input.
    Play(Sender<Result<()>>),
    Stop,
    /// Pass on what `Level` holds for the player. A slider sends many of
    /// these; the first takes the newest value, and the rest find nothing.
    Level,
}

/// Does an output's API calls, one after the other.
struct Worker {
    jobs: Option<Sender<Job>>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn start(shared: Arc<Shared>, api: Api, player: Player, input: String, level: Arc<Mutex<Level>>) -> Result<Self> {
        let (jobs, todo) = mpsc::channel();
        let work = move || {
            for job in todo {
                match job {
                    Job::Approve(answer) => {
                        let _ = answer.send(api.approve_input(&input));
                        shared.send(Msg::Wake);
                    }
                    Job::Play(answer) => {
                        let result = api.play_input(&player.id, &input).or_else(|e| {
                            debug!("{}: {e:#}; asking once more", player.name);
                            thread::sleep(Duration::from_millis(500));
                            api.play_input(&player.id, &input)
                        });
                        if result.is_err() {
                            // The player may have gone away since they were read.
                            shared.send(Msg::Command(Command::ReadPlayers));
                        }
                        let _ = answer.send(result);
                        shared.send(Msg::Wake);
                    }
                    Job::Stop => {
                        if let Err(e) = api.stop(&player.id) {
                            warn!("Could not stop {}: {e:#}", player.name);
                        }
                    }
                    Job::Level => {
                        let (group, volume, muted) = {
                            let mut level = lock(&level);
                            (level.group, level.send_volume.take(), level.send_mute.take())
                        };
                        let volume = volume.map_or(Ok(()), |v| api.set_volume(&player.id, group, v));
                        let muted = muted.map_or(Ok(()), |m| api.set_mute(&player.id, group, m));
                        if let Err(e) = volume.and(muted) {
                            warn!("Could not set the volume of {}: {e:#}", player.name);
                        }
                    }
                }
            }
        };
        let thread = thread::Builder::new().name("ma-calls".into()).spawn(work).context("cannot start a thread")?;
        Ok(Worker { jobs: Some(jobs), thread })
    }

    fn jobs(&self) -> &Sender<Job> {
        self.jobs.as_ref().expect("taken only when dropped")
    }

    fn ask(&self, job: impl FnOnce(Sender<Result<()>>) -> Job) -> Receiver<Result<()>> {
        let (answer, answered) = mpsc::channel();
        let _ = self.jobs().send(job(answer));
        answered
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.jobs = None;
        // The player should still be stopped when the service ends.
        let deadline = Instant::now() + LAST_CALLS;
        while !self.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

enum State {
    Idle,
    Listening(Box<Ear>),
    Playing(Box<Session>),
    /// Someone picked something else on the player, or stopped it.
    Released { ear: Option<Box<Ear>>, since: Instant, quiet_since: Option<Instant> },
}

struct Session {
    ear: Ear,
    started: Instant,
    started_at: SystemTime,
    /// The answer to `Job::Play`, until it is there.
    answer: Option<Receiver<Result<()>>>,
    /// Music Assistant has asked for the sound.
    connected: bool,
    /// How many streams of this input it had ended when it last ran.
    stops: u64,
    /// Since when it has not been running.
    gone_since: Option<Instant>,
    no_streams_since: Option<Instant>,
    volume: Option<VolumeLink<PlayerVolume>>,
    /// What the recording lacked when the session started.
    missing_before: Duration,
}

struct PlayerOutput {
    player: Player,
    /// The player's name when the output was made, and that with what told
    /// it from others then.
    name: String,
    label: String,
    sink: OutputSink,
    sample_rate: u32,
    description: String,
    state: State,
    level: Arc<Mutex<Level>>,
    source: Source,
    worker: Worker,
    /// Why the player could not be started the last time it was tried.
    error: Option<String>,
    retry_at: Option<Instant>,
    claim_until: Option<Instant>,
    /// Since when there has been sound, but no connection.
    waiting_since: Option<Instant>,
    /// The answer to `Job::Approve`, until it is there, and the next try.
    approval: Option<Receiver<Result<()>>>,
    approve_at: Option<Instant>,
    approve_error: Option<String>,
}

impl PlayerOutput {
    fn new(shared: &Arc<Shared>, link: &Link, player: &Player, label: String, sink: &str, config: &Config) -> Result<Self> {
        let sample_rate = config.encoding.sample_rate;
        let description = config.music_assistant.name.replace("{room}", &label);
        let identity = Identity::derive(&secret(&config_dir())?, &player.id)?;
        let sink = OutputSink::create(sink, &description, sample_rate)?;
        let source = Source::start(link.sendspin.clone(), &format!("Klinke: {label}"), identity, sample_rate)?;
        let mut level = Level::default();
        level.read(player);
        let level = Arc::new(Mutex::new(level));
        let worker =
            Worker::start(Arc::clone(shared), link.api.clone(), player.clone(), source.id().to_string(), Arc::clone(&level))?;
        Ok(PlayerOutput {
            player: player.clone(),
            name: player.name.clone(),
            label,
            sink,
            sample_rate,
            description,
            state: State::Idle,
            level,
            source,
            worker,
            error: None,
            retry_at: None,
            claim_until: None,
            waiting_since: None,
            approval: None,
            approve_at: None,
            approve_error: None,
        })
    }

    fn heard_of(&mut self, player: &Player) {
        if player.available && !self.player.available {
            // Whatever is waiting for it need not wait any longer.
            self.error = None;
            self.retry_at = None;
        }
        self.player = player.clone();
        lock(&self.level).read(player);
    }

    fn error(&self) -> Option<String> {
        self.error.clone().or_else(|| self.approve_error.clone())
    }

    fn failed(&mut self, config: &Config, now: Instant, reason: String) {
        let name = &self.player.name;
        warn!("{name}: could not start streaming: {reason}");
        if self.error.is_none() {
            speakers::notify(config, &format!("{name} could not be started"), &reason);
        }
        self.error = Some(reason);
        self.retry_at = Some(now + RETRY_AFTER);
    }

    /// Nothing wants the player any more, so there is nothing to report.
    fn calm(&mut self) {
        self.error = None;
        self.retry_at = None;
        self.waiting_since = None;
    }

    /// Gets our input let in, before there is anything to play.
    fn follow_input(&mut self, now: Instant) {
        match self.approval.as_ref().map(Receiver::try_recv) {
            Some(Ok(result)) => {
                self.approval = None;
                self.approve_error = result.err().map(|e| format!("{e:#}"));
                match &self.approve_error {
                    Some(e) => warn!("{}: {e}", self.player.name),
                    None => debug!("{}: Music Assistant has let our input in", self.player.name),
                }
            }
            Some(Err(TryRecvError::Disconnected)) => self.approval = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        match self.source.status() {
            Status::Unapproved if self.approval.is_none() && self.approve_at.is_none_or(|at| now >= at) => {
                self.approval = Some(self.worker.ask(Job::Approve));
                self.approve_at = Some(now + RETRY_AFTER);
            }
            Status::Ready | Status::Streaming => {
                self.approve_error = None;
                self.approve_at = None;
                if self.waiting_since.take().is_some() {
                    self.retry_at = None;
                }
            }
            Status::Unapproved | Status::Connecting(_) => {}
        }
    }

    fn listen(&self, config: &Config, now: Instant) -> Result<Ear> {
        Ear::start(&self.sink.name, config.plain_encoding(), config, now)
    }

    fn update(&mut self, streams: &[AudioStream], sinks: Option<&[SinkInfo]>, config: &Config, now: Instant) {
        self.follow_input(now);
        let busy = streams.iter().any(|s| s.sink == self.sink.index && !s.corked);
        if self.claim_until.is_some_and(|until| now >= until) {
            self.claim_until = None;
        }
        let may_try = self.retry_at.is_none_or(|at| now >= at);
        self.state = match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle if busy && may_try => match self.listen(config, now) {
                Ok(ear) => State::Listening(Box::new(ear)),
                Err(e) => {
                    self.failed(config, now, format!("{e:#}"));
                    State::Idle
                }
            },
            State::Idle => {
                if !busy {
                    self.calm();
                }
                State::Idle
            }
            State::Listening(mut ear) => {
                if !busy {
                    self.calm();
                    State::Idle
                } else if !ear.encoder.is_running() {
                    self.encoder_stopped(now)
                } else if may_try && (ear.hears_something() || self.claim_until.is_some()) {
                    self.claim(ear, config, now)
                } else {
                    State::Listening(ear)
                }
            }
            State::Playing(mut session) => {
                if let Some(volume) = &mut session.volume {
                    if let Some(info) = sinks.and_then(|s| s.iter().find(|s| s.index == self.sink.index)) {
                        volume.sink_changed(info);
                    }
                    volume.poll(now);
                }
                session.no_streams_since = if busy { None } else { Some(session.no_streams_since.unwrap_or(now)) };
                self.supervise(session, config, now)
            }
            State::Released { ear, since, quiet_since } => self.released(ear, since, quiet_since, busy, config, now),
        };
    }

    fn encoder_stopped(&mut self, now: Instant) -> State {
        warn!("{}: the encoder stopped; trying again shortly", self.player.name);
        self.error = Some("ffmpeg stopped unexpectedly".to_string());
        self.retry_at = Some(now + RETRY_AFTER);
        State::Idle
    }

    /// Has the player play our input.
    fn claim(&mut self, ear: Box<Ear>, config: &Config, now: Instant) -> State {
        if !self.player.available {
            self.failed(config, now, format!("{:#}", api::away()));
            return State::Listening(ear);
        }
        let reason = match self.source.status() {
            Status::Ready | Status::Streaming => None,
            Status::Connecting(None) => Some("Music Assistant has not answered yet".to_string()),
            Status::Connecting(Some(error)) => Some(error),
            Status::Unapproved => Some(self.approve_error.clone().unwrap_or_else(|| "Music Assistant has not let Klinke in yet".into())),
        };
        if let Some(reason) = reason {
            // It connects again by itself; this is only about telling.
            if now.duration_since(*self.waiting_since.get_or_insert(now)) >= CONNECT_GRACE {
                self.failed(config, now, reason);
            }
            return State::Listening(ear);
        }
        info!("{}: streaming through Music Assistant", self.player.name);
        self.source.play(&ear.broadcast);
        let answer = self.worker.ask(Job::Play);
        self.error = None;
        self.claim_until = None;
        let readable = lock(&self.level).volume.is_some();
        let volume = (config.volume.sync && readable).then(|| {
            let player = PlayerVolume {
                name: self.player.name.clone(),
                level: Arc::clone(&self.level),
                jobs: self.worker.jobs().clone(),
            };
            VolumeLink::start(&self.sink.name, player, config.volume.max)
        });
        State::Playing(Box::new(Session {
            missing_before: ear.broadcast.missing(),
            ear: ear.afresh(now),
            started: now,
            started_at: SystemTime::now(),
            answer: Some(answer),
            connected: false,
            stops: self.source.stops(),
            gone_since: None,
            no_streams_since: None,
            volume,
        }))
    }

    fn supervise(&mut self, mut session: Box<Session>, config: &Config, now: Instant) -> State {
        // The player still has the last second to play when the output goes quiet.
        let idle = config.idle() + DELAY;
        let name = self.player.name.clone();
        if session.no_streams_since.is_some_and(|since| now.duration_since(since) >= idle) {
            info!("{name}: nothing playing any more; releasing the player");
            self.leave(*session);
            return State::Idle;
        }
        if !session.ear.encoder.is_running() {
            self.leave(*session);
            return self.encoder_stopped(now);
        }
        if session.ear.quiet_for(now) >= idle {
            info!("{name}: silent for a while; releasing the player until there is sound again");
            return State::Listening(Box::new(self.leave(*session).afresh(now)));
        }
        if let Some(Ok(result)) = session.answer.as_ref().map(Receiver::try_recv) {
            session.answer = None;
            if let Err(e) = result {
                return self.give_up(*session, config, now, format!("{e:#}"));
            }
        }
        let status = self.source.status();
        if status == Status::Streaming {
            session.connected = true;
            session.gone_since = None;
            session.stops = self.source.stops();
            return State::Playing(session);
        }
        if !session.connected {
            if now.duration_since(session.started) < START_GRACE {
                return State::Playing(session);
            }
            return self.give_up(*session, config, now, "Music Assistant did not start playing".to_string());
        }
        let gone = now.duration_since(*session.gone_since.get_or_insert(now));
        if self.source.stops() > session.stops && gone >= STOP_GRACE {
            info!("{name} was stopped or plays something else now; leaving it alone");
            let ear = self.leave(*session);
            return State::Released { ear: Some(Box::new(ear)), since: now, quiet_since: None };
        }
        if gone >= LOST_GRACE {
            return self.give_up(*session, config, now, "the connection to Music Assistant was lost".to_string());
        }
        State::Playing(session)
    }

    fn give_up(&mut self, session: Session, config: &Config, now: Instant, reason: String) -> State {
        let ear = self.leave(session);
        self.failed(config, now, reason);
        State::Listening(Box::new(ear))
    }

    /// As for a room: once the output has been quiet for a moment, whatever
    /// plays next may have the player again.
    fn released(
        &mut self,
        ear: Option<Box<Ear>>,
        since: Instant,
        quiet_since: Option<Instant>,
        busy: bool,
        config: &Config,
        now: Instant,
    ) -> State {
        if !busy {
            let quiet = quiet_since.unwrap_or(now);
            return if now.duration_since(quiet) >= YIELD_QUIET {
                State::Idle
            } else {
                State::Released { ear: None, since, quiet_since: Some(quiet) }
            };
        }
        // When Music Assistant shuts down, it ends the streams first and the
        // connection right after. Nobody stopped the player then.
        let shut_down = matches!(self.source.status(), Status::Connecting(Some(_))) && now.duration_since(since) < SHUTDOWN_GRACE;
        let mut ear = ear;
        let alive = ear.as_mut().is_some_and(|ear| ear.encoder.is_running());
        let ear = match ear {
            Some(ear) if alive => ear,
            _ => match self.listen(config, now) {
                Ok(ear) => Box::new(ear),
                Err(e) => {
                    debug!("{}: cannot listen for sound: {e:#}", self.player.name);
                    return State::Released { ear: None, since, quiet_since: None };
                }
            },
        };
        if shut_down {
            info!("{}: Music Assistant went away; playing on once it is back", self.player.name);
        }
        if shut_down || self.claim_until.is_some() || ear.quiet_for(now) >= YIELD_QUIET {
            State::Listening(Box::new(ear.afresh(now)))
        } else {
            State::Released { ear: Some(ear), since, quiet_since: None }
        }
    }

    /// Ends the stream. The player is only stopped if it is ours to stop.
    fn leave(&mut self, session: Session) -> Ear {
        if self.source.status() == Status::Streaming {
            let _ = self.worker.jobs().send(Job::Stop);
        }
        self.source.silence();
        session.ear
    }

    fn release(&mut self) {
        self.waiting_since = None;
        if let State::Playing(session) = std::mem::replace(&mut self.state, State::Idle) {
            self.leave(*session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(volume: u8, muted: bool) -> Player {
        Player { id: "p".into(), name: "Küche".into(), available: true, group: false, volume: Some(volume), muted, via: None, model: None, maker: None }
    }

    #[test]
    fn players_of_the_same_name_are_told_apart() {
        let named = |id: &str, name: &str, via: Option<&str>, model: Option<&str>| Player {
            id: id.into(),
            name: name.into(),
            via: via.map(Into::into),
            model: model.map(Into::into),
            ..player(30, false)
        };
        let labels = |players: &[Player]| players.iter().map(|p| label(p, players)).collect::<Vec<_>>();
        let (old, new) = (named("a.old", "Satellite", Some("Home Assistant"), None), named("up12", "satellite", Some("Sendspin"), None));
        assert_eq!(labels(&[old.clone(), new, named("k", "Küche", None, None)]), ["Satellite · Home Assistant", "satellite · Sendspin", "Küche"]);
        let same_way = named("b", "Satellite", Some("Home Assistant"), Some("Voice PE"));
        assert_eq!(labels(&[old.clone(), same_way]), ["Satellite · aold", "Satellite · Voice PE"]);
        let nothing_known = named("media_player.satellite_2", "Satellite", None, None);
        assert_eq!(labels(&[old, nothing_known]), ["Satellite · Home Assistant", "Satellite · ite2"]);
    }

    #[test]
    fn a_volume_just_set_is_not_undone_by_an_older_reading() {
        let mut level = Level::default();
        level.read(&player(30, false));
        assert_eq!((level.volume, level.muted), (Some(30), false));
        level.note(Some(45), None);
        level.read(&player(30, false));
        assert_eq!(level.volume, Some(45));
        level.set_at = Instant::now().checked_sub(LEVEL_SETTLES);
        level.read(&player(20, true));
        assert_eq!((level.volume, level.muted), (Some(20), true));
    }

    #[test]
    fn a_moving_slider_leaves_only_the_newest_volume_to_send() {
        let (jobs, todo) = mpsc::channel();
        let level = Arc::new(Mutex::new(Level::default()));
        let volume = PlayerVolume { name: "Küche".into(), level: Arc::clone(&level), jobs };
        assert!(volume.read().is_err(), "nothing known yet");
        for v in 10..20 {
            volume.set_volume(v).unwrap();
        }
        assert_eq!(todo.try_iter().count(), 10);
        assert_eq!(lock(&level).send_volume, Some(19));
        assert_eq!(volume.read().unwrap(), (19, false));
    }
}
