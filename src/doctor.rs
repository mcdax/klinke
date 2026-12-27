//! `klinke doctor`: checks everything Klinke depends on and says how
//! to fix what is missing. Setup and the control panel show the same checks.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::audio::routing;
use crate::config::Config;
use crate::format::Format;
use crate::instance;
use crate::ma::api::{Api, Problem};
use crate::service;
use crate::sonos::topology::Zone;
use crate::sonos::{ssdp, topology};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    /// Works, but something is worth knowing or doing.
    Warning,
    /// Klinke cannot work like this.
    Problem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// What was found, e.g. "sound.ok" or "ffmpeg.missing". The control
    /// panel words these in the user's language, filling in `args`.
    pub code: String,
    pub level: Level,
    /// One line saying what was found, in English.
    pub summary: String,
    /// What to do about it, if anything.
    pub fix: Option<String>,
    /// The details the wording needs: a version, a port, a command.
    pub args: BTreeMap<String, String>,
}

impl Check {
    fn new(code: &str, level: Level, summary: impl Into<String>) -> Self {
        Check {
            code: code.to_string(),
            level,
            summary: summary.into(),
            fix: None,
            args: BTreeMap::new(),
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    fn arg(mut self, name: &str, value: impl ToString) -> Self {
        self.args.insert(name.to_string(), value.to_string());
        self
    }

    /// The line `klinke doctor` prints.
    pub fn line(&self) -> String {
        let mark = match self.level {
            Level::Ok => "✓",
            Level::Warning => "!",
            Level::Problem => "✗",
        };
        match &self.fix {
            Some(fix) => format!("  {mark} {}\n      {}", self.summary, fix.replace('\n', "\n      ")),
            None => format!("  {mark} {}", self.summary),
        }
    }
}

/// How to install a package on this distribution, e.g.
/// `sudo apt install ffmpeg`.
pub fn install_hint(debian: &str, fedora: &str, arch: &str) -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default().to_lowercase();
    let is = |names: &[&str]| {
        release.lines().filter(|l| l.starts_with("id=") || l.starts_with("id_like=")).any(|l| names.iter().any(|n| l.contains(n)))
    };
    if is(&["debian", "ubuntu"]) {
        format!("sudo apt install {debian}")
    } else if is(&["fedora", "rhel", "centos"]) {
        format!("sudo dnf install {fedora}")
    } else if is(&["arch"]) {
        format!("sudo pacman -S {arch}")
    } else if is(&["suse"]) {
        format!("sudo zypper install {fedora}")
    } else if is(&["alpine"]) {
        format!("sudo apk add {debian}")
    } else if is(&["nixos"]) {
        format!("add {arch} to your packages, or run inside `nix develop`")
    } else {
        format!("install the package {debian} with your package manager")
    }
}

/// One command that installs what the failed checks miss, for setup to
/// offer: `sudo apt install -y pulseaudio-utils ffmpeg`. `None` if nothing is
/// missing that a known package manager provides.
///
/// The person has said yes to the command as shown, so the package manager
/// is told not to ask again. Without `sudo` when already root, as in a
/// container.
pub fn install_command(checks: &[&Check]) -> Option<Vec<String>> {
    let root = std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0);
    let hints: Vec<&str> = checks.iter().filter_map(|c| c.args.get("install")).map(String::as_str).collect();
    combine_installs(&hints, root)
}

/// Joins hints like `sudo apt install ffmpeg` into one command.
fn combine_installs(hints: &[&str], root: bool) -> Option<Vec<String>> {
    let mut command: Vec<String> = Vec::new();
    for hint in hints {
        let words: Vec<&str> = hint.split_whitespace().collect();
        // "sudo", the package manager, its verb, then the packages.
        let ["sudo", manager, verb, packages @ ..] = words.as_slice() else { continue };
        if command.is_empty() {
            let quiet: &[&str] = match *manager {
                "apt" | "dnf" => &["-y"],
                "zypper" => &["--non-interactive"],
                "pacman" => &["--noconfirm"],
                _ => &[],
            };
            if !root {
                command.push("sudo".to_string());
            }
            command.push(manager.to_string());
            // zypper takes its option before the verb, the others after.
            if *manager == "zypper" {
                command.extend(quiet.iter().map(|q| q.to_string()));
                command.push(verb.to_string());
            } else {
                command.push(verb.to_string());
                command.extend(quiet.iter().map(|q| q.to_string()));
            }
        }
        for package in packages {
            if !command.iter().any(|word| word == package) {
                command.push(package.to_string());
            }
        }
    }
    (!command.is_empty()).then_some(command)
}

fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// "16.1" -> 16
fn major(version: &str) -> Option<u32> {
    version.split(['.', '-']).next()?.trim().parse().ok()
}

pub fn check_sound() -> Check {
    let pactl = install_hint("pulseaudio-utils", "pulseaudio-utils", "libpulse");
    let version = match routing::pactl_version() {
        Ok(version) => version,
        Err(_) => {
            return Check::new("sound.no-pactl", Level::Problem, "pactl is not installed")
                .fix(format!("It talks to the sound server, PipeWire included: {pactl}"))
                .arg("install", &pactl);
        }
    };
    if major(&version).is_some_and(|v| v < 16) {
        return Check::new("sound.old", Level::Problem, format!("pactl {version} is too old; version 16 or newer is needed"))
            .fix(format!("Update it: {pactl}"))
            .arg("version", &version)
            .arg("install", &pactl);
    }
    match routing::server_name() {
        Ok(server) => Check::new("sound.ok", Level::Ok, format!("Sound server: {server} (pactl {version})"))
            .arg("server", &server)
            .arg("version", &version),
        Err(_) => Check::new("sound.down", Level::Problem, "The sound server does not answer")
            .fix("Start PipeWire or PulseAudio, for example: systemctl --user start pipewire-pulse"),
    }
}

pub fn check_ffmpeg(config: &Config) -> Check {
    let hint = install_hint("ffmpeg", "ffmpeg", "ffmpeg");
    let Some(devices) = output_of("ffmpeg", &["-hide_banner", "-devices"]) else {
        return Check::new("ffmpeg.missing", Level::Problem, "ffmpeg is not installed")
            .fix(format!("It records and encodes the sound: {hint}"))
            .arg("install", &hint);
    };
    if !devices.lines().any(|l| l.split_whitespace().nth(1) == Some("pulse")) {
        return Check::new("ffmpeg.no-pulse", Level::Problem, "This ffmpeg cannot record from PulseAudio/PipeWire")
            .fix(format!("Install your distribution's full ffmpeg: {hint}"))
            .arg("install", &hint);
    }
    let encoders = output_of("ffmpeg", &["-hide_banner", "-encoders"]).unwrap_or_default();
    let has = |name: &str| encoders.lines().any(|l| l.split_whitespace().nth(1) == Some(name));
    let missing: Vec<&str> = [("aac", Format::Aac), ("libmp3lame", Format::Mp3)]
        .into_iter()
        .filter(|(encoder, _)| !has(encoder))
        .map(|(_, format)| format.key())
        .collect();
    if missing.contains(&config.encoding.format.key()) {
        return Check::new("ffmpeg.no-encoder", Level::Problem, format!("This ffmpeg cannot encode {}", config.encoding.format.key()))
            .fix("Choose another format in the settings, for example wav")
            .arg("format", config.encoding.format.key());
    }
    if missing.is_empty() {
        Check::new("ffmpeg.ok", Level::Ok, "ffmpeg can record and encode AAC, MP3 and WAV")
    } else {
        Check::new("ffmpeg.partial", Level::Ok, format!("ffmpeg can record; it cannot encode {} (not in use)", missing.join(" or ")))
            .arg("missing", missing.join(", "))
    }
}

