//! One input at Music Assistant: a connection of the Sendspin protocol that
//! sends the sound of one of our outputs.
//!
//! Music Assistant decides when sound flows. Told to play this input on a
//! player, it sends `start`, and we stream until it sends `stop` or the
//! output takes its sound back. The connection stays open in between, so a
//! start takes no time.

use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use super::clock::{Measurement, TimeFilter};
use super::noise::{self, Identity, Keys};
use crate::live::{self, Sent};
use crate::server::{Broadcast, Chunk};

const ROLE: &str = "source@v1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// How long an idle connection waits for a message before it looks whether
/// there is something else to do.
const IDLE_WAIT: Duration = Duration::from_millis(200);
const STREAM_WAIT: Duration = Duration::from_millis(10);
const FIRST_RETRY: Duration = Duration::from_millis(500);
const LAST_RETRY: Duration = Duration::from_secs(15);
/// The clock exchange keeps messages coming; without any the link is dead.
const SILENT_LINK: Duration = Duration::from_secs(20);
/// Sound goes out in pieces of this many milliseconds.
const PIECE_MS: usize = 20;
/// Stereo, 16 bits.
const FRAME: usize = 4;
/// How much sound from before `start` is sent along. Music Assistant collects
/// more than this before it plays, so it adds no delay.
const BACKLOG: Duration = Duration::from_millis(400);
/// With the network stuck for longer than this, sound is dropped.
const MAX_BLOCKED: Duration = Duration::from_millis(500);
const BURST_EVERY: Duration = Duration::from_secs(8);
const BURST_RETRY: Duration = Duration::from_secs(1);
const BURST_LENGTH: u32 = 8;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not connected, and why, once an attempt has failed.
    Connecting(Option<String>),
    /// Music Assistant's owner has not let this input in yet.
    Unapproved,
    Ready,
    Streaming,
}

/// The sound to send once Music Assistant asks for it.
struct Offer {
    broadcast: Arc<Broadcast>,
    /// Subscribed when the offer was made, for the sound until `start`.
    /// `None` once taken.
    sound: Option<Receiver<Chunk>>,
}

struct State {
    status: Status,
    offer: Option<Offer>,
    /// How often Music Assistant has ended a running stream.
    stops: u64,
    /// The two ends of the connection: Music Assistant's and ours.
    ends: Option<(IpAddr, IpAddr)>,
    round_trip: Option<Duration>,
    /// What has been sent since the sound was offered.
    traffic: Traffic,
}

#[derive(Clone, Copy, Default)]
struct Traffic {
    sent: u64,
    waiting: Duration,
    most: Duration,
    dropped: Duration,
    blocked: Option<Instant>,
    starts: u64,
}

struct Shared {
    state: Mutex<State>,
    quit: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn quitting(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }
}

