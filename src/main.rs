//! Klinke: play what the PC plays, or one application, on Sonos
//! speakers.

mod actions;
mod audio;
mod calibrate;
mod config;
mod doctor;
mod format;
mod instance;
mod live;
mod logbuf;
mod ma;
mod measure;
mod net;
mod probe;
mod panel;
mod server;
mod service;
mod setup;
mod sonos;
mod speakers;
mod tray;
mod volume;

use std::io::{IsTerminal, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::process::CommandExt;
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgAction, Args, Parser, Subcommand};
use log::{debug, info, warn};

use audio::encoder::Encoder;
use audio::routing::{self, Events, VirtualSink};
use audio::trim::TrimPlan;
use config::{Config, Source};
use format::Format;
use panel::Panel;
use server::{Broadcast, LISTENER_QUEUE, StreamServer};
use sonos::topology::{self, Room};
use sonos::{control, ssdp};
use speakers::{Exit, RoomState, Service, Snapshot};
use volume::VolumeLink;

const SONOS_PORT: u16 = 1400;

#[derive(Parser)]
#[command(
    name = "klinke",
    version,
    about = "Play what your Linux PC plays on Sonos speakers",
    after_help = "New here? Run `klinke setup`. It finds your speakers and gets everything going."
)]
struct Cli {
    /// Show more detail (-v debug, -vv trace)
    #[arg(short, long, action = ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Set Klinke up: find the speakers, choose the sound, run it in the background
    Setup {
        /// Take the suggested answer to every question
        #[arg(short, long)]
        yes: bool,
        /// Do not install the background service
        #[arg(long)]
        no_service: bool,
    },
    /// Open the control panel in the browser
    Open,
    /// Show what Klinke is doing
    Status,
    /// Check everything Klinke depends on, and say how to fix what is missing
    Doctor,
    /// Show or change the settings
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Offer every Sonos room as a sound output; this is what runs in the background
    #[command(visible_alias = "run")]
    Speakers(SpeakersArgs),
    /// Stream to one room until Ctrl+C, without the background service
    Stream(StreamArgs),
    /// Start the background service
    Start,
    /// Stop the background service
    Stop,
    /// Install the background service and the menu entry (setup does this too)
    Install {
        /// Install it, but do not start it now
        #[arg(long)]
        no_start: bool,
    },
    /// Stop and remove the background service and the menu entry
    Uninstall,
    /// List the Sonos rooms on the local network
    Scan {
        /// Seconds to wait for speakers to answer
        #[arg(long, default_value_t = 3)]
        timeout: u64,
    },
    /// List applications that are playing audio (names for --app)
    Apps,
    /// List the audio devices `stream --source` can capture
    Devices,
    /// Show or set a room's Sonos volume (moves the whole group)
    Volume {
        #[command(flatten)]
        target: Target,
        /// New volume 0-100, or +N / -N to change it
        #[arg(allow_negative_numbers = true)]
        level: Option<String>,
    },
    /// Find how far a room's delay can be cut: silently, or with a microphone
    Calibrate(CalibrateArgs),
    /// Remove a Klinke virtual output left behind by a crash
    Restore,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Show every option and its value
    Show,
    /// Print where the settings file is
    Path,
    /// Print one option, e.g. `get encoding.format`
    Get { key: String },
    /// Change one option, e.g. `set encoding.format wav` or `set rooms.Kitchen.max_volume 60`
    Set { key: String, value: String },
    /// Put one option back to its default
    Unset { key: String },
    /// Open the settings file in your editor
    Edit,
    /// Start afresh with the default settings
    Reset,
}

#[derive(Args)]
struct Target {
    /// Room name as listed by `scan`; a room inside a group selects the group
    #[arg(short, long)]
    room: Option<String>,
    /// Address of a speaker in the room, when discovery cannot find it
    #[arg(long, conflicts_with = "room")]
    ip: Option<IpAddr>,
}

#[derive(Args)]
struct StreamArgs {
    #[command(flatten)]
    target: Target,
    /// Stream only this application (see `klinke apps`); repeat for more
    #[arg(short, long = "app", value_name = "NAME")]
    apps: Vec<String>,
    /// Keep playing on this PC too: capture the current output instead of redirecting it
    #[arg(long, conflicts_with_all = ["apps", "source"])]
    keep_local: bool,
    /// Capture this device instead: an output, or an input such as a line-in.
    /// Part of its name is enough (see `klinke devices`)
    #[arg(short, long, value_name = "DEVICE", conflicts_with = "apps")]
    source: Option<String>,
    #[command(flatten)]
    encoding: EncodingArgs,
    /// Serve the stream and print its URL without telling a speaker to play it
    #[arg(long)]
    serve_only: bool,
}

#[derive(Args)]
struct SpeakersArgs {
    /// Only offer this room (as listed by `scan`); repeat for more. Default: every room that is on in the settings
    #[arg(short, long = "room", value_name = "NAME")]
    rooms: Vec<String>,
    #[command(flatten)]
    encoding: EncodingArgs,
    /// Seconds an output has to be quiet before its speaker is released
    #[arg(long, value_name = "SECONDS")]
    idle: Option<u64>,
    /// Run without the control panel
    #[arg(long)]
    no_panel: bool,
}

#[derive(Args)]
struct CalibrateArgs {
    #[command(flatten)]
    target: Target,
    /// Beep and listen with a microphone near the speaker, instead of
    /// measuring silently: part of its name (see `klinke devices`), or
    /// nothing for the one in the settings, else the default input. AAC
    /// always needs one
    #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
    mic: Option<String>,
    /// Format to calibrate for; trims are kept per format [default: wav]
    #[arg(short, long, value_enum)]
    format: Option<Format>,
    /// Bitrate in kbps (aac 64-320)
    #[arg(short, long)]
    bitrate: Option<u32>,
    /// Port for the HTTP stream; a free one is used if it is taken
    #[arg(long)]
    port: Option<u16>,
}

