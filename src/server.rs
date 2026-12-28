//! The HTTP stream Sonos pulls from, and the fan-out that feeds each connection.
//!
//! Sonos is particular about this response. It wants HTTP/1.0 with no chunked
//! encoding, ICY headers only for compressed audio, DLNA streaming headers and
//! a WAV header at the start of every PCM connection, and range probes on WAV
//! turned away. These rules come from the Windows RoomRelay app.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use log::{debug, info, warn};

use crate::audio::trim::{TrimPlan, Trimmer};
use crate::format::{CHANNELS, Encoding, Format, PCM_FRAME_BYTES};
use crate::live::{self, Traffic};
use crate::sonos;

pub type Chunk = Arc<[u8]>;

/// Queue depth per listener, in encoder chunks (one capture block of WAV or
/// one 21 ms AAC frame each).
pub const LISTENER_QUEUE: usize = 1024;

/// A connection this far behind the live sound has fallen behind: the speaker
/// keeps only a little more than this once its buffer has been trimmed.
pub const BEHIND: Duration = Duration::from_millis(200);
/// Every further second behind counts as another stall: a connection that
/// keeps losing ground is not having a hiccup.
const FURTHER_BEHIND: Duration = Duration::from_secs(1);
/// Caught up again; the next time it falls behind counts anew.
const CAUGHT_UP: Duration = Duration::from_millis(50);
/// The socket's send buffer. Kept small, so that a connection that falls
/// behind shows it in its queue rather than in the kernel. Linux doubles it:
/// 32 KiB is about 170 ms of WAV.
const SEND_BUFFER: usize = 16 * 1024;

const MAX_REQUEST_HEAD: usize = 8 * 1024;
const MAX_WRITE_BATCH: usize = 64 * 1024;

/// Hands every encoded chunk to every connected listener.
///
/// Each listener has a bounded queue. One that stops reading is dropped
/// rather than allowed to hold audio for ever; Sonos reconnects on its own.
/// Chunks are never skipped for a listener that stays, because a gap in PCM
/// is audible corruption.
pub struct Broadcast {
    subscribers: Mutex<Vec<SyncSender<Chunk>>>,
    capacity: usize,
    created: Instant,
    /// When a chunk last carried sound rather than silence: milliseconds
    /// after `created`, plus one; zero while there has been none.
    last_sound: AtomicU64,
    /// Bytes published so far; changed only under the `subscribers` lock.
    published: AtomicU64,
    /// Whether the recording keeps pace with the time.
    pace: Mutex<Pace>,
}

/// Compares how much sound was recorded with how much time went by. A PC too
/// busy to serve the sound in time drops some of it, and what is missing is
/// never made up for. Sound that merely arrives late is.
#[derive(Default)]
struct Pace {
    /// When the first chunk came; its own sound is from before that.
    first: Option<Instant>,
    /// Sound recorded after the first chunk.
    recorded: Duration,
    /// How far the sound is behind the time, in microseconds, and the least
    /// that has been: the difference is missing, or late for the moment.
    behind: i64,
    least: i64,
}

impl Pace {
    fn add(&mut self, length: Duration, now: Instant) {
        let Some(first) = self.first else {
            self.first = Some(now);
            return;
        };
        self.recorded += length;
        self.behind = now.saturating_duration_since(first).as_micros() as i64 - self.recorded.as_micros() as i64;
        self.least = self.least.min(self.behind);
    }

    fn missing(&self) -> Duration {
        Duration::from_micros((self.behind - self.least).max(0) as u64)
    }
}

