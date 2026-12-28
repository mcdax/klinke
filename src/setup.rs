//! `klinke setup`: from nothing to sound in a room, with as few questions
//! as possible. Every question has an answer that works if you just press
//! Enter, and `--yes` takes those answers without asking.

use std::io::{self, BufRead, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::json;

use crate::config::Config;
use crate::doctor::{self, Check, Level};
use crate::format::Format;
use crate::instance;
use crate::panel::client;
use crate::service;
use crate::sonos::topology::Zone;

pub struct Options {
    /// Take the suggested answer to every question.
    pub yes: bool,
    /// Do not install the background service.
    pub no_service: bool,
}

struct Wizard {
    interactive: bool,
}

impl Wizard {
    /// Asks for a line; Enter, or not being asked at all, gives `default`.
    fn ask(&self, question: &str, default: &str) -> String {
        if !self.interactive {
            return default.to_string();
        }
        print!("{question} [{default}]: ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line).is_err() {
            return default.to_string();
        }
        match line.trim() {
            "" => default.to_string(),
            answer => answer.to_string(),
        }
    }

    fn confirm(&self, question: &str, default: bool) -> bool {
        let answer = self.ask(question, if default { "Y/n" } else { "y/N" });
        match answer.to_lowercase().as_str() {
            "y" | "yes" | "j" | "ja" => true,
            "n" | "no" | "nein" => false,
            _ => default,
        }
    }
}

fn heading(step: usize, of: usize, title: &str) {
    println!("\n[{step}/{of}] {title}");
}

fn show(check: &Check) {
    println!("{}", check.line());
}

/// Rooms picked by number or name: "1,3", "2 4", "küche, bad". `None` if
/// something in the answer matches no room.
fn pick_rooms(answer: &str, rooms: &[String]) -> Option<Vec<String>> {
    let answer = answer.trim();
    if answer.is_empty() || answer.eq_ignore_ascii_case("all") || answer.eq_ignore_ascii_case("alle") {
        return Some(rooms.to_vec());
    }
    let mut picked = Vec::new();
    for part in answer.split([',', ';']).flat_map(|p| {
        // "1 3" is two numbers, but "Living Room" is one name.
        if p.split_whitespace().all(|w| w.parse::<usize>().is_ok()) { p.split_whitespace().collect::<Vec<_>>() } else { vec![p.trim()] }
    }) {
        if part.is_empty() {
            continue;
        }
        let room = match part.parse::<usize>() {
            Ok(number) => rooms.get(number.checked_sub(1)?)?,
            Err(_) => rooms.iter().find(|r| r.to_lowercase() == part.to_lowercase())?,
        };
        if !picked.contains(room) {
            picked.push(room.clone());
        }
    }
    (!picked.is_empty()).then_some(picked)
}

/// Checks for the sound server and ffmpeg, and offers to install what a
/// package manager can provide.
fn check_this_pc(wizard: &Wizard, config: &Config) -> Result<()> {
    let mut offered = false;
    loop {
        let checks = [doctor::check_sound(), doctor::check_ffmpeg(config)];
        checks.iter().for_each(show);
        let problems: Vec<&Check> = checks.iter().filter(|c| c.level == Level::Problem).collect();
        if problems.is_empty() {
            return Ok(());
        }
        let give_up = || bail!("something is missing on this PC; put it right as shown above, then run `klinke setup` again");
        let Some(command) = doctor::install_command(&problems) else { return give_up() };
        if offered || !wizard.interactive {
            return give_up();
        }
        offered = true;
        println!("  What is missing can be installed with:  {}", command.join(" "));
        if !wizard.confirm("  Run that now?", true) {
            return give_up();
        }
        if !Command::new(&command[0]).args(&command[1..]).status().is_ok_and(|s| s.success()) {
            println!("  ! That did not work.");
            return give_up();
        }
        println!("  Checking again…");
    }
}

fn find_rooms(wizard: &Wizard) -> Result<Vec<Zone>> {
    loop {
        println!("  Listening for speakers…");
        let rooms = doctor::find_rooms();
        let check = doctor::check_speakers(&rooms);
        show(&check);
        if !rooms.is_empty() {
            return Ok(rooms);
        }
        if !wizard.interactive || !wizard.confirm("  Search again?", true) {
            bail!("no Sonos speaker was found; run `klinke setup` again once this PC is on the speakers' network");
        }
    }
}

fn choose_rooms(wizard: &Wizard, config: &mut Config, rooms: &[Zone]) {
    let names: Vec<String> = rooms.iter().map(|z| z.name.clone()).collect();
    if names.len() > 1 {
        for (index, name) in names.iter().enumerate() {
            let off = if config.room_enabled(name) { "" } else { "   (off so far)" };
            println!("    {}) {name}{off}", index + 1);
        }
    }
    let current: Vec<String> = names.iter().filter(|n| config.room_enabled(n)).cloned().collect();
    let default = if current.len() == names.len() || current.is_empty() {
        "all".to_string()
    } else {
        current.iter().filter_map(|n| names.iter().position(|x| x == n)).map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(",")
    };
    let picked = loop {
        if names.len() == 1 {
            break names.clone();
        }
        let answer = wizard.ask("  Which rooms should become sound outputs? Numbers like 1,3 or", &default);
        match pick_rooms(&answer, &names) {
            Some(picked) => break picked,
            None => println!("  That did not match the list. Give numbers, names, or \"all\"."),
        }
    };
    for name in &names {
        let enabled = picked.contains(name);
        // Only rooms that differ from the default get an entry.
        if enabled != config.room_enabled(name) || config.room(name).is_some() {
            config.room_mut(name).enabled = enabled;
        }
    }
    println!("  ✓ Outputs: {}", picked.iter().map(|n| config.output_description(n)).collect::<Vec<_>>().join(", "));
}

fn choose_sound(wizard: &Wizard, config: &mut Config, fresh: bool) {
    println!("    1) Shortest delay   WAV, lossless, about 0.2 s behind. Best for video and games;");
    println!("                        needs a solid network (about 1.5 Mbit/s per room).");
    println!("    2) Most robust      AAC, about 0.6 s behind. Forgiving on weak Wi-Fi.");
    let default = match config.encoding.format {
        _ if fresh => "1",
        Format::Wav => "1",
        _ => "2",
    };
    loop {
        match wizard.ask("  What matters more? 1 or 2", default).as_str() {
            "1" => {
                config.encoding.format = Format::Wav;
                println!("  ✓ WAV. If you ever hear dropouts, choose \"balanced\" delay or AAC in the control panel.");
                return;
            }
            "2" => {
                config.encoding.format = Format::Aac;
                println!("  ✓ AAC {} kbps.", config.encoding.aac_bitrate);
                return;
            }
            _ => println!("  Please answer 1 or 2."),
        }
    }
}

fn open_firewall(wizard: &Wizard, config: &Config, rooms: &[Zone]) {
    let check = doctor::check_firewall(config, rooms);
    let Some(firewall) = doctor::firewall() else {
        show(&check);
        return;
    };
    let port = config.network.port;
    let subnet = rooms.first().and_then(|z| doctor::subnet_of(z.speaker.ip));
    let command = doctor::firewall_command(firewall, port, subnet.as_deref());
    println!("  ! A firewall is on. The speakers fetch the sound from TCP port {port} on this PC,");
    println!("    so the firewall has to let them in. That takes this command:");
    println!("      {}", command.join(" "));
    // Never without a person at the keyboard: it asks for the password.
    if !wizard.interactive {
        println!("    Run it if a room stays silent.");
        return;
    }
    if !wizard.confirm("  Run it now? (asks for your password)", true) {
        println!("    Skipped. Run it later if a room stays silent.");
        return;
    }
    let ran = Command::new(&command[0]).args(&command[1..]).status().is_ok_and(|s| s.success());
    let reloaded = ran
        && (firewall != doctor::Firewall::Firewalld
            || Command::new("sudo").args(["firewall-cmd", "--reload"]).status().is_ok_and(|s| s.success()));
    if reloaded {
        println!("  ✓ The speakers can reach port {port}.");
    } else {
        println!("  ! That did not work. Run the command yourself if a room stays silent.");
    }
}

/// Waits for the service to say where its control panel is.
fn wait_for_service(timeout: Duration) -> Option<instance::Running> {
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

pub fn run(options: &Options) -> Result<()> {
    let wizard = Wizard {
        interactive: !options.yes && io::stdin().is_terminal() && io::stdout().is_terminal(),
    };
    let loaded = Config::load();
    if let Some(error) = loaded.error {
        bail!("{error}\nFix the file, or start afresh with `klinke config reset`, then run setup again.");
    }
    let fresh = !loaded.exists;
    let mut config = loaded.config;
    const STEPS: usize = 5;
    println!("Klinke setup");
    println!("Press Enter to take the answer in [brackets].");

    heading(1, STEPS, "Checking this PC");
    check_this_pc(&wizard, &config)?;

    heading(2, STEPS, "Finding your Sonos rooms");
    let rooms = find_rooms(&wizard)?;
    choose_rooms(&wizard, &mut config, &rooms);

    heading(3, STEPS, "Sound");
    choose_sound(&wizard, &mut config, fresh);

    heading(4, STEPS, "Network");
    show(&doctor::check_port(&config));
    open_firewall(&wizard, &config, &rooms);

    heading(5, STEPS, "Running in the background");
    let path = config.save()?;
    println!("  ✓ Settings saved to {}", path.display());
    let busy_elsewhere = instance::is_locked() && instance::running().is_none();
    let state = service::state();
    let install = !options.no_service
        && state.available
        && !instance::in_flatpak()
        && !busy_elsewhere
        && wizard.confirm("  Start Klinke now and whenever you log in?", true);
    let mut running = None;
    if install {
        service::install(true)?;
        println!("  ✓ Klinke runs in the background from now on (systemd user service \"klinke\")");
        if let Ok(entry) = service::install_menu_entry() {
            println!("  ✓ \"Klinke\" is in your application menu ({})", entry.display());
        }
        running = wait_for_service(Duration::from_secs(10));
        if running.is_none() {
            println!("  ! It has not come up yet. See what it says: journalctl --user -u klinke -n 30");
        }
    } else if busy_elsewhere {
        println!("  ! A `klinke stream` is running in another terminal. Stop it, then run `klinke install`.");
    } else if !state.available {
        println!("  ! systemd's user services are not available here. Start Klinke yourself with `klinke speakers`,");
        println!("    or add that command to your desktop's autostart.");
    } else {
        println!("  Not installed. Start it yourself with `klinke speakers`, or later with `klinke install`.");
    }

    let offered: Vec<&Zone> = rooms.iter().filter(|z| config.room_enabled(&z.name)).collect();
    if let (Some(running), Some(room)) = (&running, offered.first())
        && running.panel.is_some()
        && wizard.interactive
        && wizard.confirm(&format!("  Play a short test sound in {}?", room.name), true)
    {
        // The service needs a moment to find the rooms and create the outputs.
        thread::sleep(Duration::from_secs(5));
        match client::post(running, "/api/test", &json!({ "room": room.name })) {
            Ok(_) => println!("  ♪ Three notes should come from {} within about 15 seconds.", room.name),
            Err(e) => println!("  ! The test sound could not be played: {e:#}"),
        }
    }

    // Started just now, or already running from before.
    let panel = running.or_else(instance::running).and_then(|r| r.panel);
    println!("\nAll set.\n");
    // First things first: where to go now.
    match &panel {
        Some(panel) => {
            println!("  The control panel:  {panel}");
            println!("  (also \"Klinke\" in your application menu, or `klinke open`)\n");
            println!("  • Click \"Send it here\" on a room there and play anything on this PC.");
        }
        None => println!("  • The control panel opens with `klinke open`, once Klinke is running."),
    }
    if let Some(room) = offered.first() {
        println!(
            "  • Or choose \"{}\" as the output in your sound settings.",
            config.output_description(&room.name)
        );
    }
    println!("  • The volume keys then control the speaker.");
    println!("  • Something not working? `klinke doctor` checks everything.");
    if let Some(panel) = &panel
        && wizard.interactive
        && wizard.confirm("\n  Open the control panel now?", true)
    {
        open_in_browser(panel);
    }
    Ok(())
}

/// Opens a page in the user's browser, detached from this terminal.
fn open_in_browser(url: &str) {
    let opened = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if opened.is_err() {
        println!("  Open it in your browser: {url}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooms_are_picked_by_number_or_name() {
        let rooms: Vec<String> = ["Arbeitszimmer", "Bad", "Küche", "Living Room"].map(String::from).to_vec();
        let pick = |answer: &str| pick_rooms(answer, &rooms);
        assert_eq!(pick(""), Some(rooms.clone()));
        assert_eq!(pick("ALL"), Some(rooms.clone()));
        assert_eq!(pick("1,3"), Some(vec!["Arbeitszimmer".into(), "Küche".into()]));
        assert_eq!(pick("2 4"), Some(vec!["Bad".into(), "Living Room".into()]));
        assert_eq!(pick("küche, living room, 1"), Some(vec!["Küche".into(), "Living Room".into(), "Arbeitszimmer".into()]));
        assert_eq!(pick("3, 3"), Some(vec!["Küche".into()]));
        assert_eq!(pick("0"), None);
        assert_eq!(pick("5"), None);
        assert_eq!(pick("garage"), None);
        assert_eq!(pick(","), None);
    }

    #[test]
    fn without_a_terminal_every_answer_is_the_default() {
        let wizard = Wizard { interactive: false };
        assert_eq!(wizard.ask("Port", "8000"), "8000");
        assert!(wizard.confirm("Go on?", true));
        assert!(!wizard.confirm("Really?", false));
    }
}