pub fn check_calibration_tools() -> Check {
    let missing: Vec<&str> = ["pw-play", "pw-record", "pw-link"].into_iter().filter(|tool| !on_path(tool)).collect();
    if missing.is_empty() {
        Check::new("calibration.ok", Level::Ok, "Calibration tools are present (pw-play, pw-record, pw-link)")
    } else {
        Check::new("calibration.missing", Level::Warning, format!("Not installed: {}", missing.join(", ")))
            .fix("Only measuring a room's delay needs them. They come with PipeWire's command-line tools (pipewire-bin on Debian/Ubuntu).")
            .arg("missing", missing.join(", "))
    }
}

/// The rooms that answer, for callers that go on to use them.
pub fn find_rooms() -> Vec<Zone> {
    match ssdp::scan(Duration::from_secs(3)) {
        Ok(speakers) if !speakers.is_empty() => topology::zones(&topology::fetch_groups(&speakers), &speakers),
        _ => Vec::new(),
    }
}

pub fn check_speakers(rooms: &[Zone]) -> Check {
    if rooms.is_empty() {
        return Check::new("speakers.none", Level::Problem, "No Sonos speaker answered").fix(
            "This PC has to be on the same network as the speakers. Guest networks, VPNs and some mesh \
             setups block the search.",
        );
    }
    let names: Vec<&str> = rooms.iter().map(|z| z.name.as_str()).collect();
    let rooms = if names.len() == 1 { "1 room".to_string() } else { format!("{} rooms", names.len()) };
    Check::new("speakers.ok", Level::Ok, format!("Found {rooms}: {}", names.join(", ")))
        .arg("count", names.len())
        .arg("names", names.join(", "))
}

pub fn check_port(config: &Config) -> Check {
    let port = config.network.port;
    if instance::is_locked() {
        return Check::new("port.running", Level::Ok, format!("Port {port} serves the stream (Klinke is running)")).arg("port", port);
    }
    match TcpListener::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)) {
        Ok(_) => Check::new("port.free", Level::Ok, format!("Port {port} is free for the stream")).arg("port", port),
        Err(e) => Check::new("port.busy", Level::Warning, format!("Port {port} cannot be used ({e})"))
            .fix("Klinke will pick another port, which a firewall may block. Choose a free one: klinke config set network.port 8010")
            .arg("port", port)
            .arg("error", e),
    }
}

/// The firewall that is active on this PC, if one can be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Firewall {
    Ufw,
    Firewalld,
}

pub fn firewall() -> Option<Firewall> {
    let ufw_on = std::fs::read_to_string("/etc/ufw/ufw.conf")
        .is_ok_and(|conf| conf.lines().any(|l| l.trim().eq_ignore_ascii_case("ENABLED=yes")));
    if ufw_on && on_path_or_sbin("ufw") {
        return Some(Firewall::Ufw);
    }
    let firewalld = Command::new("systemctl")
        .args(["is-active", "--quiet", "firewalld"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    firewalld.then_some(Firewall::Firewalld)
}

fn on_path_or_sbin(program: &str) -> bool {
    on_path(program) || ["/usr/sbin", "/sbin"].iter().any(|dir| std::path::Path::new(dir).join(program).is_file())
}

/// The /24 a speaker lives in, e.g. "192.168.1.0/24": narrow enough for a
/// firewall rule, wide enough for every speaker at home.
pub fn subnet_of(address: IpAddr) -> Option<String> {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            Some(format!("{a}.{b}.{c}.0/24"))
        }
        IpAddr::V6(_) => None,
    }
}

/// The command that lets the speakers through the firewall.
pub fn firewall_command(firewall: Firewall, port: u16, subnet: Option<&str>) -> Vec<String> {
    let command = match (firewall, subnet) {
        (Firewall::Ufw, Some(subnet)) => format!("sudo ufw allow from {subnet} to any port {port} proto tcp comment Klinke"),
        (Firewall::Ufw, None) => format!("sudo ufw allow {port}/tcp comment Klinke"),
        (Firewall::Firewalld, _) => format!("sudo firewall-cmd --permanent --add-port={port}/tcp"),
    };
    command.split(' ').map(String::from).collect()
}