/// Options that override the settings for this run.
#[derive(Args)]
struct EncodingArgs {
    /// Audio format sent to Sonos [default: from the settings, at first wav]
    #[arg(short, long, value_enum)]
    format: Option<Format>,
    /// Bitrate in kbps (aac 64-320, default 256; mp3 default 320)
    #[arg(short, long)]
    bitrate: Option<u32>,
    /// Sample rate in Hz: 44100 or 48000
    #[arg(long, value_name = "HZ")]
    sample_rate: Option<u32>,
    /// Milliseconds of the speaker's start-up buffer to skip once it plays,
    /// to cut the delay (default: what `calibrate` found for the room, else
    /// wav 0, aac 6500; 0 turns it off). Too much makes the speaker drop out.
    #[arg(long, value_name = "MS")]
    trim: Option<u64>,
    /// Port for the HTTP stream; a free one is used if it is taken
    #[arg(long)]
    port: Option<u16>,
}

impl EncodingArgs {
    /// Puts the options given on the command line over the settings.
    fn apply(&self, config: &mut Config) -> Result<()> {
        if let Some(port) = self.port {
            config.network.port = port;
            // Keep the panel out of the way of a port chosen by hand.
            if config.panel.port == port {
                config.panel.port = if port == u16::MAX { port - 1 } else { port + 1 };
            }
        }
        config.override_encoding(self.format, self.bitrate, self.sample_rate)?;
        if self.trim.is_some_and(|ms| ms > 0) && !config.encoding.format.supports_trim() {
            warn!("--trim does not work with mp3; use aac or wav for a short delay");
        }
        Ok(())
    }

    fn trim(&self) -> Option<Duration> {
        self.trim.map(Duration::from_millis)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8) {
    let level = match verbose {
        0 => "klinke=info",
        1 => "klinke=debug",
        _ => "klinke=trace,ureq=debug",
    };
    let mut builder = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level));
    if verbose > 0 {
        builder.format_timestamp_millis();
    } else {
        builder.format_timestamp_secs();
    }
    // Through the tee, so that the control panel can show the latest lines.
    builder.format_target(false).target(env_logger::Target::Pipe(Box::new(logbuf::Tee))).init();
}

fn run(command: Option<Command>) -> Result<()> {
    match command {
        None => overview(),
        Some(Command::Setup { yes, no_service }) => setup::run(&setup::Options { yes, no_service }),
        Some(Command::Open) => open(),
        Some(Command::Status) => status(),
        Some(Command::Doctor) => doctor(),
        Some(Command::Config { action }) => configure(action.unwrap_or(ConfigAction::Show)),
        Some(Command::Speakers(args)) => speakers(args),
        Some(Command::Stream(args)) => stream(args),
        Some(Command::Start) => start(),
        Some(Command::Stop) => stop(),
        Some(Command::Install { no_start }) => install(!no_start),
        Some(Command::Uninstall) => uninstall(),
        Some(Command::Scan { timeout }) => scan(Duration::from_secs(timeout.max(1))),
        Some(Command::Apps) => apps(),
        Some(Command::Devices) => devices(),
        Some(Command::Volume { target, level }) => volume(&target, level.as_deref()),
        Some(Command::Calibrate(args)) => calibrate(args),
        Some(Command::Restore) => restore(),
    }
}

/// `klinke` on its own: where things stand and what to do next.
fn overview() -> Result<()> {
    println!("Klinke {}: play this PC's sound on Sonos speakers\n", env!("CARGO_PKG_VERSION"));
    if instance::is_locked() {
        return status();
    }
    let set_up = Config::path().is_file() || service::state().installed;
    if !set_up {
        println!("Klinke is not set up yet.");
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            println!("Setup finds your speakers and gets everything going. It takes a minute.\n");
            return setup::run(&setup::Options { yes: false, no_service: false });
        }
        println!("Run `klinke setup` to find your speakers and get everything going.");
        return Ok(());
    }
    println!("Klinke is not running.");
    if service::state().installed {
        println!("  klinke start      start it in the background");
    } else {
        println!("  klinke install    run it in the background, now and at every login");
        println!("  klinke speakers   run it in this terminal");
    }
    println!("  klinke doctor     check that everything it needs is there");
    println!("  klinke --help     everything else");
    Ok(())
}

fn discover_rooms(timeout: Duration) -> Result<Vec<Room>> {
    let speakers = ssdp::scan(timeout)?;
    if speakers.is_empty() {
        bail!(
            "no Sonos speakers answered. Check that this machine is on the same network as the \
             speakers, or pass --ip with a speaker's address"
        );
    }
    debug!("Discovered {} player(s)", speakers.len());
    Ok(topology::resolve(&speakers))
}

fn scan(timeout: Duration) -> Result<()> {
    let rooms = discover_rooms(timeout)?;
    let width = rooms.iter().map(|r| r.name.chars().count()).max().unwrap_or(0).max(4);
    println!("{:<width$}  {:<15}  GROUP MEMBERS", "ROOM", "ADDRESS");
    for room in &rooms {
        let members = if room.member_names.len() > 1 { room.member_names.join(", ") } else { String::new() };
        println!("{:<width$}  {:<15}  {members}", room.name, room.coordinator.ip.to_string());
    }
    Ok(())
}

