//! The control panel: a page in the browser, served by the running service,
//! that shows the rooms and changes the settings.
//!
//! It listens on 127.0.0.1 only. A page from somewhere else on the web must
//! not be able to use it through the browser either, so every request has to
//! address it as `127.0.0.1` or `localhost` (which defeats DNS rebinding),
//! must not come from another origin, and has to carry JSON to change
//! anything (which a plain cross-site form cannot send).

pub mod client;
mod http;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use self::http::{Request, Response};
use crate::audio::routing;
use crate::config::Config;
use crate::ma::api::Api;
use crate::speakers::{Command, Shared};
use crate::sonos::control;
use crate::{doctor, instance, logbuf, net, service};

const PAGE: &str = include_str!("ui.html");
const ICON: &str = include_str!("../../assets/klinke.svg");
/// Volumes are read from the speakers while someone has the panel open.
const WATCHED_FOR: Duration = Duration::from_secs(8);
const VOLUME_INTERVAL: Duration = Duration::from_secs(2);
/// Stands for the Music Assistant token, which the page never gets to see.
/// Sent back, it means: keep the one there is.
const TOKEN_KEPT: &str = "(unchanged)";

pub struct Panel {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

struct State {
    shared: Arc<Shared>,
    port: u16,
    stop: Arc<AtomicBool>,
    /// Volume and mute per room, as last read from the speakers.
    volumes: Mutex<HashMap<String, (u8, bool)>>,
    /// The default output the user had chosen before a room was picked here.
    before_room: Mutex<Option<routing::ChosenDefault>>,
    last_viewed: Mutex<Option<Instant>>,
}

impl Panel {
    /// Starts listening on `port`, or on a free port if that one is taken.
    pub fn start(shared: Arc<Shared>, port: u16) -> Result<Self> {
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => listener,
            Err(e) if e.kind() == ErrorKind::AddrInUse => {
                warn!("Port {port} is in use; the control panel uses a free port instead");
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("could not open a port for the control panel")?
            }
            Err(e) => return Err(e).with_context(|| format!("could not open port {port} for the control panel")),
        };
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(State {
            shared,
            port: address.port(),
            stop: Arc::clone(&stop),
            volumes: Mutex::new(HashMap::new()),
            before_room: Mutex::new(None),
            last_viewed: Mutex::new(None),
        });
        let accept = {
            let state = Arc::clone(&state);
            thread::Builder::new().name("panel".into()).spawn(move || accept_loop(&listener, &state))?
        };
        let volumes = {
            let state = Arc::clone(&state);
            thread::Builder::new().name("panel-volumes".into()).spawn(move || volume_loop(&state))?
        };
        info!("Control panel at http://{address}");
        Ok(Panel {
            address,
            stop,
            threads: vec![accept, volumes],
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn accept_loop(listener: &TcpListener, state: &Arc<State>) {
    while !state.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(state);
                let _ = thread::Builder::new().name("panel-request".into()).spawn(move || serve(stream, &state));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                debug!("The control panel could not accept a connection: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn serve(mut stream: TcpStream, state: &State) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let response = match http::read_request(&mut stream) {
        Ok(request) => match guard(&request, state.port) {
            Ok(()) => route(&request, state),
            Err(response) => response,
        },
        Err(e) => {
            debug!("Control panel: bad request: {e}");
            Response::error(400, "bad request")
        }
    };
    if let Err(e) = response.write_to(&mut stream) {
        debug!("Control panel: could not answer: {e}");
    }
}

/// Turns away requests that a page from elsewhere could have caused.
fn guard(request: &Request, port: u16) -> Result<(), Response> {
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let host = request.header("Host").unwrap_or_default();
    if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
        return Err(Response::error(403, "the control panel is only reachable as 127.0.0.1 or localhost"));
    }
    if let Some(origin) = request.header("Origin")
        && !hosts.iter().any(|h| origin.eq_ignore_ascii_case(&format!("http://{h}")))
    {
        return Err(Response::error(403, "requests from other sites are not accepted"));
    }
    // Following a link to the panel is fine, and so is moving there from its
    // old port. The page itself holds nothing yet; showing it inside another
    // page is not opening it.
    let opened = request.method == "GET"
        && request.path == "/"
        && request.header("Sec-Fetch-Mode") == Some("navigate")
        && request.header("Sec-Fetch-Dest") == Some("document");
    if !opened && request.header("Sec-Fetch-Site").is_some_and(|site| !matches!(site, "same-origin" | "none")) {
        return Err(Response::error(403, "requests from other sites are not accepted"));
    }
    if request.method != "GET" {
        let json = request.header("Content-Type").is_some_and(|t| t.to_ascii_lowercase().starts_with("application/json"));
        if !json {
            return Err(Response::error(415, "changes have to be sent as application/json"));
        }
    }
    Ok(())
}

fn route(request: &Request, state: &State) -> Response {
    let path = request.path.split('?').next().unwrap_or_default();
    let result = match (request.method.as_str(), path) {
        ("GET", "/") => return Response::html(PAGE),
        ("GET", "/icon.svg") => return Response::with_type(200, "image/svg+xml", ICON.as_bytes().to_vec()),
        ("GET", "/api/state") => Ok(state_json(state)),
        ("GET", "/api/system") => Ok(system_json(state)),
        ("GET", "/api/config") => Ok(config_json(state)),
        ("PUT", "/api/config") => put_config(request, state),
        ("POST", "/api/room") => change_room(request, state),
        ("POST", "/api/volume") => set_volume(request, state),
        ("POST", "/api/output") => set_output(request, state),
        ("POST", "/api/test") => room_command(request, state, Command::TestSound),
        ("POST", "/api/player") => change_player(request, state),
        ("POST", "/api/player/volume") => set_player_volume(request, state),
        ("POST", "/api/player/test") => {
            body(request).and_then(|player: PlayerId| command(state, Command::TestPlayer(player.id)))
        }
        ("POST", "/api/rescan") => command(state, Command::Rescan),
        ("POST", "/api/calibrate") => start_calibration(request, state),
        ("POST", "/api/calibrate/cancel") => command(state, Command::CancelCalibration),
        ("GET", "/api/doctor") => Ok(json!({ "checks": doctor::run(&state.shared.config()) })),
        ("GET", "/api/logs") => Ok(json!({ "lines": logbuf::recent() })),
        ("POST", "/api/autostart") => set_autostart(request),
        ("POST", "/api/restart") => command(state, Command::Restart),
        ("POST", "/api/quit") => command(state, Command::Quit),
        ("GET" | "PUT" | "POST", _) => return Response::error(404, "not found"),
        _ => return Response::error(405, "method not allowed"),
    };
    match result {
        Ok(value) => Response::json(200, &value),
        Err(e) => Response::error(400, &format!("{e:#}")),
    }
}

fn command(state: &State, command: Command) -> Result<Value> {
    state.shared.command(command);
    Ok(json!({ "ok": true }))
}

fn body<'a, T: Deserialize<'a>>(request: &'a Request) -> Result<T> {
    serde_json::from_slice(&request.body).map_err(|e| anyhow!("the request was not understood: {e}"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the page asks for every second or two.
fn state_json(state: &State) -> Value {
    *lock(&state.last_viewed) = Some(Instant::now());
    let snapshot = state.shared.snapshot();
    let volumes: serde_json::Map<String, Value> = lock(&state.volumes)
        .iter()
        .map(|(room, (volume, muted))| (room.clone(), json!({ "volume": volume, "muted": muted })))
        .collect();
    json!({
        "snapshot": snapshot,
        "volumes": volumes,
        "calibration": state.shared.calibration(),
        "format": state.shared.config().encoding.format,
    })
}

/// What changes rarely: read once when the page opens.
fn system_json(state: &State) -> Value {
    let devices: Vec<Value> = routing::list_devices()
        .unwrap_or_default()
        .iter()
        .map(|d| json!({ "name": d.name, "description": d.description, "input": d.input }))
        .collect();
    let microphones: Vec<Value> = routing::list_microphones()
        .unwrap_or_default()
        .iter()
        .map(|m| json!({ "name": m.name, "description": m.description }))
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "hostname": net::hostname(),
        "autostart": service::state(),
        "flatpak": instance::in_flatpak(),
        "devices": devices,
        "microphones": microphones,
        "default_microphone": routing::default_source().ok(),
        "addresses": net::local_addresses()
            .iter()
            .map(|(interface, address)| json!({ "interface": interface, "address": address.to_string() }))
            .collect::<Vec<_>>(),
        "settings_path": Config::path().display().to_string(),
        "panel_port": state.port,
    })
}

fn config_json(state: &State) -> Value {
    let mut config = state.shared.config();
    if !config.music_assistant.token.is_empty() {
        config.music_assistant.token = TOKEN_KEPT.to_string();
    }
    json!({
        "config": config,
        "defaults": Config::default(),
        "error": state.shared.config_error(),
    })
}

fn put_config(request: &Request, state: &State) -> Result<Value> {
    let mut config: Config = serde_json::from_slice(&request.body).map_err(|e| anyhow!("{e}"))?;
    let old = state.shared.config();
    if config.music_assistant.token == TOKEN_KEPT {
        config.music_assistant.token = old.music_assistant.token.clone();
    }
    state.shared.apply(config.clone())?;
    // The panel moves when its own port changes; tell the page where to.
    let moved = (old.panel != config.panel && config.panel.enabled).then(|| format!("http://127.0.0.1:{}", config.panel.port));
    Ok(json!({ "ok": true, "panel_url": moved, "panel_off": !config.panel.enabled }))
}

/// Tells "not given" from "given as null", which clears a setting.
fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomChange {
    room: String,
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "nullable")]
    max_volume: Option<Option<u8>>,
    /// The room's trim for the format in use.
    #[serde(default, deserialize_with = "nullable")]
    trim_ms: Option<Option<u64>>,
}

fn change_room(request: &Request, state: &State) -> Result<Value> {
    let change: RoomChange = body(request)?;
    state.shared.update(|config| {
        let format = config.encoding.format;
        let room = config.room_mut(&change.room);
        if let Some(enabled) = change.enabled {
            room.enabled = enabled;
        }
        if let Some(max_volume) = change.max_volume {
            room.max_volume = max_volume;
        }
        if let Some(trim) = change.trim_ms {
            if !format.supports_trim() {
                bail!("mp3 is not trimmed");
            }
            room.set_trim(format, trim.map(Duration::from_millis));
        }
        Ok(())
    })?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeChange {
    room: String,
    volume: Option<u8>,
    muted: Option<bool>,
}

fn set_volume(request: &Request, state: &State) -> Result<Value> {
    let change: VolumeChange = body(request)?;
    let snapshot = state.shared.snapshot();
    let room = snapshot.rooms.iter().find(|r| r.name == change.room).context("that room is not known")?;
    let player = room.player().context("that room has no address")?;
    if let Some(volume) = change.volume {
        control::set_room_volume(&player, volume)?;
    }
    if let Some(muted) = change.muted {
        control::set_room_mute(&player, muted)?;
    }
    let mut volumes = lock(&state.volumes);
    let entry = volumes.entry(room.name.clone()).or_insert((0, false));
    if let Some(volume) = change.volume {
        entry.0 = volume.min(100);
    }
    if let Some(muted) = change.muted {
        entry.1 = muted;
    }
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayerId {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayerChange {
    id: String,
    enabled: bool,
}

/// Offers a Music Assistant player as an output, or no longer.
fn change_player(request: &Request, state: &State) -> Result<Value> {
    let change: PlayerChange = body(request)?;
    state.shared.update(|config| {
        let players = &mut config.music_assistant.players;
        players.retain(|id| *id != change.id);
        if change.enabled {
            players.push(change.id);
        }
        Ok(())
    })?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayerVolumeChange {
    id: String,
    volume: Option<u8>,
    muted: Option<bool>,
}

fn set_player_volume(request: &Request, state: &State) -> Result<Value> {
    let change: PlayerVolumeChange = body(request)?;
    let music = state.shared.snapshot().music_assistant.context("Music Assistant is not set up")?;
    let player = music.players.iter().find(|p| p.id == change.id).context("that player is not known")?;
    let settings = state.shared.config().music_assistant;
    let (address, _) = settings.server().context("Music Assistant is not set up")?;
    let api = Api::new(address, settings.token);
    let volume = change.volume.map(|v| v.min(100));
    if let Some(volume) = volume {
        api.set_volume(&player.id, player.group, volume)?;
    }
    if let Some(muted) = change.muted {
        api.set_mute(&player.id, player.group, muted)?;
    }
    command(state, Command::PlayerLevel { id: change.id, volume, muted: change.muted })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputChoice {
    /// A room's or player's output, or nothing to go back to this PC's own output.
    sink: Option<String>,
}

/// Makes a room the PC's sound output, or goes back to the PC's own.
fn set_output(request: &Request, state: &State) -> Result<Value> {
    let choice: OutputChoice = body(request)?;
    let snapshot = state.shared.snapshot();
    match choice.sink {
        Some(sink) => {
            let players = snapshot.music_assistant.iter().flat_map(|m| &m.players).filter_map(|p| p.sink.as_ref());
            if !snapshot.rooms.iter().filter_map(|r| r.sink.as_ref()).chain(players).any(|s| *s == sink) {
                bail!("that is not one of Klinke's outputs");
            }
            // Coming from the PC's own output: note what the user had chosen
            // there, to go back to exactly that.
            let from_own = routing::default_sink().is_ok_and(|current| !routing::is_ours(&current));
            if from_own {
                *lock(&state.before_room) = Some(routing::chosen_default_sink());
            }
            routing::set_default_sink(&sink)?;
        }
        None => {
            let chosen = lock(&state.before_room).take().unwrap_or(routing::ChosenDefault::Unknown);
            let own = snapshot.local_output.map(|o| o.name);
            routing::restore_default_sink(&chosen, own.as_deref())?;
        }
    }
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomName {
    room: String,
}

fn room_command(request: &Request, state: &State, make: impl FnOnce(String) -> Command) -> Result<Value> {
    let name: RoomName = body(request)?;
    command(state, make(name.room))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalibrationRequest {
    room: String,
    mic: Option<String>,
}

fn start_calibration(request: &Request, state: &State) -> Result<Value> {
    let wanted: CalibrationRequest = body(request)?;
    if state.shared.calibration().is_some_and(|c| c.running && !c.automatic) {
        bail!("a calibration is already running");
    }
    command(state, Command::Calibrate { room: wanted.room, mic: wanted.mic.filter(|m| !m.is_empty()) })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Autostart {
    enabled: bool,
}

fn set_autostart(request: &Request) -> Result<Value> {
    let wanted: Autostart = body(request)?;
    service::set_autostart(wanted.enabled)?;
    if wanted.enabled && !instance::in_flatpak() {
        let _ = service::install_menu_entry();
    }
    Ok(json!({ "ok": true, "autostart": service::state() }))
}

/// Reads the rooms' volumes while the panel is being looked at.
fn volume_loop(state: &State) {
    let mut last = Instant::now() - VOLUME_INTERVAL;
    let mut music_due = false;
    while !state.stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));
        let watched = lock(&state.last_viewed).is_some_and(|at| at.elapsed() < WATCHED_FOR);
        if !watched || last.elapsed() < VOLUME_INTERVAL {
            continue;
        }
        let snapshot = state.shared.snapshot();
        if snapshot.music_assistant.is_some() {
            // The service reads its players' volumes; every other time will do.
            music_due = !music_due;
            if music_due {
                state.shared.command(Command::ReadPlayers);
            }
        }
        let rooms = snapshot.rooms;
        // In parallel: one unreachable speaker must not hold up the others.
        let read: Vec<(String, (u8, bool))> = thread::scope(|scope| {
            let readers: Vec<_> = rooms
                .iter()
                .filter(|room| !room.missing)
                .filter_map(|room| Some((room.name.clone(), room.player()?)))
                .map(|(name, player)| scope.spawn(move || control::get_room_volume(&player).ok().map(|v| (name, v))))
                .collect();
            readers.into_iter().filter_map(|reader| reader.join().ok().flatten()).collect()
        });
        let mut volumes = lock(&state.volumes);
        volumes.retain(|name, _| rooms.iter().any(|r| &r.name == name));
        volumes.extend(read);
        drop(volumes);
        last = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speakers::Service;
    use std::io::{Read, Write};

    /// Sends one request to the panel and returns status and body.
    fn send(panel: &Panel, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(panel.address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\n");
        if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("Host")) {
            request.push_str(&format!("Host: 127.0.0.1:{}\r\n", panel.address.port()));
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (status, body)
    }

    fn panel() -> (Panel, Service) {
        let service = Service::new(Config::default(), None, Vec::new());
        (Panel::start(service.shared(), 0).unwrap(), service)
    }

    const JSON: (&str, &str) = ("Content-Type", "application/json");

    #[test]
    fn serves_the_page_and_the_state() {
        let (panel, _service) = panel();
        let (status, page) = send(&panel, "GET", "/", &[], "");
        assert_eq!(status, 200);
        assert!(page.contains("<title>Klinke</title>"), "the page is served");

        let (status, body) = send(&panel, "GET", "/api/state", &[], "");
        assert_eq!(status, 200, "{body}");
        let state: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["snapshot"]["phase"], "starting");
        assert_eq!(state["format"], "wav");

        let (status, body) = send(&panel, "GET", "/api/config", &[], "");
        assert_eq!(status, 200);
        let config: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(config["config"]["network"]["port"], 8000);
        assert_eq!(send(&panel, "GET", "/nothing", &[], "").0, 404);
    }

    #[test]
    fn a_link_from_elsewhere_opens_the_page_and_nothing_more() {
        let (panel, _service) = panel();
        let from_elsewhere = |path: &str, mode: &str, dest: &str| {
            let headers = [("Sec-Fetch-Site", "same-site"), ("Sec-Fetch-Mode", mode), ("Sec-Fetch-Dest", dest)];
            send(&panel, "GET", path, &headers, "").0
        };
        assert_eq!(from_elsewhere("/", "navigate", "document"), 200);
        assert_eq!(from_elsewhere("/", "navigate", "iframe"), 403);
        assert_eq!(from_elsewhere("/", "no-cors", "empty"), 403);
        assert_eq!(from_elsewhere("/api/state", "navigate", "document"), 403);
    }

    #[test]
    fn other_sites_are_turned_away() {
        let (panel, _service) = panel();
        let port = panel.address.port();
        // DNS rebinding: the browser thinks it talks to evil.example.
        assert_eq!(send(&panel, "GET", "/api/state", &[("Host", "evil.example")], "").0, 403);
        // A page from another origin calling in.
        assert_eq!(send(&panel, "POST", "/api/rescan", &[JSON, ("Origin", "https://evil.example")], "{}").0, 403);
        assert_eq!(send(&panel, "GET", "/api/state", &[("Sec-Fetch-Site", "cross-site")], "").0, 403);
        // A plain form cannot send JSON.
        let form = ("Content-Type", "application/x-www-form-urlencoded");
        assert_eq!(send(&panel, "POST", "/api/quit", &[form], "").0, 415);
        // The page itself is welcome, under either name.
        let own = format!("http://localhost:{port}");
        let local = format!("localhost:{port}");
        let headers = [JSON, ("Origin", own.as_str()), ("Host", local.as_str()), ("Sec-Fetch-Site", "same-origin")];
        assert_eq!(send(&panel, "POST", "/api/rescan", &headers, "{}").0, 200);
    }

    #[test]
    fn bad_changes_are_refused_with_a_reason() {
        let (panel, _service) = panel();
        let (status, body) = send(&panel, "PUT", "/api/config", &[JSON], r#"{"encoding":{"format":"flac"}}"#);
        assert_eq!(status, 400);
        assert!(body.contains("flac"), "{body}");
        let (status, body) = send(&panel, "PUT", "/api/config", &[JSON], r#"{"volume":{"max":0}}"#);
        assert_eq!(status, 400);
        assert!(body.contains("between 1 and 100"), "{body}");
        let (status, body) = send(&panel, "POST", "/api/volume", &[JSON], r#"{"room":"Nowhere","volume":10}"#);
        assert_eq!(status, 400);
        assert!(body.contains("not known"), "{body}");
        assert_eq!(send(&panel, "POST", "/api/output", &[JSON], r#"{"sink":"alsa_output.pci"}"#).0, 400);
        assert_eq!(send(&panel, "POST", "/api/room", &[JSON], r#"{"room":"x","surprise":1}"#).0, 400);
    }

    #[test]
    fn the_token_does_not_leave_the_service() {
        let mut config = Config::default();
        config.music_assistant.token = "secret-token".into();
        let service = Service::new(config, None, Vec::new());
        let panel = Panel::start(service.shared(), 0).unwrap();
        for path in ["/api/config", "/api/state", "/api/system"] {
            let (status, body) = send(&panel, "GET", path, &[], "");
            assert_eq!(status, 200);
            assert!(!body.contains("secret-token"), "{path}: {body}");
        }
        assert!(send(&panel, "GET", "/api/config", &[], "").1.contains(TOKEN_KEPT));
        let (status, body) = send(&panel, "POST", "/api/player/volume", &[JSON], r#"{"id":"x","volume":10}"#);
        assert_eq!(status, 400);
        assert!(body.contains("not set up"), "{body}");
    }

    #[test]
    fn a_cleared_setting_differs_from_one_not_mentioned() {
        let change: RoomChange = serde_json::from_str(r#"{"room":"Bad","max_volume":null}"#).unwrap();
        assert_eq!(change.max_volume, Some(None));
        assert_eq!(change.trim_ms, None);
        assert_eq!(change.enabled, None);
        let change: RoomChange = serde_json::from_str(r#"{"room":"Bad","trim_ms":250,"enabled":false}"#).unwrap();
        assert_eq!(change.trim_ms, Some(Some(250)));
        assert_eq!(change.enabled, Some(false));
    }
}
