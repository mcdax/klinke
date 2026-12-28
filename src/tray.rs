//! The icon in the desktop's tray: shows whether a room is playing, switches
//! rooms from its menu, and turns the volume with the mouse wheel.
//!
//! The service registers it itself (StatusNotifierItem, over D-Bus), so it is
//! there with the window closed. KDE shows such icons by itself, GNOME with
//! the AppIndicator extension. Without anything that shows them, nothing is
//! lost but the icon: the library waits for one to appear.
//!
//! What a click does can take a moment (pactl, a speaker), and must not hold
//! up the desktop's call. The callbacks only hand it to the tray's thread.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::process::{Command as Process, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
use ksni::{Icon, Orientation, ToolTip};
use log::{debug, info, warn};

use crate::actions;
use crate::audio::routing;
use crate::config::Config;
use crate::instance::in_flatpak;
use crate::service;
use crate::sonos::control;
use crate::speakers::{self, Command, Phase, RoomState, Shared, Snapshot};

/// How often the icon is brought up to date.
const REFRESH: Duration = Duration::from_millis(500);
/// Without a session bus there is nothing to wait on; look again this often.
const RETRY: Duration = Duration::from_secs(60);
/// One notch of the wheel, in percent.
const WHEEL_STEP: i32 = 5;

pub struct TrayIcon {
    sender: Sender<Event>,
    thread: Option<JoinHandle<()>>,
}