fn apps() -> Result<()> {
    let streams = routing::list_streams()?;
    if streams.is_empty() {
        println!("No application is playing audio right now.");
        return Ok(());
    }
    let sinks = routing::list_sinks()?;
    let output_name = |index: u32| {
        sinks
            .iter()
            .find(|s| s.index == index)
            .map_or_else(|| format!("#{index}"), |s| s.description.clone())
    };
    let width = streams.iter().map(|s| s.label().chars().count()).max().unwrap_or(0).max(11);
    println!("{:<width$}  {:<20}  OUTPUT", "APPLICATION", "PROGRAM");
    for stream in &streams {
        let program = if stream.app_id.is_empty() { &stream.binary } else { &stream.app_id };
        println!("{:<width$}  {:<20}  {}", stream.label(), program, output_name(stream.sink));
    }
    Ok(())
}

fn devices() -> Result<()> {
    let devices = routing::list_devices()?;
    let default_output = routing::default_sink().unwrap_or_default();
    let default_input = routing::default_source().unwrap_or_default();
    let width = devices.iter().map(|d| d.description.chars().count()).max().unwrap_or(0).max(6);
    println!("{:<6}  {:<width$}  NAME", "KIND", "DEVICE");
    for device in &devices {
        let kind = if device.input { "input" } else { "output" };
        let default = if device.name == default_output || device.name == default_input { "  (default)" } else { "" };
        println!("{kind:<6}  {:<width$}  {}{default}", device.description, device.name);
    }
    println!("\nCapture one with `klinke stream --source DEVICE`; part of a name is enough.");
    println!("An output keeps playing on the PC as well. An input, such as a line-in, is sent as it comes in.");
    Ok(())
}

/// Finds the room to talk to. Transport commands only work on a group's
/// coordinator, so even with --ip the topology is consulted.
fn resolve_target(target: &Target, default_room: Option<&str>) -> Result<Room> {
    if let Some(ip) = target.ip {
        let speaker = ssdp::lookup(ip, SONOS_PORT)?;
        let rooms = match topology::fetch_zone_group_state(&speaker).and_then(|xml| topology::parse_zone_group_state(&xml)) {
            Ok(groups) => topology::rooms_from_groups(&groups),
            Err(e) => {
                warn!("Could not read the topology from {ip} ({e:#}); using that player directly");
                Vec::new()
            }
        };
        let room = rooms
            .into_iter()
            .find(|r| r.member_uuids.iter().any(|u| u.eq_ignore_ascii_case(&speaker.uuid)))
            .unwrap_or_else(|| Room::single(speaker));
        return Ok(room);
    }
    let Some(query) = target.room.as_deref().or(default_room) else {
        bail!("choose a room with --room NAME (see `klinke scan`) or --ip ADDRESS");
    };
    let rooms = discover_rooms(Duration::from_secs(3))?;
    topology::find_room(&rooms, query).cloned()
}

fn remove_leftovers() {
    match routing::remove_leftovers() {
        Ok(0) => {}
        Ok(removed) => warn!("Removed {removed} Klinke output(s) left over from an earlier run"),
        Err(e) => debug!("Could not look for leftover outputs: {e:#}"),
    }
}

fn stream(args: StreamArgs) -> Result<()> {
    let mut config = Config::load_or_default();
    args.encoding.apply(&mut config)?;
    let _instance = instance::lock()?;
    let encoding = config.encoding();
    let format = encoding.format;

    let wanted_source = if args.keep_local {
        Source::DefaultOutput
    } else if let Some(source) = &args.source {
        Source::parse(source)
    } else if !args.apps.is_empty() {
        // Single applications are captured by moving them to a virtual output.
        Source::Virtual
    } else {
        Source::parse(&config.stream.source)
    };

    let room = if args.serve_only { None } else { Some(resolve_target(&args.target, config.stream.room.as_deref())?) };
    let (trim, _) = config.trim(args.encoding.trim(), room.as_ref().map(|r| r.coordinator.name.as_str()), format);
    if let Some(room) = &room {
        info!("Target: {} (coordinator {}), trimming {} ms", room.name, room.coordinator.ip, trim.as_millis());
    }
    let stop = stop_flag()?;
    remove_leftovers();

    // Everything below cleans up after itself when dropped, including on an
    // early return with an error.
    let mut virtual_sink = None;
    let (source, source_label) = match wanted_source {
        Source::DefaultOutput => {
            let sink = routing::default_sink()?;
            info!("Capturing {sink}; it keeps playing locally as well");
            (format!("{sink}.monitor"), "Whole system".to_string())
        }
        Source::Device(name) => {
            let devices = routing::list_devices()?;
            let device = routing::find_device(&devices, &name)?;
            let what = if device.input { "the input" } else { "the output" };
            info!("Capturing {what} {}", device.description);
            (device.source(), device.description.clone())
        }
        Source::Virtual => {
            let mut sink = VirtualSink::create(encoding.sample_rate)?;
            if args.apps.is_empty() {
                sink.route_everything()?;
            } else if sink.capture_new_streams(|s| args.apps.iter().any(|a| s.matches(a)))?.is_empty() {
                warn!(
                    "No audio from {} right now; it will be picked up when it starts playing",
                    args.apps.join(", ")
                );
            }
            let source = format!("{}.monitor", sink.name());
            virtual_sink = Some(sink);
            let label = if args.apps.is_empty() { "Whole system".to_string() } else { args.apps.join(", ") };
            (source, label)
        }
    };

    let broadcast = Broadcast::new(LISTENER_QUEUE);
    let mut encoder = Encoder::start_source(&source, encoding, config.capture_block(), Arc::clone(&broadcast))?;

    let bind_ip = match (config.fixed_address(), &room) {
        (Some(address), _) => IpAddr::V4(address),
        (None, Some(room)) => net::local_ip_for(room.coordinator.ip)?,
        (None, None) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    };
    let mut server = StreamServer::start(bind_ip, config.network.port)?;
    let path = server.add_stream(encoding, TrimPlan::new(trim, config.silence_wait()), broadcast);
    let url_ip = if bind_ip.is_unspecified() {
        net::primary_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
    } else {
        bind_ip
    };
    let url = server.url(&path, url_ip);

    let description = encoding.describe();
    let mut link = None;
    match &room {
        Some(room) => {
            let title = format!("Klinke - {source_label} from {}", net::hostname());
            control::set_uri_and_play(&room.coordinator, &url, format, &title)?;
            println!("Streaming {source_label} to {} as {description}. Press Ctrl+C to stop.", room.name);
            // The volume keys act on the Klinke output; pass that on to the room.
            if let Some(sink) = &virtual_sink
                && config.volume.sync
            {
                let max = config.max_volume(&room.coordinator.name);
                link = Some((sink.name().to_string(), VolumeLink::start(sink.name(), room.coordinator.clone(), max)));
            }
        }
        None => println!("Serving {source_label} as {description} at {url}\nPress Ctrl+C to stop."),
    }

    let session = Session {
        server: &server,
        path: &path,
        room: room.as_ref(),
        apps: &args.apps,
    };
    let outcome = session.supervise(&stop, &mut encoder, virtual_sink.as_mut(), link.as_mut());

    if let Some(room) = &room
        && !outcome.speaker_moved_on
    {
        control::stop_if_playing(&room.coordinator, &path, &room.name);
    }
    encoder.stop();
    server.shutdown();
    drop(virtual_sink);
    outcome.result
}