impl Broadcast {
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Broadcast {
            subscribers: Mutex::new(Vec::new()),
            capacity,
            created: Instant::now(),
            last_sound: AtomicU64::new(0),
            published: AtomicU64::new(0),
            pace: Mutex::new(Pace::default()),
        })
    }

    /// Notes that what is being published right now is sound, not silence.
    pub fn heard_sound(&self) {
        self.last_sound.store(self.created.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
    }

    /// When sound was last published, if ever.
    pub fn last_sound(&self) -> Option<Instant> {
        match self.last_sound.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(self.created + Duration::from_millis(ms - 1)),
        }
    }

    /// Notes that `length` of sound (or silence) was recorded, up to `now`.
    pub fn recorded(&self, length: Duration, now: Instant) {
        self.pace.lock().unwrap_or_else(|e| e.into_inner()).add(length, now);
    }

    /// How much sound the recording lacks so far, compared with the time it
    /// has been running. Sound that is only late counts until it arrives.
    pub fn missing(&self) -> Duration {
        self.pace.lock().unwrap_or_else(|e| e.into_inner()).missing()
    }

    #[cfg(test)]
    pub fn subscribe(&self) -> Receiver<Chunk> {
        self.subscribe_counted().0
    }

    /// Subscribes, and says how many bytes had been published before: the
    /// receiver gets everything after that.
    pub fn subscribe_counted(&self) -> (Receiver<Chunk>, u64) {
        let (tx, rx) = sync_channel(self.capacity);
        let mut subscribers = self.lock();
        subscribers.push(tx);
        (rx, self.published.load(Ordering::SeqCst))
    }

    /// Bytes published so far.
    pub fn published(&self) -> u64 {
        self.published.load(Ordering::SeqCst)
    }

    /// Delivers a chunk. Listeners that have gone away (their receiver was
    /// dropped) are forgotten here as well.
    pub fn publish(&self, chunk: Chunk) {
        let mut subscribers = self.lock();
        self.published.fetch_add(chunk.len() as u64, Ordering::SeqCst);
        subscribers.retain(|tx| match tx.try_send(Arc::clone(&chunk)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                warn!("Dropping a listener that stopped reading; it has to reconnect");
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<SyncSender<Chunk>>> {
        self.subscribers.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One stream the server offers, at its own random path.
struct Stream {
    encoding: Encoding,
    /// How much of each speaker's start-up buffer to skip.
    trim: TrimPlan,
    broadcast: Arc<Broadcast>,
    clients: AtomicUsize,
    /// How often one of its connections fell behind the live sound.
    stalls: AtomicU64,
    /// Bytes sent over all its connections.
    sent: AtomicU64,
    connections: AtomicU64,
    /// The newest connection. It stays when that has ended.
    newest: Mutex<Option<Newest>>,
    /// Set when the stream is removed; its connections then end.
    closed: AtomicBool,
}

/// What there is to know about a stream's newest connection.
struct Newest {
    speaker: IpAddr,
    local: Option<IpAddr>,
    since: Instant,
    /// The byte of the broadcast it has got to, and the furthest it has been
    /// behind.
    position: u64,
    most: Duration,
    skipped: Duration,
}

impl Stream {
    fn newest(&self) -> std::sync::MutexGuard<'_, Option<Newest>> {
        self.newest.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How much sound has been published after byte `position`.
    fn since(&self, position: u64) -> Duration {
        let queued = self.broadcast.published().saturating_sub(position);
        Duration::from_millis(queued * 1000 / self.encoding.bytes_per_second().max(1))
    }

    fn traffic(&self) -> Traffic {
        let open = self.clients.load(Ordering::SeqCst);
        let newest = self.newest();
        let mut traffic = Traffic {
            open,
            connections: self.connections.load(Ordering::SeqCst),
            sent_bytes: self.sent.load(Ordering::SeqCst),
            stalls: self.stalls.load(Ordering::SeqCst),
            ..Traffic::default()
        };
        if let Some(newest) = newest.as_ref() {
            let waiting = if open > 0 { self.since(newest.position) } else { Duration::ZERO };
            traffic.speaker = Some(newest.speaker);
            traffic.local = newest.local;
            traffic.connected_ms = if open > 0 { live::ms(newest.since.elapsed()) } else { 0 };
            traffic.waiting_ms = live::ms(waiting);
            traffic.waiting_most_ms = live::ms(waiting.max(newest.most));
            traffic.skipped_ms = live::ms(newest.skipped);
        }
        traffic
    }
}

struct Shared {
    streams: Mutex<HashMap<String, Arc<Stream>>>,
    stop: AtomicBool,
}

impl Shared {
    fn stream(&self, path: &str) -> Option<Arc<Stream>> {
        self.streams.lock().unwrap_or_else(|e| e.into_inner()).get(path).cloned()
    }
}

/// An HTTP server offering any number of streams on one port, so a single
/// firewall rule covers every room.
pub struct StreamServer {
    local_addr: SocketAddr,
    shared: Arc<Shared>,
    accept_thread: Option<JoinHandle<()>>,
}

impl StreamServer {
    pub fn start(bind: IpAddr, port: u16) -> Result<Self> {
        let listener = bind_listener(bind, port)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            streams: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
        });
        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("http-accept".into())
            .spawn(move || accept_loop(&listener, &accept_shared))
            .context("could not start the stream server")?;
        info!("Stream server listening on {local_addr}");
        Ok(StreamServer {
            local_addr,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    /// Offers a stream and returns its path. The path is random, so other
    /// machines on the network cannot guess the URL and listen in.
    pub fn add_stream(&self, encoding: Encoding, trim: TrimPlan, broadcast: Arc<Broadcast>) -> String {
        let path = format!("/stream/{}{}", random_token(), encoding.format.extension());
        let stream = Arc::new(Stream {
            encoding,
            trim,
            broadcast,
            clients: AtomicUsize::new(0),
            stalls: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            newest: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        self.shared.streams.lock().unwrap_or_else(|e| e.into_inner()).insert(path.clone(), stream);
        path
    }

    /// Stops offering a stream and ends its connections.
    pub fn remove_stream(&self, path: &str) {
        if let Some(stream) = self.shared.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(path) {
            stream.closed.store(true, Ordering::SeqCst);
        }
    }

    pub fn url(&self, path: &str, host_ip: IpAddr) -> String {
        format!("http://{}:{}{}", sonos::host(host_ip), self.local_addr.port(), path)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn client_count(&self, path: &str) -> usize {
        self.shared.stream(path).map_or(0, |s| s.clients.load(Ordering::SeqCst))
    }

    /// How often the stream's connections have fallen behind the live
    /// sound: a sign that the network to the speaker does not keep up.
    pub fn stalls(&self, path: &str) -> u64 {
        self.shared.stream(path).map_or(0, |s| s.stalls.load(Ordering::SeqCst))
    }

    /// What has gone through the stream, for the panel's expert view.
    pub fn traffic(&self, path: &str) -> Traffic {
        self.shared.stream(path).map_or_else(Traffic::default, |s| s.traffic())
    }

    pub fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for StreamServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn bind_listener(bind: IpAddr, port: u16) -> Result<TcpListener> {
    match TcpListener::bind((bind, port)) {
        Ok(listener) => Ok(listener),
        Err(e) if e.kind() == ErrorKind::AddrInUse && port != 0 => {
            warn!("Port {port} is in use; using a free port instead");
            TcpListener::bind((bind, 0)).context("could not open a port for the stream")
        }
        Err(e) => Err(e).with_context(|| format!("could not listen on {bind}:{port}")),
    }
}

fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let shared = Arc::clone(shared);
                let spawned = thread::Builder::new().name("http-client".into()).spawn(move || {
                    if let Err(e) = handle_connection(stream, peer, &shared) {
                        debug!("Connection from {peer} ended: {e}");
                    }
                });
                if let Err(e) = spawned {
                    warn!("Could not serve {peer}: {e}");
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                warn!("Accepting a connection failed: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    Some(Request { method, path, headers })
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Status(&'static str),
    Stream { head_only: bool },
}

/// Decides the answer; `format` is the format of the stream at the requested
/// path, if there is one.
fn route(request: &Request, format: Option<Format>) -> Reply {
    if request.method != "GET" && request.method != "HEAD" {
        return Reply::Status("405 Method Not Allowed");
    }
    let Some(format) = format else {
        return Reply::Status("404 Not Found");
    };
    // Sonos probes WAV URLs with byte ranges as if they were files. This is a
    // live stream, so turn the probe away instead of starting a listener that
    // will never read it properly; Sonos then connects without a range.
    if format.is_pcm() && request.header("Range").is_some() {
        return Reply::Status("416 Range Not Satisfiable");
    }
    Reply::Stream {
        head_only: request.method == "HEAD",
    }
}

fn status_response(status: &str) -> String {
    let extra = if status.starts_with("416") {
        "Accept-Ranges: none\r\nContent-Range: bytes */*\r\n"
    } else {
        ""
    };
    format!("HTTP/1.0 {status}\r\nConnection: close\r\nContent-Length: 0\r\n{extra}\r\n")
}

fn stream_response(format: Format) -> String {
    let mut head = format!(
        "HTTP/1.0 200 OK\r\n\
         Content-Type: {}\r\n\
         Connection: close\r\n\
         Cache-Control: no-cache, no-store\r\n\
         Accept-Ranges: none\r\n",
        format.content_type()
    );
    if format.is_pcm() {
        head.push_str(
            "transferMode.dlna.org: Streaming\r\n\
             contentFeatures.dlna.org: DLNA.ORG_PN=WAV;DLNA.ORG_OP=00;DLNA.ORG_CI=0;\
             DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n",
        );
    } else {
        // ICY headers on PCM push Sonos into its MP3 radio decoder, so only
        // compressed streams get them.
        head.push_str("icy-name: Klinke\r\nicy-pub: 0\r\n");
    }
    head.push_str("\r\n");
    head
}

/// A WAV header for an endless 16-bit stereo stream. The size fields hold the
/// 0xFFFFFFFF "unknown length" value.
pub fn wav_header(sample_rate: u32) -> [u8; 44] {
    let bits: u16 = 16;
    let block_align = PCM_FRAME_BYTES as u16;
    let byte_rate = sample_rate * u32::from(block_align);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&bits.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    h
}

fn read_request_head(stream: &mut impl Read) -> io::Result<String> {
    let mut head = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "connection closed before the request"));
        }
        head.extend_from_slice(&buf[..n]);
        let end = find(&head, b"\r\n\r\n").or_else(|| find(&head, b"\n\n"));
        if let Some(end) = end {
            head.truncate(end);
            return Ok(String::from_utf8_lossy(&head).into_owned());
        }
        if head.len() > MAX_REQUEST_HEAD {
            return Err(io::Error::new(ErrorKind::InvalidData, "request header too large"));
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct ClientGuard<'a>(&'a AtomicUsize);

impl<'a> ClientGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        ClientGuard(counter)
    }
}

impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle_connection(mut stream: TcpStream, peer: SocketAddr, shared: &Shared) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    if let Err(e) = socket2::SockRef::from(&stream).set_send_buffer_size(SEND_BUFFER) {
        debug!("{peer}: could not make the send buffer smaller: {e}");
    }
    // A client that never sends its request does not get to hold a thread.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    let head = read_request_head(&mut stream)?;
    let Some(request) = parse_request(&head) else {
        return stream.write_all(status_response("400 Bad Request").as_bytes());
    };
    debug!("{peer}: {} {}", request.method, request.path);
    for (name, value) in &request.headers {
        debug!("{peer}:   {name}: {value}");
    }

    let path = request.path.split('?').next().unwrap_or_default();
    let offered = shared.stream(path);
    match route(&request, offered.as_ref().map(|s| s.encoding.format)) {
        Reply::Status(status) => {
            debug!("{peer}: answered {status}");
            stream.write_all(status_response(status).as_bytes())
        }
        Reply::Stream { head_only } => {
            let Some(offered) = offered else { return Ok(()) };
            let format = offered.encoding.format;
            stream.write_all(stream_response(format).as_bytes())?;
            if head_only {
                return Ok(());
            }
            let (receiver, published_before) = offered.broadcast.subscribe_counted();
            // Every PCM connection starts with its own header, so a speaker
            // that reconnects mid-stream still gets a valid WAV file.
            if format.is_pcm() {
                stream.write_all(&wav_header(offered.encoding.sample_rate))?;
            }
            let started = Instant::now();
            offered.connections.fetch_add(1, Ordering::SeqCst);
            *offered.newest() = Some(Newest {
                speaker: peer.ip(),
                local: stream.local_addr().ok().map(|a| a.ip()),
                since: started,
                position: published_before,
                most: Duration::ZERO,
                skipped: Duration::ZERO,
            });
            let _client = ClientGuard::new(&offered.clients);
            info!("Speaker connected from {peer}");
            let mut trimmer = Trimmer::new(offered.encoding, offered.trim, started);
            let mut sent = 0u64;
            let stop = [&shared.stop, &offered.closed];
            let mut lag = Lag::new(&offered, published_before, started);
            let result = forward(&mut stream, &receiver, &stop, &mut trimmer, &mut lag, peer, &mut sent);
            let seconds = started.elapsed().as_secs_f64();
            let kbps = if seconds > 0.0 { sent as f64 * 8.0 / 1000.0 / seconds } else { 0.0 };
            info!("Speaker {peer} disconnected after {seconds:.0} s ({kbps:.0} kbit/s)");
            result
        }
    }
}

/// How far one connection is behind the live sound: what has been published
/// since it subscribed and has not been written to it yet.
struct Lag<'a> {
    stream: &'a Stream,
    /// The byte of the broadcast it has got to.
    position: u64,
    /// When it began, which tells whether a newer one has taken over.
    began: Instant,
    /// Stalls counted since it was last caught up.
    stalls: u32,
}

impl<'a> Lag<'a> {
    fn new(stream: &'a Stream, published_before: u64, began: Instant) -> Self {
        Lag { stream, position: published_before, began, stalls: 0 }
    }

    /// Bytes from the queue that have been written, or skipped by the trim,
    /// which has left out `skipped` so far.
    fn took(&mut self, bytes: u64, skipped: Duration) {
        // Right before taking them, it was the furthest behind.
        let most = self.now();
        self.position += bytes;
        if let Some(newest) = self.stream.newest().as_mut().filter(|n| n.since == self.began) {
            newest.position = self.position;
            newest.most = newest.most.max(most);
            newest.skipped = skipped;
        }
    }

    fn now(&self) -> Duration {
        self.stream.since(self.position)
    }

    /// Counts a stall when the connection falls behind, and another for
    /// every further second, until it has caught up again.
    fn check(&mut self, peer: SocketAddr) {
        let lag = self.now();
        if lag >= BEHIND + FURTHER_BEHIND * self.stalls {
            while lag >= BEHIND + FURTHER_BEHIND * self.stalls {
                self.count(peer, &format!("{} ms behind", lag.as_millis()));
            }
        } else if self.stalls > 0 && lag <= CAUGHT_UP {
            debug!("{peer} has caught up");
            self.stalls = 0;
        }
    }

    /// A stall seen another way (a write timeout, a full queue); it counts
    /// unless the connection was known to be behind already.
    fn stall(&mut self, peer: SocketAddr, how: &str) {
        if self.stalls == 0 {
            self.count(peer, how);
        }
    }

    fn count(&mut self, peer: SocketAddr, how: &str) {
        info!("Speaker {peer} is falling behind ({how}); the network may not keep up");
        self.stream.stalls.fetch_add(1, Ordering::SeqCst);
        self.stalls += 1;
    }
}

fn forward(
    stream: &mut TcpStream,
    receiver: &Receiver<Chunk>,
    stop: &[&AtomicBool],
    trimmer: &mut Trimmer,
    lag: &mut Lag,
    peer: SocketAddr,
    sent: &mut u64,
) -> io::Result<()> {
    let mut batch = Vec::with_capacity(MAX_WRITE_BATCH);
    while !stop.iter().any(|s| s.load(Ordering::SeqCst)) {
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(chunk) => {
                let was_trimming = !trimmer.is_done();
                let now = Instant::now();
                batch.clear();
                let mut taken = chunk.len() as u64;
                trimmer.process(&chunk, now, &mut batch);
                // Write whatever else is already queued in the same call.
                while batch.len() < MAX_WRITE_BATCH {
                    match receiver.try_recv() {
                        Ok(more) => {
                            taken += more.len() as u64;
                            trimmer.process(&more, now, &mut batch);
                        }
                        Err(_) => break,
                    }
                }
                if was_trimming && trimmer.is_done() {
                    info!("Skipped {} ms of {peer}'s start-up buffer", trimmer.skipped().as_millis());
                }
                if batch.is_empty() {
                    lag.took(taken, trimmer.skipped());
                    continue;
                }
                if let Err(e) = stream.write_all(&batch) {
                    // A speaker that goes away closes the connection; one
                    // that cannot take the data in time runs into the timeout.
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                        lag.stall(peer, "it took nothing for a while");
                    }
                    return Err(e);
                }
                *sent += batch.len() as u64;
                lag.stream.sent.fetch_add(batch.len() as u64, Ordering::SeqCst);
                lag.took(taken, trimmer.skipped());
                lag.check(peer);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // The broadcast lets go of a listener whose queue is full.
                lag.stall(peer, "its queue ran full");
                break;
            }
        }
    }
    Ok(())
}

fn random_token() -> String {
    let mut bytes = [0u8; 8];
    let random = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if random.is_err() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        bytes = ((nanos as u64) ^ u64::from(std::process::id()).rotate_left(32)).to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            headers: headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn lost_sound_is_missing_but_late_sound_is_not() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let broadcast = Broadcast::new(2);
        assert_eq!(broadcast.missing(), Duration::ZERO);
        // The first chunk took a while; what had piled up follows at once.
        broadcast.recorded(ms(5), start);
        broadcast.recorded(ms(40), start + ms(1));
        for i in 1..=20 {
            broadcast.recorded(ms(5), start + ms(1 + 5 * i));
        }
        assert_eq!(broadcast.missing(), Duration::ZERO);
        // 100 ms late, then all of it at once.
        broadcast.recorded(ms(5), start + ms(201));
        assert_eq!(broadcast.missing(), ms(95));
        broadcast.recorded(ms(95), start + ms(201));
        assert_eq!(broadcast.missing(), Duration::ZERO);
        // 200 ms never come.
        broadcast.recorded(ms(5), start + ms(406));
        broadcast.recorded(ms(5), start + ms(411));
        assert_eq!(broadcast.missing(), ms(200));
    }

    #[test]
    fn parses_a_request_head() {
        let parsed = parse_request("GET /stream/x.aac HTTP/1.1\r\nHost: a\r\nIcy-MetaData: 1").unwrap();
        assert_eq!(parsed.method, "GET");
        assert_eq!(parsed.path, "/stream/x.aac");
        assert_eq!(parsed.header("icy-metadata"), Some("1"));
    }

    #[test]
    fn routes_requests() {
        let wav = Some(Format::Wav);
        let path = "/stream/abc.wav";
        assert_eq!(route(&request("GET", "/other", &[]), None), Reply::Status("404 Not Found"));
        assert_eq!(route(&request("POST", path, &[]), wav), Reply::Status("405 Method Not Allowed"));
        assert_eq!(
            route(&request("GET", path, &[("Range", "bytes=0-")]), wav),
            Reply::Status("416 Range Not Satisfiable")
        );
        assert_eq!(route(&request("GET", path, &[]), wav), Reply::Stream { head_only: false });
        assert_eq!(route(&request("HEAD", path, &[]), wav), Reply::Stream { head_only: true });
        assert_eq!(
            route(&request("GET", "/stream/abc.aac", &[("Range", "bytes=0-")]), Some(Format::Aac)),
            Reply::Stream { head_only: false },
            "ranges are ignored on compressed streams"
        );
    }

    #[test]
    fn headers_depend_on_the_format() {
        let aac = stream_response(Format::Aac);
        assert!(aac.starts_with("HTTP/1.0 200 OK\r\n"));
        assert!(aac.contains("Content-Type: audio/aac\r\n"));
        assert!(aac.contains("icy-name:"));
        assert!(!aac.contains("Transfer-Encoding"));

        let wav = stream_response(Format::Wav);
        assert!(wav.contains("Content-Type: audio/wav\r\n"));
        assert!(wav.contains("transferMode.dlna.org: Streaming\r\n"));
        assert!(!wav.contains("icy-"));
    }

    #[test]
    fn wav_header_describes_stereo_16_bit_at_the_given_rate() {
        let cd = wav_header(44_100);
        assert_eq!(u32::from_le_bytes([cd[24], cd[25], cd[26], cd[27]]), 44_100);
        assert_eq!(u32::from_le_bytes([cd[28], cd[29], cd[30], cd[31]]), 176_400);
        let h = wav_header(48_000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([h[22], h[23]]), 2);
        assert_eq!(u32::from_le_bytes([h[24], h[25], h[26], h[27]]), 48_000);
        assert_eq!(u32::from_le_bytes([h[28], h[29], h[30], h[31]]), 192_000);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(&h[40..44], &[0xFF; 4]);
    }

    #[test]
    fn tokens_are_random_hex() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn the_broadcast_remembers_when_it_last_carried_sound() {
        let broadcast = Broadcast::new(2);
        assert_eq!(broadcast.last_sound(), None);
        let before = Instant::now();
        broadcast.heard_sound();
        let heard = broadcast.last_sound().unwrap();
        assert!(heard + Duration::from_millis(2) >= before && heard <= Instant::now(), "to the millisecond");
    }

    #[test]
    fn slow_listeners_are_dropped_and_gone_ones_forgotten() {
        let broadcast = Broadcast::new(2);
        let slow = broadcast.subscribe();
        let gone = broadcast.subscribe();
        drop(gone);
        let chunk: Chunk = Arc::from(&b"x"[..]);
        broadcast.publish(Arc::clone(&chunk));
        assert_eq!(broadcast.lock().len(), 1, "the dropped receiver is forgotten");
        broadcast.publish(Arc::clone(&chunk));
        broadcast.publish(chunk); // queue full
        assert_eq!(broadcast.lock().len(), 0);
        assert_eq!(slow.iter().count(), 2, "what was queued is still delivered");
    }

    fn start(format: Format) -> (StreamServer, String, Arc<Broadcast>) {
        let broadcast = Broadcast::new(64);
        let server = StreamServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        let path = server.add_stream(Encoding::of(format), TrimPlan::NONE, Arc::clone(&broadcast));
        (server, path, broadcast)
    }

    fn get(server: &StreamServer, method: &str, path: &str, extra: &str) -> TcpStream {
        let mut stream = TcpStream::connect(server.local_addr()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: test\r\n{extra}\r\n").unwrap();
        stream
    }

    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        String::from_utf8(head).unwrap()
    }

    /// A WAV stream with room for a second of audio per listener, and a
    /// connection to it that has read the head and the WAV header, so it is
    /// subscribed. The client's receive buffer is small, so that what it does
    /// not read stays on the server's side.
    fn wav_listener() -> (StreamServer, String, Arc<Broadcast>, TcpStream) {
        let broadcast = Broadcast::new(1024);
        let server = StreamServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        let path = server.add_stream(Encoding::of(Format::Wav), TrimPlan::NONE, Arc::clone(&broadcast));
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.connect(&server.local_addr().into()).unwrap();
        let mut stream: TcpStream = socket.into();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: test\r\n\r\n").unwrap();
        read_head(&mut stream);
        let mut header = [0u8; 44];
        stream.read_exact(&mut header).unwrap();
        (server, path, broadcast, stream)
    }

    /// 5 ms of 48 kHz stereo 16-bit audio.
    fn block() -> Chunk {
        Arc::from(&[0u8; 960][..])
    }

    #[test]
    fn a_connection_that_falls_behind_counts_one_stall() {
        let (server, path, broadcast, mut stream) = wav_listener();
        // A second of audio arrives while the speaker takes nothing.
        for _ in 0..200 {
            broadcast.publish(block());
        }
        thread::sleep(Duration::from_millis(100));
        let mut rest = vec![0u8; 200 * 960];
        stream.read_exact(&mut rest).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while server.stalls(&path) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.stalls(&path), 1, "counted once, though it was behind for several writes");
        assert_eq!(server.client_count(&path), 1, "the connection stays");
    }

    #[test]
    fn every_further_second_behind_counts_again() {
        let (server, path, broadcast, mut stream) = wav_listener();
        // Three seconds pile up: 0.2, 1.2 and 2.2 s behind are three stalls.
        for _ in 0..600 {
            broadcast.publish(block());
        }
        thread::sleep(Duration::from_millis(100));
        let mut rest = vec![0u8; 600 * 960];
        stream.read_exact(&mut rest).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while server.stalls(&path) < 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.stalls(&path), 3);
    }

    #[test]
    fn a_connection_that_keeps_up_counts_none() {
        let (server, path, broadcast, mut stream) = wav_listener();
        let reader = thread::spawn(move || {
            let mut got = vec![0u8; 60 * 960];
            stream.read_exact(&mut got).unwrap();
        });
        for _ in 0..60 {
            broadcast.publish(block());
            thread::sleep(Duration::from_millis(5));
        }
        reader.join().unwrap();
        assert_eq!(server.stalls(&path), 0);
    }

    #[test]
    fn unknown_paths_get_404() {
        let (server, _path, _broadcast) = start(Format::Aac);
        let mut stream = get(&server, "GET", "/stream/guess.aac", "");
        assert!(read_head(&mut stream).starts_with("HTTP/1.0 404"));
    }

    #[test]
    fn streams_wav_with_a_header_per_connection() {
        let (server, path, broadcast) = start(Format::Wav);
        let mut stream = get(&server, "GET", &path, "");
        let head = read_head(&mut stream);
        assert!(head.starts_with("HTTP/1.0 200 OK"), "{head}");

        let mut header = [0u8; 44];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header, wav_header(48_000));

        // Publish until the connection has subscribed and the samples arrive.
        let feeder_stop = Arc::new(AtomicBool::new(false));
        let feeder = {
            let (broadcast, stop) = (Arc::clone(&broadcast), Arc::clone(&feeder_stop));
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    broadcast.publish(Arc::from(&[1u8, 2, 3, 4][..]));
                    thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let mut samples = [0u8; 8];
        stream.read_exact(&mut samples).unwrap();
        assert_eq!(samples, [1, 2, 3, 4, 1, 2, 3, 4]);
        assert_eq!(server.client_count(&path), 1);
        feeder_stop.store(true, Ordering::SeqCst);
        feeder.join().unwrap();

        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(3);
        while server.client_count(&path) > 0 && Instant::now() < deadline {
            broadcast.publish(Arc::from(&[0u8; 4][..])); // a failed write ends the connection
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(server.client_count(&path), 0);
    }

    #[test]
    fn head_requests_get_headers_only() {
        let (server, path, _broadcast) = start(Format::Aac);
        let mut stream = get(&server, "HEAD", &path, "");
        let head = read_head(&mut stream);
        assert!(head.contains("Content-Type: audio/aac"));
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
    }

    #[test]
    fn wav_range_probes_are_refused() {
        let (server, path, _broadcast) = start(Format::Wav);
        let mut stream = get(&server, "GET", &path, "Range: bytes=0-\r\n");
        assert!(read_head(&mut stream).starts_with("HTTP/1.0 416"));
    }

    #[test]
    fn several_streams_share_one_port_and_can_be_removed() {
        let server = StreamServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        let (a, b) = (Broadcast::new(8), Broadcast::new(8));
        let path_a = server.add_stream(Encoding::of(Format::Aac), TrimPlan::NONE, Arc::clone(&a));
        let path_b = server.add_stream(Encoding::of(Format::Wav), TrimPlan::NONE, Arc::clone(&b));
        assert_ne!(path_a, path_b);

        let mut stream = get(&server, "GET", &path_b, "");
        assert!(read_head(&mut stream).contains("Content-Type: audio/wav"));
        let mut header = [0u8; 44];
        stream.read_exact(&mut header).unwrap();

        server.remove_stream(&path_b);
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap(); // the connection ends
        let mut again = get(&server, "GET", &path_b, "");
        assert!(read_head(&mut again).starts_with("HTTP/1.0 404"));
        let mut other = get(&server, "HEAD", &path_a, "");
        assert!(read_head(&mut other).contains("audio/aac"), "the other stream is still offered");
    }
}