impl TrayIcon {
    pub fn start(shared: Arc<Shared>) -> Result<TrayIcon> {
        let (sender, events) = mpsc::channel();
        let callbacks = sender.clone();
        let thread = thread::Builder::new().name("tray".into()).spawn(move || run(&shared, &callbacks, &events))?;
        Ok(TrayIcon { sender, thread: Some(thread) })
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        let _ = self.sender.send(Event::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Event {
    /// Play to this output.
    Choose(String),
    BackToPc,
    /// With the desktop's permission to come to the front.
    Open(Option<String>),
    Wheel(i32),
    /// Something that shows tray icons has appeared: a desktop session.
    Shown,
    Quit,
    Stop,
}

fn run(shared: &Shared, sender: &Sender<Event>, events: &Receiver<Event>) {
    let mut handle: Option<Handle<Tray>> = None;
    let mut session = session();
    let mut wheel = Wheel::new(&session);
    let mut tried: Option<Instant> = None;
    let mut shown = View::default();
    loop {
        let first = match events.recv_timeout(REFRESH) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Turning the wheel sends faster than a speaker follows: add up.
        let mut steps = 0;
        let mut stop = false;
        for event in first.into_iter().chain(events.try_iter()) {
            let done = match event {
                Event::Choose(sink) => actions::choose_output(shared, Some(&sink)),
                Event::BackToPc => actions::choose_output(shared, None),
                Event::Open(token) => open_window(&session, token.as_deref()),
                Event::Wheel(delta) => {
                    steps += wheel.steps(delta);
                    Ok(())
                }
                Event::Shown => {
                    session = self::session();
                    wheel = Wheel::new(&session);
                    Ok(())
                }
                Event::Quit => {
                    shared.command(Command::Quit);
                    Ok(())
                }
                Event::Stop => {
                    stop = true;
                    Ok(())
                }
            };
            if let Err(e) = done {
                warn!("From the tray icon: {e:#}");
                speakers::notify(&shared.config(), "That did not work", &format!("{e:#}"));
            }
        }
        if stop {
            break;
        }
        if steps != 0
            && let Err(e) = change_volume(shared, steps * WHEEL_STEP)
        {
            warn!("Could not change the volume from the tray icon: {e:#}");
        }

        let config = shared.config();
        if !config.desktop.tray {
            if let Some(handle) = handle.take() {
                handle.shutdown().wait();
            }
            tried = None;
            continue;
        }
        if handle.as_ref().is_some_and(Handle::is_stopped) {
            debug!("The tray icon's connection ended");
            handle = None;
        }
        let view = View::of(&shared.snapshot(), &config, german(&session));
        match &handle {
            // Only a real change is worth telling the desktop.
            Some(_) if view == shown => {}
            Some(handle) => {
                shown = view.clone();
                handle.update(|tray| tray.view = view);
            }
            None if tried.is_none_or(|t| t.elapsed() >= RETRY) => {
                tried = Some(Instant::now());
                shown = view.clone();
                let tray = Tray { view, sender: sender.clone() };
                // Klinke may start before the desktop does. In a Flatpak, a
                // name of our own on the bus would need another permission.
                match tray.assume_sni_available(true).disable_dbus_name(in_flatpak()).spawn() {
                    Ok(new) => handle = Some(new),
                    Err(e) => debug!("No tray icon: {e}"),
                }
            }
            None => {}
        }
    }
    if let Some(handle) = handle {
        handle.shutdown().wait();
    }
}

/// The volume of the room that is playing. If there are several, the one that
/// is the PC's output; if none is, nothing happens.
fn change_volume(shared: &Shared, by: i32) -> Result<()> {
    let snapshot = shared.snapshot();
    let outputs = outputs(&snapshot);
    let playing = || outputs.iter().filter(|o| o.playing);
    let Some(output) = playing().find(|o| o.chosen).or_else(|| playing().next()) else {
        return Ok(());
    };
    let changed = |volume: i32, max: i32| (volume + by).clamp(0, max.max(volume));
    if shared.config().volume.sync {
        // The output's volume is passed on to the speaker, with its ceiling.
        let sinks = routing::list_sinks()?;
        let sink = sinks.iter().find(|s| s.name == output.sink).context("the output is gone")?;
        routing::set_sink_volume(&sink.name, changed(sink.volume as i32, 100) as u32)?;
        if by > 0 && sink.muted {
            routing::set_sink_mute(&sink.name, false)?;
        }
        return Ok(());
    }
    if let Some(room) = snapshot.rooms.iter().find(|r| r.sink.as_ref() == Some(&output.sink)) {
        let player = room.player().context("that room has no address")?;
        let (volume, muted) = control::get_room_volume(&player)?;
        let volume = changed(volume.into(), room.max_volume.into()) as u8;
        return actions::set_room_level(shared, &room.name, Some(volume), (by > 0 && muted).then_some(false));
    }
    let players = snapshot.music_assistant.iter().flat_map(|m| &m.players);
    if let Some(player) = players.into_iter().find(|p| p.sink.as_ref() == Some(&output.sink))
        && let Some(volume) = player.volume
    {
        let volume = changed(volume.into(), 100) as u8;
        return actions::set_player_level(shared, &player.id, Some(volume), (by > 0 && player.muted).then_some(false));
    }
    Ok(())
}

/// Desktops disagree on what the wheel sends. Those built with Qt (KDE, LXQt)
/// pass on its angle, 120 a notch and positive upwards, and less than that
/// for a touchpad. The others send 1 a notch, positive downwards.
struct Wheel {
    angles: bool,
    rest: i32,
}

impl Wheel {
    fn new(session: &HashMap<String, String>) -> Wheel {
        let desktop = session.get("XDG_CURRENT_DESKTOP").map(String::as_str).unwrap_or_default();
        Wheel { angles: desktop.split(':').any(|d| d == "KDE" || d == "LXQt"), rest: 0 }
    }

    /// Notches upwards.
    fn steps(&mut self, delta: i32) -> i32 {
        if delta.abs() >= 15 {
            self.angles = true;
        }
        if !self.angles {
            return -delta.clamp(-3, 3);
        }
        if self.rest.signum() != delta.signum() {
            self.rest = 0;
        }
        self.rest += delta;
        let steps = self.rest / 120;
        self.rest %= 120;
        steps
    }
}

/// The environment of the desktop session. The service may have been started
/// before there was one, in which case only systemd knows it.
fn session() -> HashMap<String, String> {
    // Not `vars()`, which panics on anything that is not UTF-8.
    let mut session: HashMap<String, String> =
        std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    if service::is_the_unit() {
        match service::manager_environment() {
            Ok(text) => session.extend(text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.into(), v.into()))),
            Err(e) => debug!("Could not read the session's environment: {e:#}"),
        }
    }
    session
}

/// Whether to speak German, by the usual rules for messages.
fn german(session: &HashMap<String, String>) -> bool {
    let get = |name: &str| session.get(name).map(String::as_str).filter(|v| !v.is_empty());
    let locale = get("LC_ALL").or_else(|| get("LC_MESSAGES")).or_else(|| get("LANG")).unwrap_or("C");
    if locale == "POSIX" || locale == "C" || locale.starts_with("C.") {
        return false;
    }
    let first = get("LANGUAGE").and_then(|l| l.split(':').next()).filter(|l| !l.is_empty()).unwrap_or(locale);
    first.split(['_', '.', '@']).next() == Some("de")
}

/// Opens the control panel by `klinke open`, which knows about the window
/// and the browser.
fn open_window(session: &HashMap<String, String>, token: Option<&str>) -> Result<()> {
    let program = service::started_as().map_or_else(service::program, Ok)?;
    // The window may lie next to it, off the PATH.
    let path = match (program.parent(), session.get("PATH")) {
        (Some(dir), Some(path)) => format!("{}:{path}", dir.display()),
        (Some(dir), None) => dir.display().to_string(),
        (None, path) => path.cloned().unwrap_or_default(),
    };
    if service::is_the_unit() {
        // In a unit of its own: what the service starts itself does not have
        // the session's display, and ends with the service.
        let mut run = Process::new("systemd-run");
        run.args(["--user", "--quiet", "--collect", "--description=Klinke's window", "--property=KillMode=process"]);
        run.arg(format!("--setenv=PATH={path}"));
        if let Some(token) = token {
            run.arg(format!("--setenv=XDG_ACTIVATION_TOKEN={token}"));
        }
        run.arg(&program).arg("open").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        match run.status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => debug!("systemd-run failed: {status}"),
            Err(e) => debug!("Could not run systemd-run: {e}"),
        }
    }
    let mut open = Process::new(&program);
    open.arg("open").env("PATH", path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    if let Some(token) = token {
        open.env("XDG_ACTIVATION_TOKEN", token);
    }
    let mut child = open.spawn().with_context(|| format!("could not run {}", program.display()))?;
    info!("Opening the control panel from the tray icon");
    // It ends once the window is up, and says itself what went wrong.
    thread::Builder::new().name("tray-open".into()).spawn(move || child.wait())?;
    Ok(())
}

/// One of Klinke's outputs, as the menu needs it.
struct Output {
    name: String,
    /// The name in the sound settings, to tell two of the same name apart.
    output: String,
    sink: String,
    chosen: bool,
    playing: bool,
}

fn outputs(snapshot: &Snapshot) -> Vec<Output> {
    let output = |name: &String, output: &Option<String>, sink: &Option<String>, chosen: bool, state: RoomState| {
        Some(Output {
            name: name.clone(),
            output: output.clone().unwrap_or_else(|| name.clone()),
            sink: sink.clone()?,
            chosen,
            playing: state == RoomState::Playing,
        })
    };
    let rooms = snapshot.rooms.iter().filter_map(|r| output(&r.name, &r.output, &r.sink, r.is_default, r.state));
    let players = snapshot.music_assistant.iter().flat_map(|m| &m.players);
    rooms.chain(players.filter_map(|p| output(&p.name, &p.output, &p.sink, p.is_default, p.state))).collect()
}

/// Everything the icon and its menu show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct View {
    german: bool,
    phase: Phase,
    /// Label and output.
    rooms: Vec<(String, String)>,
    /// Which of them is the PC's output.
    chosen: Option<usize>,
    playing: Vec<String>,
    /// There is a control panel to open.
    panel: bool,
}

