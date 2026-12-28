//! Running Klinke in the background: a systemd user service that starts
//! at login, and an entry in the application menu that opens the control
//! panel.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::config_dir;
use crate::instance::in_flatpak;

pub const UNIT: &str = "klinke.service";
const WINDOW: &str = "klinke-window";
/// Where a distribution package (.deb, .rpm) puts its files.
const PACKAGED_PROGRAM: &str = "/usr/bin/klinke";
const PACKAGED_UNIT: &str = "/usr/lib/systemd/user/klinke.service";
/// Named after the window's application id: Wayland desktops find a window's
/// name and icon by it, and software centres the description.
const PACKAGED_MENU_ENTRY: &str = "/usr/share/applications/io.github.mcdax.klinke.desktop";

const ICON: &str = include_str!("../assets/klinke.svg");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The unit file is in place.
    pub installed: bool,
    /// Starts at login.
    pub enabled: bool,
    /// Running now, as the service.
    pub active: bool,
    /// systemd's user services can be used on this system at all.
    pub available: bool,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"))
}

fn unit_dir() -> PathBuf {
    // ~/.config/systemd/user, next to ~/.config/klinke
    config_dir().parent().map(Path::to_path_buf).unwrap_or_else(|| home().join(".config")).join("systemd/user")
}

pub fn unit_path() -> PathBuf {
    unit_dir().join(UNIT)
}

fn desktop_path() -> PathBuf {
    data_dir().join("applications/klinke.desktop")
}

fn icon_path() -> PathBuf {
    data_dir().join("icons/hicolor/scalable/apps/klinke.svg")
}

fn systemctl(args: &[&str]) -> Result<String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("could not run systemctl")?;
    if !output.status.success() {
        bail!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn systemctl_says(args: &[&str]) -> bool {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether Klinke runs from a distribution package that brought `file`
/// along. Then that file is used, and nothing is written into the home
/// directory that would outlive the package.
fn packaged(program: &Path, file: &str) -> bool {
    program == Path::new(PACKAGED_PROGRAM) && Path::new(file).is_file()
}

/// The window for the control panel, a program of its own that not every
/// installation has: next to Klinke, or on the PATH.
pub fn window_program() -> Option<PathBuf> {
    let beside = program().ok().and_then(|p| Some(p.parent()?.join(WINDOW)));
    let on_path = std::env::var_os("PATH").map(|paths| std::env::split_paths(&paths).map(|dir| dir.join(WINDOW)).collect::<Vec<_>>());
    beside.into_iter().chain(on_path.unwrap_or_default()).find(|p| p.is_absolute() && p.is_file())
}

/// In a Flatpak the desktop starts Klinke at login, and does not tell whether
/// it is going to: this file remembers what was agreed.
fn flatpak_autostart_note() -> PathBuf {
    config_dir().join("autostart")
}

fn set_flatpak_autostart(on: bool) -> Result<()> {
    let window = window_program().context("this Flatpak is incomplete: klinke-window is missing")?;
    let output = Command::new(window)
        .args(["--autostart", if on { "on" } else { "off" }])
        .stdin(Stdio::null())
        .output()
        .context("could not run klinke-window")?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        bail!("{}", said.trim().lines().last().unwrap_or("the desktop did not allow it"));
    }
    if on {
        write(&flatpak_autostart_note(), "")
    } else {
        match std::fs::remove_file(flatpak_autostart_note()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("could not note that"),
            _ => Ok(()),
        }
    }
}

pub fn state() -> State {
    if in_flatpak() {
        let agreed = flatpak_autostart_note().is_file();
        return State { installed: agreed, enabled: agreed, active: false, available: window_program().is_some() };
    }
    State {
        installed: unit_path().is_file() || program().is_ok_and(|p| packaged(&p, PACKAGED_UNIT)),
        enabled: systemctl_says(&["is-enabled", "--quiet", UNIT]),
        active: systemctl_says(&["is-active", "--quiet", UNIT]),
        // Fails where there is no systemd or no user session.
        available: systemctl_says(&["show-environment"]),
    }
}

/// The path to start Klinke by. A stable one is preferred over where the
/// binary really lives: `~/.nix-profile/bin/klinke` and the like are links
/// that keep pointing at the current version after an update.
pub fn program() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("could not find Klinke's own path")?;
    let real = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    let candidates = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).map(|dir| dir.join("klinke")).collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(pick_program(&exe, &real, &candidates, |p| p.canonicalize().ok()))
}

/// The path this process was started by, if that is a full path: after an
/// update that link (~/.nix-profile/bin, /usr/bin) is the new version, while
/// the file this process runs from is the old one.
pub fn started_as() -> Option<PathBuf> {
    std::env::args_os().next().map(PathBuf::from).filter(|p| p.is_absolute() && p.is_file())
}

/// Whether this process is the systemd service, not one started by hand.
pub fn is_the_unit() -> bool {
    let in_unit = |groups: &str| groups.lines().any(|line| line.ends_with(&format!("/{UNIT}")));
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|groups| in_unit(&groups))
}