/// Set by Ctrl+C or SIGTERM.
fn stop_flag() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst)).context("could not install the Ctrl+C handler")?;
    Ok(stop)
}

fn speakers(args: SpeakersArgs) -> Result<()> {
    let loaded = Config::load();
    if let Some(error) = &loaded.error {
        warn!("{error}");
    }
    // What is given here applies until the settings are changed, in the
    // panel or in the file.
    let mut config = loaded.config;
    args.encoding.apply(&mut config)?;
    if let Some(trim) = args.encoding.trim {
        config.latency.trim_ms = Some(trim);
        if config.latency.mode == config::DelayMode::Stable {
            config.latency.mode = config::DelayMode::Low;
        }
    }
    if let Some(idle) = args.idle {
        config.outputs.idle_seconds = idle.max(1);
    }
    if args.no_panel {
        config.panel.enabled = false;
    }
    config.validate()?;

    let instance = instance::lock()?;
    let stop = stop_flag()?;
    remove_leftovers();

    let service = Service::new(config.clone(), loaded.error, args.rooms);
    let panel = if config.panel.enabled {
        Panel::start(service.shared(), config.panel.port).map_err(|e| warn!("No control panel: {e:#}")).ok()
    } else {
        None
    };
    let panel_url = panel.as_ref().map(Panel::url);
    instance::announce(panel_url.clone());
    println!("Klinke is running. Your rooms appear as sound outputs; pick one and play something.");
    if let Some(url) = &panel_url {
        println!("Control panel: {url}");
    }
    if std::io::stdout().is_terminal() {
        println!("Press Ctrl+C to stop.");
    }

    let tray = tray::TrayIcon::start(service.shared()).map_err(|e| warn!("No tray icon: {e:#}")).ok();
    let exit = service.run(&stop);
    drop(tray);
    drop(panel);
    instance::withdraw();
    if exit == Exit::Restart {
        // The same program with the same options, in the same process, so
        // that whoever started it (systemd, a terminal) notices nothing.
        drop(instance);
        let program = match service::started_as() {
            Some(program) => program,
            None => std::env::current_exe().context("could not find Klinke's own path")?,
        };
        let error = std::process::Command::new(program).args(std::env::args_os().skip(1)).exec();
        return Err(error).context("could not restart");
    }
    Ok(())
}

fn calibrate(args: CalibrateArgs) -> Result<()> {
    let mut config = Config::load_or_default();
    if let Some(port) = args.port {
        config.network.port = port;
    }
    // Trims are kept per format, and WAV is what calibrating is mostly for.
    config.override_encoding(Some(args.format.unwrap_or(Format::Wav)), args.bitrate, None)?;
    if instance::running().is_some() {
        bail!(
            "Klinke is running in the background and has the speakers. Calibrate from the control panel \
             (`klinke open`, then the room's \"Calibrate\"), or stop it first with `klinke stop`"
        );
    }
    let _instance = instance::lock()?;
    let room = resolve_target(&args.target, None)?;
    let stop = stop_flag()?;
    remove_leftovers();
    calibrate::run(&room, &config, args.mic.as_deref(), &stop)
}

struct Outcome {
    result: Result<()>,
    /// The speaker was switched to something else, so it must not be stopped.
    speaker_moved_on: bool,
}

struct Session<'a> {
    server: &'a StreamServer,
    path: &'a str,
    room: Option<&'a Room>,
    apps: &'a [String],
}