impl View {
    fn of(snapshot: &Snapshot, config: &Config, german: bool) -> View {
        let outputs = outputs(snapshot);
        let label = |o: &Output| {
            let alone = outputs.iter().filter(|other| speakers::same_name(&other.name, &o.name)).count() == 1;
            if alone { o.name.clone() } else { o.output.clone() }
        };
        View {
            german,
            phase: snapshot.phase,
            rooms: outputs.iter().map(|o| (label(o), o.sink.clone())).collect(),
            chosen: outputs.iter().position(|o| o.chosen),
            playing: outputs.iter().filter(|o| o.playing).map(label).collect(),
            panel: config.panel.enabled,
        }
    }

    fn say(&self, english: &str, german: &str) -> String {
        if self.german { german } else { english }.to_string()
    }

    fn status(&self) -> String {
        if !self.playing.is_empty() {
            return format!("{} {}", self.say("Playing in", "Spielt in"), self.playing.join(", "));
        }
        match self.phase {
            Phase::NoSoundServer => self.say("The sound server is not running", "Der Soundserver läuft nicht"),
            Phase::Ready if !self.rooms.is_empty() => self.say("Ready, nothing is playing", "Bereit, es läuft nichts"),
            Phase::Ready => self.say("No room is offered as an output", "Kein Raum ist als Ausgabe eingeschaltet"),
            Phase::Starting | Phase::Searching if self.rooms.is_empty() => self.say("Looking for speakers", "Sucht nach Lautsprechern"),
            Phase::Starting | Phase::Searching => self.say("Ready, nothing is playing", "Bereit, es läuft nichts"),
        }
    }
}