pub fn check_firewall(config: &Config, rooms: &[Zone]) -> Check {
    let port = config.network.port;
    let subnet = rooms.first().and_then(|z| subnet_of(z.speaker.ip));
    match firewall() {
        None => Check::new("firewall.none", Level::Ok, "No firewall found that could keep the speakers out"),
        Some(firewall) => {
            let name = match firewall {
                Firewall::Ufw => "ufw",
                Firewall::Firewalld => "firewalld",
            };
            let mut command = firewall_command(firewall, port, subnet.as_deref()).join(" ");
            if firewall == Firewall::Firewalld {
                command.push_str(" && sudo firewall-cmd --reload");
            }
            Check::new(
                "firewall.on",
                Level::Warning,
                format!("The firewall ({name}) is on. The speakers have to reach TCP port {port} on this PC"),
            )
            .fix(format!("If a room stays silent, allow it: {command}"))
            .arg("name", name)
            .arg("port", port)
            .arg("command", &command)
        }
    }
}

pub fn check_service() -> Check {
    let state = service::state();
    let running = instance::running();
    match (state.installed, state.enabled, running.is_some() || state.active) {
        (true, true, true) => Check::new("service.ok", Level::Ok, "Klinke runs in the background and starts when you log in"),
        (true, true, false) => Check::new("service.down", Level::Warning, "Klinke is set to start when you log in, but is not running")
            .fix("Start it: klinke start. What went wrong: journalctl --user -u klinke -n 30"),
        (true, false, true) => Check::new("service.manual", Level::Ok, "Klinke is running; it does not start by itself at login")
            .fix("To change that, turn on \"Start when I log in\" in the settings, or run: klinke install"),
        (_, _, true) => Check::new("service.terminal", Level::Ok, "Klinke is running, but is not set up to start by itself")
            .fix("To have it always there, turn on \"Start when I log in\" in the settings, or run: klinke install"),
        _ => Check::new("service.stopped", Level::Warning, "Klinke is not running").fix("Set it up to run in the background: klinke setup"),
    }
}

pub fn check_settings() -> Check {
    let loaded = Config::load();
    let path = Config::path();
    match loaded.error {
        Some(error) => Check::new("settings.broken", Level::Problem, &error)
            .fix("Fix the file, or start afresh: klinke config reset")
            .arg("error", &error),
        None if loaded.exists => Check::new("settings.ok", Level::Ok, format!("Settings: {}", path.display())).arg("path", path.display()),
        None => Check::new("settings.default", Level::Ok, format!("Default settings (no {} yet)", path.display())).arg("path", path.display()),
    }
}

/// `None` if Music Assistant is not used.
pub fn check_music_assistant(config: &Config) -> Option<Check> {
    let settings = &config.music_assistant;
    if settings.address.trim().is_empty() {
        return None;
    }
    let token = "Create one in Music Assistant under Settings, Profile, Security (“Long-lived access tokens”) and enter it in the control panel's settings";
    let Some((base, sendspin)) = settings.server() else {
        return Some(Check::new("music.no-token", Level::Problem, "The access token for Music Assistant is missing").fix(token));
    };
    let players = match Api::new(base.clone(), settings.token.clone()).players() {
        Ok(players) => players,
        Err(e) => {
            let problem = Problem::of(&e);
            let check = Check::new(&format!("music.{}", problem.code), Level::Problem, &problem.text).arg("address", &base).arg("error", &problem.text);
            return Some(match problem.code.as_str() {
                "token" => check.fix(token),
                "rights" => check.fix("Create the token as a user who may control the players and change their settings"),
                "unreachable" => check.fix("Check that Music Assistant is running and that the address in the settings is right"),
                _ => check,
            });
        }
    };
    let reachable = sendspin.to_socket_addrs().ok().into_iter().flatten().any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok());
    if !reachable {
        let summary = format!("Music Assistant answers, but takes no sound at {sendspin}");
        let fix = "Check that its Sendspin provider is on, and that nothing blocks this port between the PC and the server";
        return Some(Check::new("music.no-sendspin", Level::Problem, summary).fix(fix).arg("address", &sendspin));
    }
    let chosen = settings.players.len();
    let summary = format!("Music Assistant answers at {base} and has {} players; {chosen} chosen as outputs", players.len());
    Some(Check::new("music.ok", Level::Ok, summary).arg("address", &base).arg("count", players.len()).arg("chosen", chosen))
}