pub struct Source {
    id: String,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Source {
    /// Connects to `server` (`host:port`) in the background, and stays
    /// connected. The sound offered later has `sample_rate`.
    pub fn start(server: String, name: &str, identity: Identity, sample_rate: u32) -> Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: Status::Connecting(None),
                offer: None,
                stops: 0,
                ends: None,
                round_trip: None,
                traffic: Traffic::default(),
            }),
            quit: AtomicBool::new(false),
        });
        let id = identity.id();
        let peer = Peer { server, name: shorten(name, 64).to_string(), identity, sample_rate };
        let inner = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("ma-input".into())
            .spawn(move || keep_connected(&peer, &inner))
            .context("cannot start a thread")?;
        Ok(Source { id, shared, thread: Some(thread) })
    }

    /// What Music Assistant calls this input.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn status(&self) -> Status {
        self.shared.lock().status.clone()
    }

    pub fn stops(&self) -> u64 {
        self.shared.lock().stops
    }

    /// Offers sound: 16-bit stereo. It flows once Music Assistant asks for
    /// it, starting with what is recorded from now on.
    pub fn play(&self, broadcast: &Arc<Broadcast>) {
        let sound = Some(broadcast.subscribe_counted().0);
        let mut state = self.shared.lock();
        state.offer = Some(Offer { broadcast: Arc::clone(broadcast), sound });
        state.traffic = Traffic::default();
    }

    /// What has gone through this input, for the panel's expert view.
    pub fn sent(&self) -> Sent {
        let state = self.shared.lock();
        let traffic = &state.traffic;
        Sent {
            state: match state.status {
                Status::Connecting(_) => "connecting",
                Status::Unapproved => "unapproved",
                Status::Ready => "ready",
                Status::Streaming => "streaming",
            }
            .to_string(),
            server: state.ends.map(|(server, _)| server),
            local: state.ends.map(|(_, local)| local),
            sent_bytes: traffic.sent,
            waiting_ms: live::ms(traffic.waiting),
            waiting_most_ms: live::ms(traffic.most),
            dropped_ms: live::ms(traffic.dropped),
            blocked_ms: traffic.blocked.map_or(0, |since| live::ms(since.elapsed())),
            round_trip_us: state.round_trip.map(|r| r.as_micros() as u64),
            starts: traffic.starts,
            delay_ms: 0,
        }
    }

    /// Takes the sound back, which ends a running stream.
    pub fn silence(&self) {
        self.shared.lock().offer = None;
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::SeqCst);
        // Time to say goodbye, but not to wait for a server that is gone.
        let deadline = Instant::now() + Duration::from_millis(500);
        while let Some(thread) = &self.thread {
            if thread.is_finished() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// At most `max` bytes of `text`.
fn shorten(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

struct Peer {
    server: String,
    name: String,
    identity: Identity,
    sample_rate: u32,
}

fn keep_connected(peer: &Peer, shared: &Shared) {
    let mut wait = FIRST_RETRY;
    while !shared.quitting() {
        let mut welcome = false;
        let result = Connection::open(peer, shared).and_then(|mut connection| {
            let result = connection.serve();
            welcome = connection.welcome;
            result
        });
        let error = match result {
            Ok(()) => return,
            Err(e) => format!("{e:#}"),
        };
        if welcome {
            info!("{}: lost the connection to Music Assistant: {error}", peer.name);
            wait = FIRST_RETRY;
        } else {
            debug!("{}: cannot connect to Music Assistant: {error}", peer.name);
        }
        shared.lock().status = Status::Connecting(Some(error));
        let until = Instant::now() + wait;
        while Instant::now() < until && !shared.quitting() {
            thread::sleep(Duration::from_millis(50));
        }
        wait = (wait * 2).min(LAST_RETRY);
    }
}

/// When each piece of sound was recorded. Counted in samples, because the
/// arrival of the sound is uneven, and kept close to the real time.
struct Timeline {
    rate: f64,
    /// When frame 0 was recorded, in microseconds.
    base: f64,
    /// Frames sent so far.
    sent: u64,
    /// The least the sound has been late since `since`.
    floor: f64,
    since: i64,
}

impl Timeline {
    const WINDOW: i64 = 1_000_000;
    /// Sound that is late by this for a whole window is not late: something
    /// before it is missing.
    const MISSING: f64 = 20_000.0;
    const EARLY: f64 = -60_000.0;

    /// `waiting` frames have arrived by `now`, the last one just then.
    fn new(rate: u32, waiting: usize, now: i64) -> Self {
        let rate = f64::from(rate);
        let base = now as f64 - waiting as f64 * 1e6 / rate;
        Timeline { rate, base, sent: 0, floor: f64::INFINITY, since: now }
    }

    fn time_of(&self, frame: u64) -> f64 {
        self.base + frame as f64 * 1e6 / self.rate
    }

    /// Notes that sound has just arrived, with `waiting` frames not yet sent.
    fn arrived(&mut self, waiting: usize, now: i64) {
        let late = now as f64 - self.time_of(self.sent + waiting as u64);
        if late < Self::EARLY {
            self.base += late;
            (self.floor, self.since) = (f64::INFINITY, now);
            return;
        }
        self.floor = self.floor.min(late);
        if now - self.since >= Self::WINDOW {
            self.base += if self.floor > Self::MISSING { self.floor } else { self.floor / 4.0 };
            (self.floor, self.since) = (f64::INFINITY, now);
        }
    }

    /// When the next `frames` to be sent were recorded.
    fn send(&mut self, frames: usize) -> i64 {
        let time = self.time_of(self.sent);
        self.sent += frames as u64;
        time.round() as i64
    }
}

struct Stream {
    /// `None` when the recording has ended; the output may bring another.
    sound: Option<Receiver<Chunk>>,
    waiting: Vec<u8>,
    timeline: Timeline,
}

/// A run of clock exchanges, of which only the best one counts.
struct Burst {
    left: u32,
    /// When the open request was sent, by the connection's clock.
    asked: i64,
    best: Option<Measurement>,
}

struct Connection<'a> {
    peer: &'a Peer,
    shared: &'a Shared,
    socket: WebSocket<TcpStream>,
    keys: Keys,
    epoch: Instant,
    clock: TimeFilter,
    burst: Option<Burst>,
    next_burst: Instant,
    last_message: Instant,
    /// Since when the network has not taken what we send.
    blocked: Option<Instant>,
    /// Start of a message that comes in several fragments.
    partial: Option<Vec<u8>>,
    /// The server has said what we may do, and so accepted us.
    welcome: bool,
    /// Between a change of keys and the activation after it, nothing may be
    /// sent.
    renewing: bool,
    active: bool,
    playback: bool,
    /// The signal we last reported.
    reported: Option<bool>,
    stream: Option<Stream>,
}

impl<'a> Connection<'a> {
    fn open(peer: &'a Peer, shared: &'a Shared) -> Result<Self> {
        let address = peer
            .server
            .to_socket_addrs()
            .with_context(|| format!("cannot find {}", peer.server))?
            .find(|a| a.is_ipv4())
            .with_context(|| format!("{} has no IPv4 address", peer.server))?;
        let tcp = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
            .with_context(|| format!("cannot reach {}", peer.server))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let (mut socket, _) = tungstenite::client(format!("ws://{}/sendspin", peer.server), tcp)
            .map_err(|e| anyhow!("{} does not speak Sendspin: {e}", peer.server))?;

        let hello = noise::client_init(&peer.identity);
        socket.send(Message::text(hello.as_str())).context("cannot send")?;
        let init = read_text(&mut socket)?;
        let offer = read_text(&mut socket)?;
        let offer = payload(&offer, "noise/handshake")?;
        let data = offer["data"].as_str().context("the handshake is empty")?;
        let (answer, keys) = noise::accept(&peer.identity, &hello, &init, data)?;
        let answer = json!({ "type": "noise/handshake", "payload": { "data": answer } }).to_string();
        socket.send(Message::text(answer)).context("cannot send")?;

        let tcp = socket.get_ref();
        tcp.set_read_timeout(Some(IDLE_WAIT))?;
        tcp.set_write_timeout(Some(MAX_BLOCKED))?;
        let ends = tcp.peer_addr().ok().zip(tcp.local_addr().ok());
        shared.lock().ends = ends.map(|(server, local)| (server.ip(), local.ip()));
        let now = Instant::now();
        Ok(Connection {
            peer,
            shared,
            socket,
            keys,
            epoch: now,
            clock: TimeFilter::default(),
            burst: None,
            next_burst: now,
            last_message: now,
            blocked: None,
            partial: None,
            welcome: false,
            renewing: false,
            active: false,
            playback: false,
            reported: None,
            stream: None,
        })
    }

    fn now(&self) -> i64 {
        self.epoch.elapsed().as_micros() as i64 + 1
    }

    /// Runs until we quit (`Ok`) or the connection breaks.
    fn serve(&mut self) -> Result<()> {
        loop {
            if self.shared.quitting() {
                self.end_stream()?;
                if !self.renewing {
                    self.send("client/goodbye", json!({ "reason": "shutdown" }))?;
                }
                let _ = self.socket.close(None);
                let _ = self.socket.flush();
                return Ok(());
            }
            self.follow_offer()?;
            self.keep_time()?;
            self.report_signal()?;
            if self.stream.is_some() {
                self.stream_sound()?;
            }
            while let Some(message) = self.receive()? {
                self.last_message = Instant::now();
                self.unpack(&message)?;
                // Sound must not wait behind many messages.
                if self.stream.is_some() {
                    break;
                }
            }
            if self.last_message.elapsed() > SILENT_LINK || self.blocked.is_some_and(|b| b.elapsed() > SILENT_LINK) {
                bail!("Music Assistant has stopped answering");
            }
        }
    }

    /// The next message, still encrypted. Waits for one only while nothing
    /// is being streamed.
    fn receive(&mut self) -> Result<Option<Vec<u8>>> {
        match self.socket.read() {
            Ok(Message::Binary(data)) => Ok(Some(data.to_vec())),
            Ok(Message::Text(_)) => bail!("unexpected unencrypted message"),
            Ok(Message::Close(_)) => bail!("Music Assistant closed the connection"),
            Ok(_) => Ok(None),
            Err(e) if would_block(&e) => Ok(None),
            Err(e) => Err(e).context("the connection broke"),
        }
    }

    fn send(&mut self, kind: &str, payload: Value) -> Result<()> {
        let mut plain = vec![0];
        plain.extend_from_slice(json!({ "type": kind, "payload": payload }).to_string().as_bytes());
        self.send_plain(&plain)
    }

    fn send_plain(&mut self, plain: &[u8]) -> Result<()> {
        let sealed = self.keys.encrypt(plain)?;
        let result = self.socket.send(Message::binary(sealed));
        self.sent(result)
    }

    /// What the network does not take right away waits in the socket.
    fn sent(&mut self, result: tungstenite::Result<()>) -> Result<()> {
        match result {
            Ok(()) => self.blocked = None,
            Err(e) if would_block(&e) => {
                self.blocked.get_or_insert_with(Instant::now);
            }
            Err(e) => return Err(e).context("the connection broke"),
        }
        Ok(())
    }

    fn unpack(&mut self, message: &[u8]) -> Result<()> {
        let plain = self.keys.decrypt(message)?;
        match plain.split_first() {
            Some((0, text)) => self.handle(text),
            Some((1, rest)) => {
                let (flags, data) = rest.split_first().context("empty fragment")?;
                let (first, last) = (flags & 2 != 0, flags & 1 != 0);
                if first {
                    self.partial = Some(data.to_vec());
                } else {
                    let partial = self.partial.as_mut().context("a fragment without a beginning")?;
                    partial.extend_from_slice(data);
                    if partial.len() > 1 << 20 {
                        bail!("a message is too long");
                    }
                }
                if last && let Some(whole) = self.partial.take() {
                    match whole.split_first() {
                        Some((0, text)) => return self.handle(text),
                        _ => return Ok(()),
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle(&mut self, text: &[u8]) -> Result<()> {
        let received = self.now();
        let message: Value = serde_json::from_slice(text).context("invalid message")?;
        let payload = &message["payload"];
        match message["type"].as_str().unwrap_or_default() {
            "server/hello" => {
                let codecs = payload["source@v1_support"]["supported_codecs"].as_array();
                if codecs.is_none_or(|c| !c.iter().any(|c| c == "pcm")) {
                    bail!("this Music Assistant takes no sound from other devices; it needs a newer version");
                }
                let name = self.peer.name.clone();
                self.send(
                    "client/hello",
                    json!({
                        "name": name,
                        "device_info": {
                            "product_name": "Klinke",
                            "manufacturer": "Klinke",
                            "software_version": env!("CARGO_PKG_VERSION"),
                        },
                        "supported_roles": [ROLE],
                        "supported_pair_methods": { "pairing_psk": {} },
                        "unpaired_access": { "enabled": true },
                    }),
                )
            }
            "server/activate" => self.activate(payload),
            "server/time" => {
                let field = |key: &str| payload[key].as_i64();
                if let (Some(asked), Some(there), Some(back)) =
                    (field("client_transmitted"), field("server_received"), field("server_transmitted"))
                {
                    self.timed(asked, there, back, received)?;
                }
                Ok(())
            }
            "server/command" => match payload["source"]["command"].as_str() {
                Some("start") => self.start(!payload["source"]["unsupported_format"].is_null()),
                Some("stop") => {
                    self.stopped();
                    self.end_stream()
                }
                _ => Ok(()),
            },
            "noise/handshake" => {
                let data = payload["data"].as_str().context("the handshake is empty")?;
                let (answer, keys) = self.keys.renew(&self.peer.identity, data)?;
                self.send("noise/handshake", json!({ "data": answer }))?;
                self.keys = keys;
                self.renewing = true;
                self.burst = None;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn activate(&mut self, payload: &Value) -> Result<()> {
        self.renewing = false;
        let list = |key: &str| payload[key].as_array();
        let has = |list: Option<&Vec<Value>>, item: &str| list.is_some_and(|l| l.iter().any(|v| v == item));
        if has(list("activities"), "pairing") {
            return self.send("pair/abort", json!({ "reason": "method_not_supported" }));
        }
        self.welcome = true;
        self.playback = has(list("activities"), "playback");
        let was_active = self.active;
        if let Some(roles) = list("active_roles") {
            self.active = roles.iter().any(|r| r == ROLE);
        }
        if self.active && !was_active {
            self.reported = None;
        }
        if self.stream.is_some() && !(self.active && self.playback) {
            self.stopped();
            self.end_stream()?;
        }
        if self.stream.is_none() {
            self.show_status();
        }
        Ok(())
    }

    /// The status between streams. Music Assistant offers us to its players
    /// only once we have reported our state, not from the activation on.
    fn show_status(&self) {
        self.shared.lock().status = match (self.active, self.reported) {
            (false, _) => Status::Unapproved,
            (true, None) => Status::Connecting(None),
            (true, Some(_)) => Status::Ready,
        };
    }

    /// Notes that Music Assistant ends the running stream.
    fn stopped(&mut self) {
        if self.stream.is_some() {
            self.shared.lock().stops += 1;
        }
    }

    fn start(&mut self, refused: bool) -> Result<()> {
        if !self.active || !self.playback || self.stream.is_some() {
            return Ok(());
        }
        let sound = self.shared.lock().offer.as_mut().map(|offer| {
            offer.sound.take().unwrap_or_else(|| offer.broadcast.subscribe_counted().0)
        });
        let Some(sound) = sound.filter(|_| !refused) else {
            if refused {
                warn!("{}: Music Assistant does not take this sound format", self.peer.name);
            }
            return self.send("client-stream/end", json!({}));
        };
        self.send(
            "client-stream/start",
            json!({ "source": {
                "codec": "pcm", "channels": 2, "sample_rate": self.peer.sample_rate, "bit_depth": 16,
            }}),
        )?;
        let mut waiting: Vec<u8> = Vec::new();
        while let Ok(chunk) = sound.try_recv() {
            waiting.extend_from_slice(&chunk);
        }
        let most = (self.peer.sample_rate as f64 * BACKLOG.as_secs_f64()) as usize * FRAME;
        if waiting.len() > most {
            let extra = (waiting.len() - most).next_multiple_of(FRAME);
            waiting.drain(..extra);
        }
        let timeline = Timeline::new(self.peer.sample_rate, waiting.len() / FRAME, self.now());
        self.stream = Some(Stream { sound: Some(sound), waiting, timeline });
        self.socket.get_ref().set_nonblocking(true)?;
        let mut state = self.shared.lock();
        state.status = Status::Streaming;
        state.traffic.starts += 1;
        Ok(())
    }

    fn end_stream(&mut self) -> Result<()> {
        if self.stream.take().is_none() {
            return Ok(());
        }
        self.socket.get_ref().set_nonblocking(false)?;
        {
            let traffic = &mut self.shared.lock().traffic;
            (traffic.waiting, traffic.blocked) = (Duration::ZERO, None);
        }
        self.show_status();
        self.send("client-stream/end", json!({}))
    }

    /// The output may have taken its sound back, or brought another
    /// recording.
    fn follow_offer(&mut self) -> Result<()> {
        if self.stream.is_none() {
            return Ok(());
        }
        let offered = self.shared.lock().offer.as_mut().map(|offer| offer.sound.take());
        match (offered, &mut self.stream) {
            (None, _) => self.end_stream(),
            (Some(Some(sound)), Some(stream)) => {
                stream.sound = Some(sound);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn stream_sound(&mut self) -> Result<()> {
        if self.blocked.is_some() {
            let result = self.socket.flush();
            self.sent(result)?;
        }
        let Some(mut stream) = self.stream.take() else { return Ok(()) };
        let mut arrived = false;
        match stream.sound.as_ref().map(|s| s.recv_timeout(STREAM_WAIT)) {
            Some(Ok(chunk)) => {
                stream.waiting.extend_from_slice(&chunk);
                while let Some(Ok(chunk)) = stream.sound.as_ref().map(|s| s.try_recv()) {
                    stream.waiting.extend_from_slice(&chunk);
                }
                arrived = true;
            }
            Some(Err(RecvTimeoutError::Timeout)) => {}
            Some(Err(RecvTimeoutError::Disconnected)) => stream.sound = None,
            None => thread::sleep(STREAM_WAIT),
        }
        if arrived {
            stream.timeline.arrived(stream.waiting.len() / FRAME, self.now());
        }
        let piece = self.peer.sample_rate as usize * PIECE_MS / 1000 * FRAME;
        let rate = u64::from(self.peer.sample_rate);
        let length = |bytes: usize| Duration::from_micros((bytes / FRAME) as u64 * 1_000_000 / rate);
        let waiting = length(stream.waiting.len());
        let (mut sent, mut dropped) = (0, Duration::ZERO);
        let mut result = Ok(());
        let mut done = 0;
        while stream.waiting.len() - done >= piece && result.is_ok() {
            let time = stream.timeline.send(piece / FRAME);
            let stuck = self.blocked.is_some_and(|b| b.elapsed() > MAX_BLOCKED);
            if !stuck && !self.renewing && self.clock.is_synchronized() {
                let mut plain = Vec::with_capacity(9 + piece);
                plain.push(12);
                plain.extend_from_slice(&self.clock.server_time(time).to_be_bytes());
                plain.extend_from_slice(&stream.waiting[done..done + piece]);
                sent += plain.len() as u64;
                result = self.send_plain(&plain);
            } else {
                dropped += Duration::from_millis(PIECE_MS as u64);
            }
            done += piece;
        }
        stream.waiting.drain(..done);
        let mut state = self.shared.lock();
        let traffic = &mut state.traffic;
        traffic.sent += sent;
        traffic.dropped += dropped;
        // What a network that is stuck has not taken waits as well.
        let blocked = self.blocked.map_or(Duration::ZERO, |since| since.elapsed());
        traffic.waiting = length(stream.waiting.len()) + blocked;
        traffic.most = traffic.most.max(waiting + blocked);
        traffic.blocked = self.blocked;
        drop(state);
        self.stream = Some(stream);
        result
    }

    /// Says that we are here, and whether there is sound to play.
    fn report_signal(&mut self) -> Result<()> {
        if !self.active || self.renewing || !self.clock.is_synchronized() {
            return Ok(());
        }
        let signal = self.shared.lock().offer.is_some();
        if self.reported == Some(signal) {
            return Ok(());
        }
        self.reported = Some(signal);
        let signal = if signal { "present" } else { "absent" };
        self.send("client/state", json!({ "available": true, "source": { "signal": signal } }))?;
        if self.stream.is_none() {
            self.show_status();
        }
        Ok(())
    }

    fn keep_time(&mut self) -> Result<()> {
        if !self.welcome || self.renewing {
            return Ok(());
        }
        let now = self.now();
        if let Some(burst) = &self.burst {
            if now - burst.asked > REPLY_TIMEOUT.as_micros() as i64 {
                self.burst = None;
                self.next_burst = Instant::now() + BURST_RETRY;
            }
            return Ok(());
        }
        if Instant::now() < self.next_burst {
            return Ok(());
        }
        self.next_burst = Instant::now() + BURST_EVERY;
        self.burst = Some(Burst { left: BURST_LENGTH, asked: now, best: None });
        self.send("client/time", json!({ "client_transmitted": now }))
    }

    fn timed(&mut self, asked: i64, there: i64, back: i64, received: i64) -> Result<()> {
        let Some(burst) = self.burst.as_mut().filter(|b| b.asked == asked) else { return Ok(()) };
        let measured = Measurement::new(asked, there, back, received);
        if measured.max_error > 0 && burst.best.is_none_or(|b| measured.max_error < b.max_error) {
            burst.best = Some(measured);
        }
        burst.left -= 1;
        if burst.left == 0 {
            if let Some(best) = self.burst.take().and_then(|b| b.best) {
                self.clock.update(best);
                self.shared.lock().round_trip = Some(Duration::from_micros(2 * best.max_error.max(0) as u64));
            }
            return Ok(());
        }
        let now = self.epoch.elapsed().as_micros() as i64 + 1;
        burst.asked = now;
        self.send("client/time", json!({ "client_transmitted": now }))
    }
}

fn would_block(error: &tungstenite::Error) -> bool {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    matches!(error, tungstenite::Error::Io(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted))
}

fn read_text(socket: &mut WebSocket<TcpStream>) -> Result<String> {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let text = text.to_string();
                if let Ok(error) = payload(&text, "server/error") {
                    bail!("Music Assistant refuses the connection: {}", error["reason"].as_str().unwrap_or("?"));
                }
                return Ok(text);
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(_) => bail!("Music Assistant closed the connection"),
            Err(e) if would_block(&e) => bail!("Music Assistant does not answer"),
            Err(e) => return Err(e).context("the connection broke"),
        }
    }
}

fn payload(text: &str, kind: &str) -> Result<Value> {
    let mut message: Value = serde_json::from_str(text).context("invalid message")?;
    if message["type"] != kind {
        bail!("unexpected message {}", message["type"]);
    }
    Ok(message["payload"].take())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1000;

    #[test]
    fn a_name_is_cut_between_characters() {
        assert_eq!(shorten("Küche", 2), "K");
        assert_eq!(shorten("Küche", 64), "Küche");
    }

    #[test]
    fn times_follow_the_samples_not_the_arrival() {
        let mut line = Timeline::new(48000, 960, 100 * MS);
        assert_eq!(line.send(960), 80 * MS);
        for n in 1..=200i64 {
            // Every other piece comes 8 ms late.
            line.arrived(960, (100 + 20 * n + 8 * (n % 2)) * MS);
            let off = line.send(960) - (80 + 20 * n) * MS;
            assert!(off.abs() <= MS, "{off} µs off");
        }
    }

    #[test]
    fn missing_sound_moves_the_time_on_once_it_is_sure() {
        let mut line = Timeline::new(48000, 0, 0);
        // 100 ms are lost after the first second.
        let mut last = 0;
        for n in 1..=200i64 {
            let lost = if n > 50 { 100 } else { 0 };
            line.arrived(960, (20 * n + lost) * MS);
            last = line.send(960) - (20 * (n - 1) + lost) * MS;
        }
        assert!(last.abs() <= MS, "{last} µs off");
        // A stall that is made up for changes nothing.
        let before = line.base;
        line.arrived(960, (20 * 201 + 100 + 90) * MS);
        line.send(960);
        line.arrived(960, (20 * 202 + 100 + 70) * MS);
        line.send(960);
        line.arrived(960, (20 * 203 + 100) * MS);
        assert!((line.base - before).abs() < 5000.0);
    }
}