/// The environment of the user's session, as far as the desktop has told
/// systemd: one `NAME=value` a line.
pub fn manager_environment() -> Result<String> {
    systemctl(&["show-environment"])
}

fn pick_program(exe: &Path, real: &Path, candidates: &[PathBuf], resolve: impl Fn(&Path) -> Option<PathBuf>) -> PathBuf {
    candidates
        .iter()
        .find(|candidate| candidate.is_absolute() && resolve(candidate).as_deref() == Some(real))
        .cloned()
        .unwrap_or_else(|| exe.to_path_buf())
}

/// Quotes a path for `ExecStart=` and `Exec=`.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        text.into_owned()
    } else {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// The programs Klinke calls while it runs as a service.
const TOOLS: [&str; 9] = ["ffmpeg", "pactl", "paplay", "pw-play", "pw-record", "pw-link", "pw-metadata", "notify-send", "systemctl"];

/// The PATH for the service: where the tools it calls live right now (a Nix
/// profile, `~/.local/bin`…), then the usual system directories. Not the
/// whole PATH of the shell that installs it, which is full of things that
/// belong to that session.
fn service_path(search: &[PathBuf], has: impl Fn(&Path) -> bool) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for tool in TOOLS {
        if let Some(dir) = search.iter().find(|dir| dir.is_absolute() && has(&dir.join(tool)))
            && !dirs.contains(dir)
        {
            dirs.push(dir.clone());
        }
    }
    for standard in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !dirs.iter().any(|dir| dir == Path::new(standard)) {
            dirs.push(PathBuf::from(standard));
        }
    }
    dirs.iter().map(|dir| dir.to_string_lossy()).collect::<Vec<_>>().join(":")
}

pub fn unit_text(program: &Path) -> String {
    let search: Vec<PathBuf> = std::env::var_os("PATH").map(|paths| std::env::split_paths(&paths).collect()).unwrap_or_default();
    unit_text_with(program, &service_path(&search, |file| file.is_file()))
}

fn unit_text_with(program: &Path, path: &str) -> String {
    let path = path.replace('%', "%%");
    format!(
        "# Written by `klinke install`. Remove it with `klinke uninstall`.\n\
         [Unit]\n\
         Description=Klinke: Sonos rooms as sound outputs\n\
         After=pipewire-pulse.service pulseaudio.service\n\
         \n\
         [Service]\n\
         ExecStart={program} speakers\n\
         Environment=\"PATH={path}\"\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         # Klinke stops its helpers itself, after it has stopped the speakers.\n\
         KillMode=mixed\n\
         TimeoutStopSec=30\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        program = quoted(program)
    )
}

pub fn desktop_text(program: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Klinke\n\
         GenericName=Sonos Speakers\n\
         GenericName[de]=Sonos-Lautsprecher\n\
         Comment=Play this PC's sound on Sonos speakers\n\
         Comment[de]=Den Ton dieses PCs auf Sonos-Lautsprechern abspielen\n\
         Exec={program} open\n\
         Icon=klinke\n\
         Terminal=false\n\
         Categories=AudioVideo;Audio;Settings;\n\
         Keywords=Sonos;Speaker;Audio;Stream;Lautsprecher;\n\
         StartupNotify=false\n",
        program = quoted(program)
    )
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