struct Tray {
    view: View,
    sender: Sender<Event>,
}

impl Tray {
    fn send(&self, event: Event) {
        let _ = self.sender.send(event);
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "klinke".into()
    }

    fn title(&self) -> String {
        "Klinke".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        icon(!self.view.playing.is_empty()).to_vec()
    }

    fn tool_tip(&self) -> ToolTip {
        // The description may contain markup; a room's name is none.
        let description = self.view.status().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        ToolTip { title: "Klinke".into(), description, ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32, token: Option<String>) {
        self.send(Event::Open(token));
    }

    fn scroll(&mut self, delta: i32, orientation: Orientation, _token: Option<String>) {
        if matches!(orientation, Orientation::Vertical) {
            self.send(Event::Wheel(delta));
        }
    }

    fn tray_available(&self) {
        self.send(Event::Shown);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = &self.view;
        let mut menu = Vec::new();
        if view.rooms.is_empty() {
            menu.push(StandardItem { label: view.status(), enabled: false, ..Default::default() }.into());
        } else {
            // Beyond the last one stands for none.
            menu.push(
                RadioGroup {
                    selected: view.chosen.unwrap_or(usize::MAX),
                    select: Box::new(|tray: &mut Self, index, _token| {
                        if let Some((_, sink)) = tray.view.rooms.get(index) {
                            tray.send(Event::Choose(sink.clone()));
                        }
                    }),
                    options: view.rooms.iter().map(|(label, _)| RadioItem { label: literal(label), ..Default::default() }).collect(),
                }
                .into(),
            );
        }
        menu.push(
            StandardItem {
                label: view.say("Back to this PC", "Zurück zum PC"),
                enabled: view.chosen.is_some(),
                activate: Box::new(|tray: &mut Self, _token| tray.send(Event::BackToPc)),
                ..Default::default()
            }
            .into(),
        );
        menu.push(MenuItem::Separator);
        if view.panel {
            menu.push(
                StandardItem {
                    label: view.say("Open Klinke", "Klinke öffnen"),
                    activate: Box::new(|tray: &mut Self, token| tray.send(Event::Open(token))),
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(
            StandardItem {
                label: view.say("Quit", "Beenden"),
                activate: Box::new(|tray: &mut Self, _token| tray.send(Event::Quit)),
                ..Default::default()
            }
            .into(),
        );
        menu
    }
}

/// A single underscore in a menu marks the letter to press.
fn literal(label: &str) -> String {
    label.replace('_', "__")
}

/// `assets/klinke.svg` as pixels, without its margin, as a tray is small, and
/// with grey waves while nothing is playing.
/// Drawn here, so that it does not depend on an icon having been installed.
fn icon(playing: bool) -> &'static [Icon] {
    static PLAYING: OnceLock<Vec<Icon>> = OnceLock::new();
    static IDLE: OnceLock<Vec<Icon>> = OnceLock::new();
    let cache = if playing { &PLAYING } else { &IDLE };
    cache.get_or_init(|| [16, 22, 24, 32, 48, 64].into_iter().map(|size| draw(size, playing)).collect())
}

/// Samples per pixel, in each direction.
const SAMPLES: usize = 4;

fn draw(size: usize, playing: bool) -> Icon {
    let mut data = Vec::with_capacity(size * size * 4);
    let scale = 56.0 / (size * SAMPLES) as f32;
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f32; 3];
            let mut covered = 0;
            for sample in 0..SAMPLES * SAMPLES {
                let at = |pixel: usize, sub: usize| 4.0 + ((pixel * SAMPLES + sub) as f32 + 0.5) * scale;
                if let Some(colour) = colour_at(at(x, sample % SAMPLES), at(y, sample / SAMPLES), playing) {
                    covered += 1;
                    for (sum, part) in sum.iter_mut().zip(colour) {
                        *sum += part;
                    }
                }
            }
            // ARGB, not premultiplied.
            data.push((covered * 255 / (SAMPLES * SAMPLES)) as u8);
            data.extend(sum.map(|part| if covered == 0 { 0 } else { (part / covered as f32).round() as u8 }));
        }
    }
    Icon { width: size as i32, height: size as i32, data }
}