impl Session<'_> {
    fn supervise(
        &self,
        stop: &AtomicBool,
        encoder: &mut Encoder,
        mut sink: Option<&mut VirtualSink>,
        mut link: Option<&mut (String, VolumeLink)>,
    ) -> Outcome {
        let started = Instant::now();
        let mut last_stream_check = Instant::now();
        let mut warned_no_client = false;
        let mut ever_connected = false;
        let mut away_since: Option<Instant> = None;
        // Volume changes on the Klinke output arrive as events.
        let mut events = if link.is_some() { Events::subscribe().map_err(|e| warn!("{e:#}")).ok() } else { None };

        loop {
            if stop.load(Ordering::SeqCst) {
                info!("Stopping");
                return Outcome { result: Ok(()), speaker_moved_on: false };
            }
            if !encoder.is_running() {
                return Outcome {
                    result: Err(anyhow!("ffmpeg stopped unexpectedly; see its message above")),
                    speaker_moved_on: false,
                };
            }
            let waited = events.as_ref().map(|e| e.receiver.recv_timeout(Duration::from_millis(250)));
            let changed = match waited {
                Some(Ok(())) => true,
                Some(Err(RecvTimeoutError::Timeout)) => false,
                Some(Err(RecvTimeoutError::Disconnected)) => {
                    // The sound server went away; ffmpeg will notice as well.
                    events = None;
                    false
                }
                None => {
                    thread::sleep(Duration::from_millis(250));
                    false
                }
            };
            if let Some((name, link)) = link.as_deref_mut() {
                if changed
                    && let Ok(sinks) = routing::list_sinks()
                    && let Some(info) = sinks.iter().find(|s| &s.name == name)
                {
                    link.sink_changed(info);
                }
                link.poll(Instant::now());
            }

            // Applications that start playing later get picked up as well.
            if let Some(sink) = sink.as_deref_mut()
                && last_stream_check.elapsed() >= Duration::from_secs(2)
            {
                last_stream_check = Instant::now();
                let checked = sink.capture_new_streams(|s| self.apps.is_empty() || self.apps.iter().any(|a| s.matches(a)));
                if let Err(e) = checked {
                    debug!("Checking for new audio streams failed: {e:#}");
                }
            }

            let Some(room) = self.room else { continue };
            if self.server.client_count(self.path) > 0 {
                ever_connected = true;
                away_since = None;
                continue;
            }
            if !ever_connected {
                if !warned_no_client && started.elapsed() > Duration::from_secs(10) {
                    warned_no_client = true;
                    let port = self.server.local_addr().port();
                    let fix = speakers::firewall_fix(port, room.coordinator.ip);
                    warn!("{}", speakers::firewall_hint(&room.name, port, fix.as_deref()));
                }
                continue;
            }
            // The speaker was listening and has gone. It normally reconnects
            // within a second or two; if not, someone has picked another source.
            let since = *away_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(10) {
                away_since = Some(Instant::now());
                if !control::plays(&room.coordinator, self.path) {
                    info!("{} has switched to another source; stopping", room.name);
                    return Outcome { result: Ok(()), speaker_moved_on: true };
                }
                debug!("{} still has the stream selected; waiting for it", room.name);
            }
        }
    }
}

fn volume(target: &Target, level: Option<&str>) -> Result<()> {
    let room = resolve_target(target, Config::load_or_default().stream.room.as_deref())?;
    let current = control::get_volume(&room.coordinator)?;
    let Some(level) = level else {
        println!("{}: {current}", room.name);
        return Ok(());
    };
    let new = parse_level(level, current)?;
    control::set_volume(&room.coordinator, new)?;
    println!("{}: {current} -> {new}", room.name);
    Ok(())
}

fn parse_level(text: &str, current: u8) -> Result<u8> {
    let text = text.trim();
    let relative = text.starts_with('+') || text.starts_with('-');
    let value: i32 = text
        .parse()
        .map_err(|_| anyhow!("volume must be 0-100, +N or -N, not {text:?}"))?;
    if relative {
        return Ok((i32::from(current) + value).clamp(0, 100) as u8);
    }
    if !(0..=100).contains(&value) {
        bail!("volume must be between 0 and 100, not {value}");
    }
    Ok(value as u8)
}

fn restore() -> Result<()> {
    // A running stream's output is not a leftover.
    let _instance = instance::lock()?;
    match routing::remove_leftovers()? {
        0 => println!("Nothing to clean up."),
        n => println!("Removed {n} leftover Klinke output(s)."),
    }
    Ok(())
}

fn doctor() -> Result<()> {
    println!("Checking what Klinke needs (this takes a few seconds)…\n");
    let checks = doctor::run(&Config::load().config);
    for check in &checks {
        println!("{}", check.line());
    }
    let problems = checks.iter().filter(|c| c.level == doctor::Level::Problem).count();
    println!();
    match problems {
        0 => println!("Nothing stands in the way."),
        1 => println!("One thing has to be fixed, marked ✗ above."),
        n => println!("{n} things have to be fixed, marked ✗ above."),
    }
    Ok(())
}

fn configure(action: ConfigAction) -> Result<()> {
    let path = Config::path();
    match action {
        ConfigAction::Path => println!("{}", path.display()),
        ConfigAction::Show => {
            let loaded = Config::load();
            if let Some(error) = &loaded.error {
                eprintln!("warning: {error}\n");
            }
            let entries = loaded.config.entries();
            let width = entries.iter().map(|(key, _)| key.chars().count()).max().unwrap_or(0);
            for (key, value) in entries {
                println!("{key:<width$}  {value}");
            }
            let file = if loaded.exists { path.display().to_string() } else { format!("{} (not written yet; these are the defaults)", path.display()) };
            println!("\nFile: {file}");
            println!("Change one with `klinke config set KEY VALUE`; the file explains every option.");
        }
        ConfigAction::Get { key } => println!("{}", Config::load_for_editing()?.get(&key)?),
        ConfigAction::Set { key, value } => {
            let mut config = Config::load_for_editing()?;
            config.set(&key, &value)?;
            config.save()?;
            println!("{} = {}", key, config.get(&key)?);
            note_running();
        }
        ConfigAction::Unset { key } => {
            let mut config = Config::load_for_editing()?;
            config.unset(&key)?;
            config.save()?;
            println!("{} = {}", key, config.get(&key).unwrap_or_else(|_| "(removed)".to_string()));
            note_running();
        }
        ConfigAction::Edit => {
            if !path.is_file() {
                Config::load_for_editing()?.save()?;
            }
            let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "xdg-open".to_string());
            let mut words = editor.split_whitespace();
            let program = words.next().unwrap_or("xdg-open");
            let status = std::process::Command::new(program)
                .args(words)
                .arg(&path)
                .status()
                .with_context(|| format!("could not start {program}; set EDITOR, or edit {} yourself", path.display()))?;
            if !status.success() {
                bail!("{program} reported a problem");
            }
            if let Some(error) = Config::load().error {
                bail!("{error}");
            }
            note_running();
        }
        ConfigAction::Reset => {
            if path.is_file() {
                let backup = path.with_extension("toml.old");
                std::fs::rename(&path, &backup).with_context(|| format!("could not move {} away", path.display()))?;
                println!("The old settings are kept as {}", backup.display());
            }
            Config::default().save()?;
            println!("Wrote the default settings to {}", path.display());
            note_running();
        }
    }
    Ok(())
}