/// Adds Klinke to the application menu.
pub fn install_menu_entry() -> Result<PathBuf> {
    let program = program()?;
    if packaged(&program, PACKAGED_MENU_ENTRY) {
        // One of our own from an earlier install would be a second Klinke in
        // the menu.
        for path in [desktop_path(), icon_path()] {
            let _ = std::fs::remove_file(path);
        }
        return Ok(PathBuf::from(PACKAGED_MENU_ENTRY));
    }
    write(&icon_path(), ICON)?;
    write(&desktop_path(), &desktop_text(&program))?;
    // Not every desktop watches the directory; tell it, if the tool is there.
    let _ = Command::new("update-desktop-database")
        .arg(desktop_path().parent().unwrap_or(Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(desktop_path())
}

/// Installs the service so that it starts at login, and starts it now if
/// asked.
pub fn install(start: bool) -> Result<PathBuf> {
    if in_flatpak() {
        bail!("this is the Flatpak: turn on \"Start when I log in\" in Klinke's settings instead");
    }
    if !state().available {
        bail!(
            "systemd's user services are not available here. Add `{} speakers` to your desktop's autostart instead",
            program()?.display()
        );
    }
    let program = program()?;
    let path = if packaged(&program, PACKAGED_UNIT) {
        // A unit of our own from an earlier install would take precedence
        // over the package's and point somewhere else.
        let _ = std::fs::remove_file(unit_path());
        PathBuf::from(PACKAGED_UNIT)
    } else {
        let path = unit_path();
        write(&path, &unit_text(&program))?;
        path
    };
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;
    if start {
        // Restart, so that a newer binary or unit takes effect.
        systemctl(&["restart", UNIT])?;
    }
    Ok(path)
}

/// Stops the service and removes it, and the menu entry with it. What a
/// distribution package installed stays; removing the package removes that.
pub fn uninstall() -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    if Path::new(PACKAGED_UNIT).is_file() {
        let _ = systemctl(&["disable", "--now", UNIT]);
    }
    let path = unit_path();
    if path.is_file() {
        let _ = systemctl(&["disable", "--now", UNIT]);
        std::fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?;
        removed.push(path);
    }
    if !removed.is_empty() {
        let _ = systemctl(&["daemon-reload"]);
    }
    for path in [desktop_path(), icon_path()] {
        if path.is_file() && std::fs::remove_file(&path).is_ok() {
            removed.push(path);
        }
    }
    Ok(removed)
}

/// Turns starting at login on or off, for the control panel's switch.
pub fn set_autostart(on: bool) -> Result<()> {
    if in_flatpak() {
        set_flatpak_autostart(on)
    } else if on {
        // Already running, perhaps in a terminal: it takes over at the next login.
        install(false).map(|_| ())
    } else if state().installed {
        systemctl(&["disable", UNIT]).map(|_| ())
    } else {
        Ok(())
    }
}

pub fn start() -> Result<()> {
    systemctl(&["start", UNIT]).map(|_| ())
}

pub fn stop() -> Result<()> {
    systemctl(&["stop", UNIT]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_starts_the_service_and_lets_it_clean_up() {
        let unit = unit_text_with(Path::new("/home/me/.cargo/bin/klinke"), "/usr/bin:/bin");
        assert!(unit.contains("\nExecStart=/home/me/.cargo/bin/klinke speakers\n"), "{unit}");
        assert!(unit.contains("\nEnvironment=\"PATH=/usr/bin:/bin\"\n"), "{unit}");
        assert!(unit.contains("\nKillMode=mixed\n"));
        assert!(unit.contains("\nRestart=on-failure\n"));
        assert!(unit.contains("\nWantedBy=default.target\n"));
        let spaced = unit_text(Path::new("/home/me/My Apps/klinke"));
        assert!(spaced.contains("ExecStart=\"/home/me/My Apps/klinke\" speakers"), "{spaced}");
    }

    #[test]
    fn the_service_path_holds_the_tools_and_the_usual_directories() {
        let search = [
            PathBuf::from("/home/me/bin"),
            PathBuf::from("relative/bin"),
            PathBuf::from("/home/me/.nix-profile/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/nix/store/abc-kitty/bin"),
        ];
        // ffmpeg comes from the Nix profile, everything else from the system.
        let has = |file: &Path| file == Path::new("/home/me/.nix-profile/bin/ffmpeg") || (file.starts_with("/usr/bin") && !file.ends_with("ffmpeg"));
        assert_eq!(service_path(&search, has), "/home/me/.nix-profile/bin:/usr/bin:/usr/local/bin:/bin");
        // Nothing found at all: still a PATH that works on an ordinary system.
        assert_eq!(service_path(&search, |_| false), "/usr/local/bin:/usr/bin:/bin");
    }

    #[test]
    fn the_packaged_files_match_what_install_writes() {
        // The .deb and .rpm ship these; keep them in step with the program.
        let entry = include_str!("../packaging/io.github.mcdax.klinke.desktop");
        let written = desktop_text(Path::new(PACKAGED_PROGRAM));
        assert_eq!(entry, written.replace("\nIcon=klinke\n", "\nIcon=io.github.mcdax.klinke\n"));
        let unit = include_str!("../packaging/klinke.service");
        let written = unit_text_with(Path::new(PACKAGED_PROGRAM), "x");
        let essential = |text: &str| -> Vec<String> {
            text.lines().filter(|l| !l.starts_with('#') && !l.starts_with("Environment=") && !l.is_empty()).map(String::from).collect()
        };
        assert_eq!(essential(unit), essential(&written));
        // Only the packaged program uses the packaged files.
        assert!(!packaged(Path::new("/home/me/.local/bin/klinke"), "/"));
        assert!(!packaged(Path::new(PACKAGED_PROGRAM), "/no/such/file"));
    }

    #[test]
    fn the_menu_entry_opens_the_panel() {
        let entry = desktop_text(Path::new("/usr/bin/klinke"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nExec=/usr/bin/klinke open\n"));
        assert!(entry.contains("\nIcon=klinke\n"));
        assert!(ICON.contains("<svg"));
    }

    #[test]
    fn a_stable_link_is_preferred_over_the_real_path() {
        let exe = Path::new("/nix/store/abc-klinke/bin/klinke");
        let resolve = |p: &Path| match p.to_str()? {
            "/home/me/.nix-profile/bin/klinke" => Some(exe.to_path_buf()),
            "/usr/bin/klinke" => Some(PathBuf::from("/usr/bin/klinke")),
            _ => None,
        };
        let candidates = [
            PathBuf::from("bin/klinke"),
            PathBuf::from("/usr/bin/klinke"),
            PathBuf::from("/home/me/.nix-profile/bin/klinke"),
        ];
        assert_eq!(pick_program(exe, exe, &candidates, resolve), Path::new("/home/me/.nix-profile/bin/klinke"));
        // Not on the PATH at all: the binary itself.
        assert_eq!(pick_program(exe, exe, &candidates[..2], resolve), exe);
    }
}