/// Every check, in the order a person would fix things. Takes a few seconds,
/// because it waits for the speakers to answer.
pub fn run(config: &Config) -> Vec<Check> {
    let rooms = find_rooms();
    let mut checks = vec![
        check_settings(),
        check_sound(),
        check_ffmpeg(config),
        check_speakers(&rooms),
        check_port(config),
        check_firewall(config, &rooms),
        check_service(),
        check_calibration_tools(),
    ];
    checks.extend(check_music_assistant(config));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_print_with_their_fix_indented() {
        let ok = Check::new("x", Level::Ok, "All good");
        assert_eq!(ok.line(), "  ✓ All good");
        let bad = Check::new("x", Level::Problem, "Broken").fix("Do this\nthen that").arg("port", 8000);
        assert_eq!(bad.line(), "  ✗ Broken\n      Do this\n      then that");
        let json = serde_json::to_value(&bad).unwrap();
        assert_eq!(json["code"], "x");
        assert_eq!(json["level"], "problem");
        assert_eq!(json["args"]["port"], "8000");
    }

    #[test]
    fn firewall_rules_are_limited_to_the_speakers_network() {
        let subnet = subnet_of("192.168.1.84".parse().unwrap());
        assert_eq!(subnet.as_deref(), Some("192.168.1.0/24"));
        assert_eq!(
            firewall_command(Firewall::Ufw, 8000, subnet.as_deref()).join(" "),
            "sudo ufw allow from 192.168.1.0/24 to any port 8000 proto tcp comment Klinke"
        );
        assert_eq!(firewall_command(Firewall::Ufw, 8000, None).join(" "), "sudo ufw allow 8000/tcp comment Klinke");
        assert_eq!(
            firewall_command(Firewall::Firewalld, 8010, None).join(" "),
            "sudo firewall-cmd --permanent --add-port=8010/tcp"
        );
        assert_eq!(subnet_of("fe80::1".parse().unwrap()), None);
    }

    #[test]
    fn what_is_missing_is_installed_with_one_command() {
        let join = |hints: &[&str], root| combine_installs(hints, root).map(|c| c.join(" "));
        assert_eq!(
            join(&["sudo apt install pulseaudio-utils", "sudo apt install ffmpeg"], false).as_deref(),
            Some("sudo apt install -y pulseaudio-utils ffmpeg")
        );
        assert_eq!(join(&["sudo dnf install ffmpeg"], true).as_deref(), Some("dnf install -y ffmpeg"), "root needs no sudo");
        assert_eq!(join(&["sudo pacman -S libpulse", "sudo pacman -S ffmpeg"], false).as_deref(), Some("sudo pacman -S --noconfirm libpulse ffmpeg"));
        assert_eq!(join(&["sudo zypper install ffmpeg"], false).as_deref(), Some("sudo zypper --non-interactive install ffmpeg"));
        assert_eq!(join(&["sudo apk add ffmpeg", "sudo apk add ffmpeg"], false).as_deref(), Some("sudo apk add ffmpeg"));
        // Advice is not a command, and neither is a check with nothing to install.
        assert_eq!(join(&["install the package ffmpeg with your package manager"], false), None);
        assert_eq!(join(&[], false), None);

        let missing = Check::new("ffmpeg.missing", Level::Problem, "ffmpeg is not installed").arg("install", "sudo apt install ffmpeg");
        let down = Check::new("sound.down", Level::Problem, "x");
        let command = install_command(&[&missing, &down]).unwrap();
        assert_eq!(command.last().map(String::as_str), Some("ffmpeg"));
        assert_eq!(install_command(&[&down]), None);
    }

    #[test]
    fn versions_are_compared_by_their_major_number() {
        assert_eq!(major("17.0"), Some(17));
        assert_eq!(major("16.1-rc2"), Some(16));
        assert_eq!(major("x"), None);
    }
}