/// The colour at a point of the 64 by 64 drawing; none outside of it.
fn colour_at(x: f32, y: f32, playing: bool) -> Option<[f32; 3]> {
    const DARK: [f32; 3] = [21.0, 26.0, 34.0];
    const LIGHTER: [f32; 3] = [43.0, 51.0, 64.0];
    const SPEAKER: [f32; 3] = [244.0, 241.0, 234.0];
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
    let in_box = |left: f32, top: f32, width: f32, height: f32, radius: f32| {
        let beyond = |at: f32, from: f32, length: f32| ((at - from - length / 2.0).abs() - length / 2.0 + radius).max(0.0);
        beyond(x, left, width).hypot(beyond(y, top, height)) <= radius
    };
    let in_circle = |cx: f32, cy: f32, radius: f32| (x - cx).hypot(y - cy) <= radius;
    // An arc to the right of its centre, 3.5 wide with round ends.
    let in_arc = |cx: f32, radius: f32, end_x: f32, half: f32| {
        let near = if x >= cx && (y - 32.0).abs() * (end_x - cx) <= (x - cx) * half {
            ((x - cx).hypot(y - 32.0) - radius).abs()
        } else {
            (x - end_x).hypot((y - 32.0).abs() - half)
        };
        near <= 1.75
    };
    if !in_box(4.0, 4.0, 56.0, 56.0, 14.0) {
        return None;
    }
    let ground = mix(LIGHTER, DARK, ((x - 4.0) + (y - 4.0)) / 112.0);
    let wave = if playing { [242.0, 163.0, 60.0] } else { [118.0, 127.0, 140.0] };
    Some(if in_circle(24.0, 38.0, 5.5) || in_circle(24.0, 24.0, 2.5) {
        DARK
    } else if in_box(14.0, 16.0, 20.0, 32.0, 5.0) {
        SPEAKER
    } else if in_arc(32.86, 10.0, 40.0, 7.0) {
        wave
    } else if in_arc(32.76, 17.5, 45.5, 12.0) {
        mix(ground, wave, 0.6)
    } else {
        ground
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray as _;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn room(name: &str, sink: Option<&str>, chosen: bool, state: RoomState) -> serde_json::Value {
        json!({
            "name": name, "enabled": sink.is_some(), "state": state, "sink": sink,
            "output": sink.map(|_| format!("{name} (Sonos)")), "is_default": chosen, "group": null, "error": null,
            "playing_since": null, "trim_ms": 0, "trim_source": "", "base_trim_ms": 0, "delay_ms": 0,
            "max_volume": 100, "missing": false, "address": "127.0.0.1", "port": 1400, "uuid": "x",
        })
    }

    fn view(rooms: Vec<serde_json::Value>) -> View {
        let rooms = rooms.into_iter().map(|r| serde_json::from_value(r).unwrap()).collect();
        let snapshot = Snapshot { phase: Phase::Ready, rooms, ..Default::default() };
        View::of(&snapshot, &Config::default(), true)
    }

    fn tray(view: View) -> (Tray, Receiver<Event>) {
        let (sender, events) = mpsc::channel();
        (Tray { view, sender }, events)
    }

    #[test]
    fn the_menu_offers_the_rooms_that_are_outputs() {
        let view = view(vec![
            room("Küche", Some("klinke-kueche"), false, RoomState::Idle),
            room("Bad", None, false, RoomState::Disabled),
            room("Büro_2", Some("klinke-buero"), true, RoomState::Playing),
        ]);
        assert_eq!(view.playing, ["Büro_2"]);
        assert_eq!(view.status(), "Spielt in Büro_2");
        let (mut tray, events) = tray(view);
        let menu = tray.menu();
        let MenuItem::RadioGroup(group) = &menu[0] else { panic!("no rooms") };
        assert_eq!(group.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(), ["Küche", "Büro__2"]);
        assert_eq!(group.selected, 1);
        (group.select)(&mut tray, 0, None);
        assert!(matches!(events.try_recv(), Ok(Event::Choose(sink)) if sink == "klinke-kueche"));
        (group.select)(&mut tray, 7, None); // gone in the meantime
        assert!(events.try_recv().is_err());
        let MenuItem::Standard(back) = &menu[1] else { panic!("no way back") };
        assert!(back.enabled);
    }

    #[test]
    fn without_a_chosen_room_there_is_nothing_to_go_back_from() {
        let (tray, _events) = tray(view(vec![room("Küche", Some("klinke-kueche"), false, RoomState::Idle)]));
        let menu = tray.menu();
        assert!(matches!(&menu[0], MenuItem::RadioGroup(group) if group.selected >= group.options.len()));
        assert!(matches!(&menu[1], MenuItem::Standard(back) if !back.enabled));
        let none = View::default();
        assert_eq!(none.status(), "Looking for speakers");
    }

    #[test]
    fn rooms_of_the_same_name_go_by_their_output() {
        let mut twin = room("küche", Some("klinke-ma-kueche"), false, RoomState::Idle);
        twin["output"] = json!("Küche (Music Assistant)");
        let view = view(vec![room("Küche", Some("klinke-kueche"), false, RoomState::Idle), twin]);
        assert_eq!(view.rooms.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["Küche (Sonos)", "Küche (Music Assistant)"]);
    }

    #[test]
    fn the_wheel_goes_the_same_way_on_every_desktop() {
        let mut kde = Wheel::new(&env(&[("XDG_CURRENT_DESKTOP", "KDE")]));
        assert_eq!(kde.steps(120), 1);
        assert_eq!(kde.steps(-240), -2);
        // A touchpad there: small angles add up, and start over on a turn.
        assert_eq!((0..12).map(|_| kde.steps(10)).sum::<i32>(), 1);
        assert_eq!(kde.steps(110), 0);
        assert_eq!(kde.steps(-110), 0);
        assert_eq!(kde.steps(-10), -1);
        let mut gnome = Wheel::new(&env(&[("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")]));
        assert_eq!(gnome.steps(-1), 1);
        assert_eq!(gnome.steps(1), -1);
        // Unknown, but it sends angles.
        let mut other = Wheel::new(&env(&[]));
        assert_eq!(other.steps(120), 1);
        assert_eq!(other.steps(-120), -1);
    }

    #[test]
    fn speaks_german_where_the_desktop_does() {
        assert!(german(&env(&[("LANG", "de_DE.UTF-8")])));
        assert!(german(&env(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "de:en")])));
        assert!(german(&env(&[("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "de_AT.UTF-8")])));
        assert!(!german(&env(&[("LANG", "de_DE.UTF-8"), ("LC_ALL", "C.UTF-8")])));
        assert!(!german(&env(&[("LANG", "en_US.UTF-8")])));
        assert!(!german(&env(&[])));
    }

    #[test]
    fn the_icon_shows_whether_a_room_is_playing() {
        for icon in icon(true).iter().chain(icon(false)) {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            assert_eq!(icon.data[0], 0, "the corner is transparent");
        }
        let wave = |playing| {
            let icon = draw(56, playing);
            let at = (28 * 56 + 38) * 4;
            icon.data[at..at + 4].to_vec()
        };
        assert_eq!(wave(true), [255, 242, 163, 60]);
        assert_eq!(wave(false), [255, 118, 127, 140]);
    }
}