/// A running service picks changed settings up by itself.
fn note_running() {
    if instance::running().is_some() {
        println!("The running Klinke applies this within a few seconds.");
    }
}

/// Shows the control panel in its window where there is one that works, or
/// else in the browser.
fn show_panel(url: &str) {
    match service::window_program() {
        Some(program) if opened_window(&program, url) => println!("Opening the control panel: {url}"),
        _ => open_in_browser(url),
    }
}

/// The window says so once it shows the page. One that cannot open (GTK
/// missing, no display, WebKit's sandbox not allowed) ends without a word, the
/// last of these only after a few seconds. One that hands over to a window
/// already open just ends well.
fn opened_window(program: &std::path::Path, url: &str) -> bool {
    let started = std::process::Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    let Ok(mut window) = started else { return false };
    let (says, said) = std::sync::mpsc::channel();
    if let Some(mut output) = window.stdout.take() {
        thread::spawn(move || {
            if output.read(&mut [0; 16]).is_ok_and(|n| n > 0) {
                let _ = says.send(());
            }
        });
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        match window.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if said.try_recv().is_ok() => return true,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
    // Slow, but still at it.
    true
}

fn open_in_browser(url: &str) {
    let opened = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    match opened {
        Ok(_) => println!("Opening the control panel: {url}"),
        Err(_) => println!("Open this in your browser: {url}"),
    }
}

/// Waits for the service to say where its control panel is.
fn wait_until_running(timeout: Duration) -> Option<instance::Running> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(running) = instance::running() {
            return Some(running);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn open() -> Result<()> {
    // From the application menu there is no terminal to read an error in,
    // and nobody to run `setup` first: do what is needed and say what went
    // wrong in a notification.
    let from_menu = !std::io::stdout().is_terminal();
    let opened = open_panel(from_menu);
    if let (true, Err(e)) = (from_menu, &opened) {
        let body = format!("{e:#}. `klinke doctor` in a terminal checks what is missing.");
        speakers::notify(&Config::default(), "Klinke could not start", &body);
        // The notification is sent from a thread; give it a moment.
        thread::sleep(Duration::from_millis(800));
    }
    opened
}

fn open_panel(from_menu: bool) -> Result<()> {
    let came_up = || {
        wait_until_running(Duration::from_secs(10)).context("Klinke did not come up; see `journalctl --user -u klinke -n 30`")
    };
    let running = match instance::running() {
        Some(running) => running,
        None if instance::is_locked() => bail!("a `klinke stream` is running, which has no control panel"),
        None if instance::in_flatpak() => {
            println!("Starting Klinke…");
            start_in_flatpak()?;
            wait_until_running(Duration::from_secs(10)).context("Klinke did not come up")?
        }
        None if service::state().installed => {
            println!("Starting Klinke…");
            service::start()?;
            came_up()?
        }
        // First click on the menu entry after installing a package: run in
        // the background from now on, with every room and the defaults. The
        // panel that opens is where to change that.
        None if from_menu => {
            service::install(true)?;
            came_up()?
        }
        None => bail!(
            "Klinke is not running. Start it with `klinke speakers`, or have it run in the background \
             with `klinke setup`"
        ),
    };
    match running.panel {
        Some(url) => show_panel(&url),
        None => bail!("the control panel is turned off; turn it on with `klinke config set panel.enabled true`"),
    }
    Ok(())
}

/// Without systemd: a process of its own that outlives this one. The sandbox
/// stays for as long as anything runs in it.
fn start_in_flatpak() -> Result<()> {
    std::process::Command::new(service::program()?)
        .arg("speakers")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .context("could not start Klinke in the background")?;
    Ok(())
}

fn start() -> Result<()> {
    if instance::running().is_some() {
        println!("Klinke is already running.");
        return Ok(());
    }
    if instance::in_flatpak() {
        start_in_flatpak()?;
    } else if service::state().installed {
        service::start()?;
    } else {
        bail!("the background service is not installed yet; `klinke install` installs and starts it");
    }
    match wait_until_running(Duration::from_secs(10)) {
        Some(running) => {
            println!("Klinke is running.");
            if let Some(panel) = running.panel {
                println!("Control panel: {panel}");
            }
            Ok(())
        }
        None => bail!("Klinke did not come up; see `journalctl --user -u klinke -n 30`"),
    }
}

fn stop() -> Result<()> {
    let state = service::state();
    if state.active {
        service::stop()?;
        println!("Stopped. It starts again at the next login{}.", if state.enabled { "" } else { " only if you start it" });
        return Ok(());
    }
    match instance::running() {
        Some(running) if instance::in_flatpak() => {
            panel::client::post(&running, "/api/quit", &serde_json::json!({}))?;
            println!("Stopped.");
        }
        Some(running) => {
            // Started in a terminal: ask it to stop, as Ctrl+C would.
            let status = std::process::Command::new("kill").args(["-TERM", &running.pid.to_string()]).status()?;
            if !status.success() {
                bail!("could not stop the Klinke with process id {}", running.pid);
            }
            println!("Stopped.");
        }
        None if instance::is_locked() => bail!("a `klinke stream` is running in a terminal; stop it there with Ctrl+C"),
        None => println!("Klinke is not running."),
    }
    Ok(())
}

fn install(start: bool) -> Result<()> {
    if start && instance::is_locked() && !service::state().active {
        bail!("Klinke is running in a terminal; stop it there first (Ctrl+C), or use `klinke install --no-start`");
    }
    let unit = service::install(start)?;
    println!("Installed the background service ({})", unit.display());
    if let Ok(entry) = service::install_menu_entry() {
        println!("Added Klinke to the application menu ({})", entry.display());
    }
    if start {
        match wait_until_running(Duration::from_secs(10)).and_then(|r| r.panel) {
            Some(panel) => println!("Klinke is running. Control panel: {panel}"),
            None => println!("Klinke was started; `klinke status` shows how it is doing."),
        }
    } else {
        println!("It starts at the next login, or now with `klinke start`.");
    }
    Ok(())
}

fn uninstall() -> Result<()> {
    let removed = service::uninstall()?;
    if removed.is_empty() {
        println!("Nothing was installed.");
    }
    for path in removed {
        println!("Removed {}", path.display());
    }
    println!("Your settings are kept in {}.", Config::path().display());
    Ok(())
}

fn status() -> Result<()> {
    let Some(running) = instance::running() else {
        if instance::is_locked() {
            println!("A `klinke stream` is running in a terminal.");
        } else {
            println!("Klinke is not running. Start it with `klinke start` or `klinke speakers`.");
        }
        return Ok(());
    };
    let Some(panel) = &running.panel else {
        println!("Klinke is running (process {}), with the control panel turned off.", running.pid);
        return Ok(());
    };
    let state = panel::client::get(&running, "/api/state")?;
    let snapshot: Snapshot = serde_json::from_value(state["snapshot"].clone()).context("the running Klinke gave an answer this version does not understand")?;
    print!("{}", describe_status(&snapshot, panel));
    Ok(())
}

fn describe_state(state: RoomState) -> &'static str {
    match state {
        RoomState::Disabled => "off",
        RoomState::Idle => "ready",
        RoomState::Connecting => "connecting",
        RoomState::Playing => "playing",
        RoomState::Released => "other source",
        RoomState::Calibrating => "calibrating",
        RoomState::Error => "error",
    }
}

/// What `klinke status` prints.
fn describe_status(snapshot: &Snapshot, panel: &str) -> String {
    use speakers::Phase;
    use std::fmt::Write as _;
    let mut out = String::new();
    let phase = match snapshot.phase {
        Phase::Starting => "Klinke is starting.",
        Phase::Searching => "Klinke is running and looking for Sonos speakers; none has answered yet.",
        Phase::NoSoundServer => "Klinke is running, but the sound server (PipeWire/PulseAudio) is not. It waits for it.",
        Phase::Ready => "Klinke is running.",
    };
    let _ = writeln!(out, "{phase}");
    let port = snapshot.port.map(|p| format!(", fetched by the speakers from port {p}")).unwrap_or_default();
    let _ = writeln!(out, "Sending {}{port}.", snapshot.encoding);
    let _ = writeln!(out, "Control panel: {panel}");
    if !snapshot.rooms.is_empty() {
        let width = snapshot.rooms.iter().map(|r| r.name.chars().count()).max().unwrap_or(0).max(4);
        let _ = writeln!(out, "\n{:<width$}  {:<11}  {:<9}  OUTPUT", "ROOM", "STATE", "DELAY");
        for room in &snapshot.rooms {
            let state = describe_state(room.state);
            let delay = if room.enabled { format!("~{:.1} s", room.delay_ms as f64 / 1000.0) } else { String::new() };
            let mut output = room.output.clone().unwrap_or_default();
            if room.is_default {
                output.push_str("  (default output)");
            }
            if let Some(group) = &room.group {
                let _ = write!(output, "  with {group}");
            }
            let _ = writeln!(out, "{:<width$}  {state:<11}  {delay:<9}  {output}", room.name);
            if let Some(error) = &room.error {
                let _ = writeln!(out, "{:<width$}  └ {error}", "");
            }
        }
    }
    if let Some(music) = &snapshot.music_assistant {
        let players: Vec<_> = music.players.iter().filter(|p| p.enabled).collect();
        if !players.is_empty() {
            let width = players.iter().map(|p| p.label.chars().count()).max().unwrap_or(0).max(6);
            let _ = writeln!(out, "\n{:<width$}  {:<11}  {:<9}  OUTPUT", "PLAYER", "STATE", "DELAY");
            for player in players {
                let state = if player.missing { "not reachable" } else { describe_state(player.state) };
                let delay = format!("~{:.1} s", player.delay_ms as f64 / 1000.0);
                let mut output = player.output.clone().unwrap_or_default();
                if player.is_default {
                    output.push_str("  (default output)");
                }
                let _ = writeln!(out, "{:<width$}  {state:<11}  {delay:<9}  {output}", player.label);
                if let Some(error) = &player.error {
                    let _ = writeln!(out, "{:<width$}  └ {error}", "");
                }
            }
        } else if music.connected {
            let _ = writeln!(out, "\nConnected to Music Assistant; none of its players is chosen as an output yet.");
        }
        if let Some(problem) = &music.problem {
            let _ = writeln!(out, "\n! {problem}");
        }
    }
    for notice in &snapshot.notices {
        let _ = writeln!(out, "\n! {}", notice.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn volume_levels() {
        assert_eq!(parse_level("30", 50).unwrap(), 30);
        assert_eq!(parse_level("+5", 50).unwrap(), 55);
        assert_eq!(parse_level("-60", 50).unwrap(), 0);
        assert_eq!(parse_level("+80", 50).unwrap(), 100);
        assert!(parse_level("101", 50).is_err());
        assert!(parse_level("loud", 50).is_err());
    }

    #[test]
    fn negative_volume_steps_parse_as_values() {
        let cli = Cli::try_parse_from(["klinke", "volume", "--room", "Kitchen", "-5"]).unwrap();
        match cli.command {
            Some(Command::Volume { level, .. }) => assert_eq!(level.as_deref(), Some("-5")),
            _ => panic!("expected the volume command"),
        }
    }

    #[test]
    fn conflicting_options_are_rejected() {
        assert!(Cli::try_parse_from(["klinke", "stream", "-r", "x", "--keep-local", "--app", "firefox"]).is_err());
        assert!(Cli::try_parse_from(["klinke", "stream", "-r", "x", "--ip", "10.0.0.2"]).is_err());
        assert!(Cli::try_parse_from(["klinke", "stream", "-r", "x", "--source", "line", "--app", "firefox"]).is_err());
        assert!(Cli::try_parse_from(["klinke", "stream", "-r", "x", "--source", "line", "--keep-local"]).is_err());
    }

    #[test]
    fn the_service_has_two_names_and_no_command_shows_the_overview() {
        assert!(matches!(Cli::try_parse_from(["klinke", "run"]).unwrap().command, Some(Command::Speakers(_))));
        assert!(matches!(Cli::try_parse_from(["klinke", "speakers", "-r", "Bad"]).unwrap().command, Some(Command::Speakers(_))));
        assert!(Cli::try_parse_from(["klinke"]).unwrap().command.is_none());
        assert!(matches!(
            Cli::try_parse_from(["klinke", "config", "set", "encoding.format", "wav"]).unwrap().command,
            Some(Command::Config { action: Some(ConfigAction::Set { .. }) })
        ));
    }

    #[test]
    fn command_line_options_go_over_the_settings() {
        let args = EncodingArgs {
            format: Some(Format::Mp3),
            bitrate: Some(192),
            sample_rate: Some(44_100),
            trim: None,
            port: Some(8008),
        };
        let mut config = Config::default();
        args.apply(&mut config).unwrap();
        assert_eq!(config.encoding().describe(), "MP3 192 kbps");
        assert_eq!(config.encoding.sample_rate, 44_100);
        assert_eq!((config.network.port, config.panel.port), (8008, 8009), "the panel makes room");

        let bad = EncodingArgs { format: Some(Format::Wav), bitrate: Some(192), sample_rate: None, trim: None, port: None };
        assert!(bad.apply(&mut Config::default()).is_err());
    }

    #[test]
    fn status_lists_the_rooms() {
        use crate::ma::api::Problem;
        use crate::ma::players::{MusicAssistantStatus, PlayerStatus};
        use speakers::{Notice, Phase, RoomStatus};
        let player = |name: &str, state: RoomState| PlayerStatus {
            id: name.into(),
            name: name.into(),
            label: name.into(),
            via: None,
            model: None,
            maker: None,
            room: None,
            enabled: state != RoomState::Disabled,
            state,
            sink: None,
            output: Some(format!("{name} (Music Assistant)")),
            is_default: false,
            error: None,
            playing_since: None,
            delay_ms: 1150,
            missing: false,
            group: false,
            volume: Some(30),
            muted: false,
        };
        let room = |name: &str, state: RoomState, enabled: bool| RoomStatus {
            name: name.into(),
            enabled,
            state,
            sink: enabled.then(|| format!("klinke-{}", name.to_lowercase())),
            output: enabled.then(|| format!("{name} (Sonos)")),
            is_default: state == RoomState::Playing,
            group: None,
            error: (state == RoomState::Error).then(|| "no route".to_string()),
            playing_since: None,
            trim_ms: 275,
            trim_source: "room".into(),
            base_trim_ms: 275,
            delay_ms: 250,
            max_volume: 100,
            missing: false,
            address: "192.168.1.2".into(),
            port: 1400,
            uuid: "RINCON_1".into(),
        };
        let snapshot = Snapshot {
            phase: Phase::Ready,
            rooms: vec![room("Bad", RoomState::Playing, true), room("Flur", RoomState::Disabled, false), room("Keller", RoomState::Error, true)],
            port: Some(8000),
            encoding: "WAV PCM 48 kHz".into(),
            notices: vec![Notice { code: "port".into(), text: "Port 8000 was in use.".into(), room: None, port: None, fix: None }],
            local_output: None,
            music_assistant: Some(MusicAssistantStatus {
                connected: false,
                problem: Some(Problem::new("unreachable", "Music Assistant does not answer")),
                players: vec![player("Voice Küche", RoomState::Playing), player("Voice Bad", RoomState::Disabled)],
            }),
        };
        let text = describe_status(&snapshot, "http://127.0.0.1:8008");
        assert!(text.contains("Sending WAV PCM 48 kHz, fetched by the speakers from port 8000."), "{text}");
        assert!(text.contains("Bad     playing      ~0.2 s     Bad (Sonos)  (default output)"), "{text}");
        assert!(text.contains("Flur    off"), "{text}");
        assert!(text.contains("└ no route"), "{text}");
        assert!(text.contains("! Port 8000 was in use."), "{text}");
        assert!(text.contains("Voice Küche  playing      ~1.1 s     Voice Küche (Music Assistant)"), "{text}");
        assert!(!text.contains("Voice Bad"), "only what is chosen: {text}");
        assert!(text.contains("! Music Assistant does not answer"), "{text}");
    }
}
