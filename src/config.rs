//! Settings, kept in `~/.config/klinke/config.toml`.
//!
//! Klinke writes the file itself (setup, the control panel, `klinke
//! config set`, `klinke calibrate`), always with a comment for every
//! option, and it can be edited by hand as well. A file that does not parse
//! is never overwritten silently: the defaults apply and the reason is shown.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use log::warn;
use serde::{Deserialize, Serialize};

use crate::format::{AAC_BITRATE_RANGE, DEFAULT_AAC_BITRATE, DEFAULT_MP3_BITRATE, DEFAULT_SAMPLE_RATE};
use crate::format::{Encoding, Format, MP3_BITRATES, SAMPLE_RATES};

/// The longest trim that can make sense: AAC buffers about 7 s.
const MAX_TRIM_MS: u64 = 20_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub encoding: EncodingConfig,
    pub latency: Latency,
    pub network: Network,
    pub outputs: Outputs,
    pub volume: Volume,
    pub stream: StreamDefaults,
    pub panel: Panel,
    pub desktop: Desktop,
    pub calibrate: Calibrate,
    pub music_assistant: MusicAssistant,
    pub rooms: BTreeMap<String, RoomConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EncodingConfig {
    pub format: Format,
    pub aac_bitrate: u32,
    pub mp3_bitrate: u32,
    pub sample_rate: u32,
    /// A room whose network does not keep up with WAV plays AAC instead,
    /// until a check says the network would carry WAV again.
    pub fallback: bool,
}

impl Default for EncodingConfig {
    fn default() -> Self {
        EncodingConfig {
            format: Format::default(),
            aac_bitrate: DEFAULT_AAC_BITRATE,
            mp3_bitrate: DEFAULT_MP3_BITRATE,
            sample_rate: DEFAULT_SAMPLE_RATE,
            fallback: true,
        }
    }
}

/// How much of the speaker's start-up buffer is skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DelayMode {
    /// The room's own trim, or the format's default.
    #[default]
    Low,
    /// A little less than `Low`, leaving room for network hiccups.
    Balanced,
    /// Nothing is skipped.
    Stable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Latency {
    pub mode: DelayMode,
    /// A fixed trim for every room, instead of the mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_ms: Option<u64>,
    pub capture_block_ms: u32,
    pub silence_wait_seconds: u32,
}

impl Default for Latency {
    fn default() -> Self {
        Latency {
            mode: DelayMode::default(),
            trim_ms: None,
            capture_block_ms: 5,
            silence_wait_seconds: 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    pub port: u16,
    /// "auto", or the IPv4 address of this PC the speakers should fetch from.
    pub address: String,
}

impl Default for Network {
    fn default() -> Self {
        Network {
            port: 8000,
            address: "auto".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Outputs {
    /// Name of a room's output in the sound settings; `{room}` is the room.
    pub name: String,
    /// What the Sonos app shows as playing; `{host}` is this PC's name.
    pub title: String,
    pub idle_seconds: u64,
    pub rescan_minutes: u64,
}

impl Default for Outputs {
    fn default() -> Self {
        Outputs {
            name: "{room} (Sonos)".to_string(),
            title: "Klinke from {host}".to_string(),
            idle_seconds: 15,
            rescan_minutes: 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Volume {
    /// The output's volume and mute control the speaker.
    pub sync: bool,
    /// The Sonos volume that 100 % on this PC stands for.
    pub max: u8,
}

impl Default for Volume {
    fn default() -> Self {
        Volume { sync: true, max: 100 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StreamDefaults {
    /// Room for `klinke stream` when `--room` is not given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// "virtual", "default", or the name of an output or input device.
    pub source: String,
}

impl Default for StreamDefaults {
    fn default() -> Self {
        StreamDefaults {
            room: None,
            source: "virtual".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Panel {
    pub enabled: bool,
    pub port: u16,
}

impl Default for Panel {
    fn default() -> Self {
        Panel { enabled: true, port: 8008 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Desktop {
    /// Show a desktop notification when a room cannot be started.
    pub notifications: bool,
    /// Show an icon in the desktop's tray.
    pub tray: bool,
}

impl Default for Desktop {
    fn default() -> Self {
        Desktop { notifications: true, tray: true }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Calibrate {
    /// Measure a room silently after its first use, if it has no trim yet.
    pub auto: bool,
    /// Part of the name of the microphone to calibrate with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<String>,
}

impl Default for Calibrate {
    fn default() -> Self {
        Calibrate { auto: true, mic: None }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MusicAssistant {
    /// Where Music Assistant's web page is; empty turns all this off.
    pub address: String,
    /// A long-lived access token from its user settings.
    pub token: String,
    /// The players offered as sound outputs, by their ids.
    pub players: Vec<String>,
    /// Name of a player's output in the sound settings; `{room}` is the player.
    pub name: String,
    /// The port Music Assistant takes sound on.
    pub sendspin_port: u16,
}

impl Default for MusicAssistant {
    fn default() -> Self {
        MusicAssistant {
            address: String::new(),
            token: String::new(),
            players: Vec::new(),
            name: "{room} (Music Assistant)".to_string(),
            sendspin_port: 8927,
        }
    }
}

impl MusicAssistant {
    /// The base of its HTTP API and the `host:port` it takes sound on; `None`
    /// if it is not set up.
    pub fn server(&self) -> Option<(String, String)> {
        if self.token.is_empty() {
            return None;
        }
        let (host, port) = self.host_and_port().ok()??;
        Some((format!("http://{host}:{port}"), format!("{host}:{}", self.sendspin_port)))
    }

    fn host_and_port(&self) -> Result<Option<(String, u16)>> {
        let address = self.address.trim();
        if address.is_empty() {
            return Ok(None);
        }
        if address.starts_with("https://") {
            bail!("music_assistant.address must begin with http://; Klinke does not speak https");
        }
        let rest = address.strip_prefix("http://").unwrap_or(address).trim_end_matches('/');
        let (host, port) = match rest.split_once(':') {
            Some((host, port)) => (host, port.parse().ok().filter(|&p| p != 0)),
            None => (rest, Some(8095)),
        };
        match port {
            Some(port) if !host.is_empty() && host.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_')) => {
                Ok(Some((host.to_string(), port)))
            }
            _ => bail!("music_assistant.address must look like http://192.168.1.10:8095, not {address:?}"),
        }
    }

    fn validate(&self) -> Result<()> {
        self.host_and_port()?;
        if self.token.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("music_assistant.token must not contain spaces or line breaks");
        }
        if self.players.iter().any(|p| p.trim().is_empty()) {
            bail!("music_assistant.players contains an empty id");
        }
        if !self.name.contains("{room}") {
            bail!("music_assistant.name must contain {{room}}, for example \"{{room}} (Music Assistant)\"");
        }
        if self.name.chars().any(|c| matches!(c, '"' | '\'' | '\\')) {
            bail!("music_assistant.name must not contain quotes or backslashes");
        }
        if self.sendspin_port == 0 {
            bail!("music_assistant.sendspin_port must not be 0");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoomConfig {
    /// Offer the room as a sound output.
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_wav_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_aac_ms: Option<u64>,
    /// How far behind the room is with WAV and nothing trimmed, as measured;
    /// for the delay shown to the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub untrimmed_wav_ms: Option<u64>,
}

impl Default for RoomConfig {
    fn default() -> Self {
        RoomConfig {
            enabled: true,
            max_volume: None,
            trim_wav_ms: None,
            trim_aac_ms: None,
            untrimmed_wav_ms: None,
        }
    }
}

impl RoomConfig {
    pub fn trim(&self, format: Format) -> Option<Duration> {
        match format {
            Format::Wav => self.trim_wav_ms,
            Format::Aac => self.trim_aac_ms,
            Format::Mp3 => None,
        }
        .map(Duration::from_millis)
    }

    pub fn set_trim(&mut self, format: Format, trim: Option<Duration>) {
        let ms = trim.map(|t| t.as_millis() as u64);
        match format {
            Format::Wav => self.trim_wav_ms = ms,
            Format::Aac => self.trim_aac_ms = ms,
            Format::Mp3 => {}
        }
    }
}

/// Where a trim came from, for telling the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrimSource {
    /// The format is not trimmed (MP3).
    Unsupported,
    /// `--trim` on the command line.
    Flag,
    /// The delay mode is "stable".
    Off,
    /// `latency.trim_ms`.
    Fixed,
    /// The room's own value, from `calibrate` or set by hand.
    Room,
    /// The format's built-in value.
    Default,
}

/// What `klinke stream` captures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A Klinke output that the audio is routed into; nothing plays locally.
    Virtual,
    /// The current default output, which keeps playing.
    DefaultOutput,
    /// An output (its monitor is recorded) or an input such as a line-in.
    Device(String),
}

impl Source {
    pub fn parse(text: &str) -> Source {
        match text.trim() {
            "" | "virtual" => Source::Virtual,
            "default" => Source::DefaultOutput,
            name => Source::Device(name.to_string()),
        }
    }
}

/// The result of reading the configuration file.
pub struct Loaded {
    pub config: Config,
    /// Why the file could not be used. The defaults are in effect then.
    pub error: Option<String>,
    /// Whether there is a configuration file at all.
    pub exists: bool,
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("klinke")
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config.toml")
    }

    pub fn load() -> Loaded {
        Self::load_from(&Self::path())
    }

    /// Reads the configuration, logging a problem instead of returning it.
    pub fn load_or_default() -> Config {
        let loaded = Self::load();
        if let Some(error) = &loaded.error {
            warn!("{error}");
        }
        loaded.config
    }

    /// Reads the configuration for changing it. A broken file is an error
    /// here, so that it is not replaced by the defaults.
    pub fn load_for_editing() -> Result<Config> {
        let loaded = Self::load();
        match loaded.error {
            Some(error) => bail!("{error}\nFix the file, or start afresh with `klinke config reset`."),
            None => Ok(loaded.config),
        }
    }

    pub fn load_from(path: &Path) -> Loaded {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Loaded { config: Config::default(), error: None, exists: false };
            }
            Err(e) => {
                return Loaded {
                    config: Config::default(),
                    error: Some(format!("Could not read {}: {e}. Using the default settings.", path.display())),
                    exists: true,
                };
            }
        };
        match Self::parse(&text) {
            Ok(config) => Loaded { config, error: None, exists: true },
            Err(e) => Loaded {
                config: Config::default(),
                error: Some(format!("{} has a problem: {e:#}. Using the default settings.", path.display())),
                exists: true,
            },
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text).map_err(|e| anyhow!("{}", e.to_string().trim()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::path();
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
        }
        // Keep a file that someone wrote by hand and that does not parse.
        if let Ok(existing) = std::fs::read_to_string(path)
            && Self::parse(&existing).is_err()
        {
            let backup = path.with_extension("toml.broken");
            if std::fs::copy(path, &backup).is_ok() {
                warn!("The old settings did not parse; kept a copy as {}", backup.display());
            }
        }
        let temporary = path.with_extension("toml.tmp");
        let write = || {
            let _ = std::fs::remove_file(&temporary);
            // The token for Music Assistant is nobody else's business.
            let mode = if self.music_assistant.token.is_empty() { 0o666 } else { 0o600 };
            let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temporary)?;
            file.write_all(self.to_toml().as_bytes())
        };
        write().with_context(|| format!("could not write {}", temporary.display()))?;
        std::fs::rename(&temporary, path).with_context(|| format!("could not write {}", path.display()))?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let e = &self.encoding;
        if !AAC_BITRATE_RANGE.contains(&e.aac_bitrate) {
            bail!("encoding.aac_bitrate must be between 64 and 320, not {}", e.aac_bitrate);
        }
        if !MP3_BITRATES.contains(&e.mp3_bitrate) {
            bail!("encoding.mp3_bitrate must be one of {MP3_BITRATES:?}, not {}", e.mp3_bitrate);
        }
        if !SAMPLE_RATES.contains(&e.sample_rate) {
            bail!("encoding.sample_rate must be 44100 or 48000, not {}", e.sample_rate);
        }
        let l = &self.latency;
        if l.trim_ms.is_some_and(|ms| ms > MAX_TRIM_MS) {
            bail!("latency.trim_ms must be at most {MAX_TRIM_MS}");
        }
        if !(2..=100).contains(&l.capture_block_ms) {
            bail!("latency.capture_block_ms must be between 2 and 100, not {}", l.capture_block_ms);
        }
        if l.silence_wait_seconds > 30 {
            bail!("latency.silence_wait_seconds must be at most 30, not {}", l.silence_wait_seconds);
        }
        if self.network.port == 0 {
            bail!("network.port must not be 0");
        }
        if self.network.address != "auto" && self.network.address.parse::<Ipv4Addr>().is_err() {
            bail!(
                "network.address must be \"auto\" or an IPv4 address of this PC, not {:?}",
                self.network.address
            );
        }
        if !self.outputs.name.contains("{room}") {
            bail!("outputs.name must contain {{room}}, for example \"{{room}} (Sonos)\"");
        }
        if self.outputs.name.chars().any(|c| matches!(c, '"' | '\'' | '\\')) {
            bail!("outputs.name must not contain quotes or backslashes");
        }
        if self.outputs.title.trim().is_empty() {
            bail!("outputs.title must not be empty");
        }
        if !(1..=3600).contains(&self.outputs.idle_seconds) {
            bail!("outputs.idle_seconds must be between 1 and 3600, not {}", self.outputs.idle_seconds);
        }
        if self.outputs.rescan_minutes > 1440 {
            bail!("outputs.rescan_minutes must be at most 1440, not {}", self.outputs.rescan_minutes);
        }
        if !(1..=100).contains(&self.volume.max) {
            bail!("volume.max must be between 1 and 100, not {}", self.volume.max);
        }
        if self.panel.port == 0 {
            bail!("panel.port must not be 0");
        }
        if self.panel.enabled && self.panel.port == self.network.port {
            bail!("panel.port and network.port must differ (both are {})", self.panel.port);
        }
        self.music_assistant.validate()?;
        for (name, room) in &self.rooms {
            if name.trim().is_empty() {
                bail!("a room in [rooms] has no name");
            }
            if room.max_volume.is_some_and(|v| !(1..=100).contains(&v)) {
                bail!("rooms.{name}.max_volume must be between 1 and 100");
            }
            if room.trim_wav_ms.is_some_and(|ms| ms > MAX_TRIM_MS) || room.trim_aac_ms.is_some_and(|ms| ms > MAX_TRIM_MS) {
                bail!("rooms.{name}: a trim must be at most {MAX_TRIM_MS} ms");
            }
            if room.untrimmed_wav_ms.is_some_and(|ms| ms > MAX_TRIM_MS) {
                bail!("rooms.{name}.untrimmed_wav_ms must be at most {MAX_TRIM_MS}");
            }
        }
        Ok(())
    }

    /// The stream described by `[encoding]`.
    pub fn encoding(&self) -> Encoding {
        let e = &self.encoding;
        let bitrate = match e.format {
            Format::Aac => Some(e.aac_bitrate),
            Format::Mp3 => Some(e.mp3_bitrate),
            Format::Wav => None,
        };
        Encoding {
            format: e.format,
            bitrate,
            sample_rate: e.sample_rate,
        }
    }

    /// What a room plays when its network does not keep up with WAV.
    pub fn fallback_encoding(&self) -> Encoding {
        Encoding {
            format: Format::Aac,
            bitrate: Some(self.encoding.aac_bitrate),
            sample_rate: self.encoding.sample_rate,
        }
    }

    /// What Music Assistant is sent.
    pub fn plain_encoding(&self) -> Encoding {
        Encoding {
            format: Format::Wav,
            bitrate: None,
            sample_rate: self.encoding.sample_rate,
        }
    }

    /// Sets the format and, if given, that format's bitrate, as the command
    /// line does.
    pub fn override_encoding(&mut self, format: Option<Format>, bitrate: Option<u32>, sample_rate: Option<u32>) -> Result<()> {
        if let Some(format) = format {
            self.encoding.format = format;
        }
        if let Some(rate) = sample_rate {
            self.encoding.sample_rate = rate;
        }
        if let Some(kbps) = self.encoding.format.resolve_bitrate(bitrate)?.filter(|_| bitrate.is_some()) {
            match self.encoding.format {
                Format::Aac => self.encoding.aac_bitrate = kbps,
                Format::Mp3 => self.encoding.mp3_bitrate = kbps,
                Format::Wav => {}
            }
        }
        self.validate()
    }

    pub fn capture_block(&self) -> Duration {
        Duration::from_millis(u64::from(self.latency.capture_block_ms))
    }

    pub fn silence_wait(&self) -> Duration {
        Duration::from_secs(u64::from(self.latency.silence_wait_seconds))
    }

    pub fn idle(&self) -> Duration {
        Duration::from_secs(self.outputs.idle_seconds.max(1))
    }

    /// The address to offer the stream on, unless it is chosen per speaker.
    pub fn fixed_address(&self) -> Option<Ipv4Addr> {
        self.network.address.parse().ok()
    }

    /// A room's settings, matched by name ignoring case.
    pub fn room(&self, name: &str) -> Option<&RoomConfig> {
        let wanted = name.to_lowercase();
        self.rooms.iter().find(|(n, _)| n.to_lowercase() == wanted).map(|(_, r)| r)
    }

    /// A room's settings for changing, created if there are none yet.
    pub fn room_mut(&mut self, name: &str) -> &mut RoomConfig {
        let key = self.room_key(name);
        self.rooms.entry(key).or_default()
    }

    /// The name the room is filed under, which may differ in case.
    fn room_key(&self, name: &str) -> String {
        let wanted = name.to_lowercase();
        self.rooms
            .keys()
            .find(|n| n.to_lowercase() == wanted)
            .cloned()
            .unwrap_or_else(|| name.to_string())
    }

    pub fn room_enabled(&self, name: &str) -> bool {
        self.room(name).is_none_or(|r| r.enabled)
    }

    /// The Sonos volume that 100 % on this PC stands for in this room.
    pub fn max_volume(&self, room: &str) -> u8 {
        self.room(room).and_then(|r| r.max_volume).unwrap_or(self.volume.max).clamp(1, 100)
    }

    pub fn output_description(&self, room: &str) -> String {
        self.outputs.name.replace("{room}", room)
    }

    pub fn title(&self, host: &str) -> String {
        self.outputs.title.replace("{host}", host)
    }

    /// The trim to use for a room and where it comes from: `--trim`, then the
    /// "stable" mode, then the fixed trim, then the room's own value, then the
    /// format's default; "balanced" takes a margin off the last two.
    pub fn trim(&self, flag: Option<Duration>, room: Option<&str>, format: Format) -> (Duration, TrimSource) {
        if !format.supports_trim() {
            return (Duration::ZERO, TrimSource::Unsupported);
        }
        if let Some(trim) = flag {
            return (trim, TrimSource::Flag);
        }
        if self.latency.mode == DelayMode::Stable {
            return (Duration::ZERO, TrimSource::Off);
        }
        if let Some(ms) = self.latency.trim_ms {
            return (Duration::from_millis(ms), TrimSource::Fixed);
        }
        let (trim, source) = match room.and_then(|r| self.room(r)).and_then(|r| r.trim(format)) {
            Some(trim) => (trim, TrimSource::Room),
            None => (format.default_trim(), TrimSource::Default),
        };
        match self.latency.mode {
            DelayMode::Balanced => (trim.saturating_sub(format.balanced_margin()), source),
            _ => (trim, source),
        }
    }

    /// How far behind a room is with nothing trimmed: as measured, else the
    /// usual for the format.
    pub fn untrimmed_delay(&self, room: &str, format: Format) -> Duration {
        match self.room(room).and_then(|r| r.untrimmed_wav_ms) {
            Some(ms) if format == Format::Wav => Duration::from_millis(ms),
            _ => format.untrimmed_delay(),
        }
    }

    /// Whether the service measures rooms by itself. Only WAV can be measured
    /// without a sound, and it is no use if nothing is skipped anyway.
    pub fn measures_by_itself(&self) -> bool {
        self.calibrate.auto && self.encoding.format == Format::Wav && self.latency.mode != DelayMode::Stable
    }

    /// Sets one option from text, e.g. `encoding.format` to `wav`, or
    /// `rooms.Küche.max_volume` to `60`.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let dotted = self.dotted_key(key)?;
        let raw = format!("{dotted} = {}", value.trim());
        let quoted = format!("{dotted} = {}", toml_string(value));
        // The value as written, and then as a string, so that `wav` works as
        // well as `"wav"`. The error to show is the one about the value as
        // written, unless that was not a value at all (a bare word).
        let mut error = None;
        for candidate in [raw, quoted] {
            let Ok(change) = toml::from_str::<toml::Value>(&candidate) else { continue };
            let mut tree = toml::Value::try_from(&*self)?;
            merge(&mut tree, change);
            match tree.try_into::<Config>() {
                Ok(updated) => {
                    updated.validate()?;
                    *self = updated;
                    return Ok(());
                }
                Err(e) => error = error.or_else(|| Some(anyhow!("{}", e.to_string().trim()))),
            }
        }
        Err(error.unwrap_or_else(|| anyhow!("{value:?} is not a value"))).with_context(|| format!("could not set {key}"))
    }

    /// Puts one option back to its default, or removes a room's settings.
    pub fn unset(&mut self, key: &str) -> Result<()> {
        let path = self.key_path(key)?;
        let mut tree = toml::Value::try_from(&*self)?;
        let (last, parents) = path.split_last().context("no option given")?;
        let mut node = &mut tree;
        for segment in parents {
            node = node.get_mut(segment.as_str()).with_context(|| format!("there is no option {key}"))?;
        }
        let known = node.as_table_mut().is_some_and(|t| t.remove(last.as_str()).is_some());
        let updated: Config = tree.try_into().map_err(|e: toml::de::Error| anyhow!("{}", e.to_string().trim()))?;
        // An optional setting that is not set is absent from the tree, but
        // still a real option.
        if !known && toml::Value::try_from(&updated)?.get_path(&path).is_none() && !Config::is_option(&path) {
            bail!("there is no option {key}");
        }
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    /// The value of one option, or of a whole section, as TOML.
    pub fn get(&self, key: &str) -> Result<String> {
        let path = self.key_path(key)?;
        let tree = toml::Value::try_from(self)?;
        match tree.get_path(&path) {
            Some(toml::Value::Table(table)) => Ok(toml::to_string(table)?.trim_end().to_string()),
            Some(value) => Ok(value.to_string()),
            None if Config::is_option(&path) => Ok("(not set)".to_string()),
            None => bail!("there is no option {key}"),
        }
    }

    /// Every option as `("section.key", "value")`, sorted by name.
    pub fn entries(&self) -> Vec<(String, String)> {
        fn walk(prefix: &str, value: &toml::Value, out: &mut Vec<(String, String)>) {
            match value {
                toml::Value::Table(table) => {
                    for (key, value) in table {
                        let key = if prefix.is_empty() { toml_key(key) } else { format!("{prefix}.{}", toml_key(key)) };
                        walk(&key, value, out);
                    }
                }
                // People paste this list when they ask for help.
                toml::Value::String(token) if prefix == "music_assistant.token" && !token.is_empty() => {
                    out.push((prefix.to_string(), "(set)".to_string()));
                }
                other => out.push((prefix.to_string(), other.to_string())),
            }
        }
        let mut out = Vec::new();
        if let Ok(tree) = toml::Value::try_from(self) {
            walk("", &tree, &mut out);
        }
        out
    }

    /// Whether the path names an optional setting that is currently unset.
    fn is_option(path: &[String]) -> bool {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        match path.as_slice() {
            ["latency", "trim_ms"] | ["stream", "room"] | ["calibrate", "mic"] => true,
            ["rooms", _, field] => matches!(*field, "max_volume" | "trim_wav_ms" | "trim_aac_ms" | "untrimmed_wav_ms"),
            _ => false,
        }
    }

    /// Splits `rooms."Living Room".enabled` into its parts, with the room's
    /// name as it is filed.
    fn key_path(&self, key: &str) -> Result<Vec<String>> {
        let mut path = Vec::new();
        let mut current = String::new();
        let mut quoted = false;
        for c in key.trim().chars() {
            match c {
                '"' => quoted = !quoted,
                '.' if !quoted => path.push(std::mem::take(&mut current)),
                c => current.push(c),
            }
        }
        path.push(current);
        if quoted || path.iter().any(|p| p.trim().is_empty()) {
            bail!("{key:?} is not an option; they look like encoding.format or rooms.Kitchen.enabled");
        }
        let mut path: Vec<String> = path.into_iter().map(|p| p.trim().to_string()).collect();
        if path.len() >= 2 && path[0] == "rooms" {
            path[1] = self.room_key(&path[1]);
        }
        Ok(path)
    }

    fn dotted_key(&self, key: &str) -> Result<String> {
        Ok(self.key_path(key)?.iter().map(|p| toml_key(p)).collect::<Vec<_>>().join("."))
    }

    /// The file's contents, with an explanation for every option.
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        let mut line = |text: &str| {
            out.push_str(text);
            out.push('\n');
        };
        let e = &self.encoding;
        let l = &self.latency;

        line("# Klinke settings.");
        line("#");
        line("# Change them here, in the control panel (`klinke open`) or with");
        line("# `klinke config set KEY VALUE`. A running Klinke notices when this");
        line("# file changes and applies it within a few seconds.");
        line("");
        line("[encoding]");
        line("# What is sent to the speakers:");
        line("#   \"wav\"  lossless, the shortest delay (about 0.2 s), about 1.5 Mbit/s per room");
        line("#   \"aac\"  about 0.6 s of delay, the most forgiving on weak Wi-Fi");
        line("#   \"mp3\"  about 7 s of delay; for speakers that play nothing else");
        line(&format!("format = {}", toml_string(e.format.key())));
        line("# Bitrates in kbps. AAC takes 64 to 320, MP3 one of 96 112 128 160 192 224 256 320.");
        line(&format!("aac_bitrate = {}", e.aac_bitrate));
        line(&format!("mp3_bitrate = {}", e.mp3_bitrate));
        line("# 48000 or 44100 Hz. 44100 avoids resampling if you mostly play music.");
        line(&format!("sample_rate = {}", e.sample_rate));
        line("# A room whose network does not keep up with WAV switches to AAC, and");
        line("# back once the network would carry WAV again.");
        line(&format!("fallback = {}", e.fallback));
        line("");
        line("[latency]");
        line("# How much of a speaker's start-up buffer is skipped to cut the delay:");
        line("#   \"low\"       the room's own trim (see [rooms]), else wav 0 ms, aac 6500 ms");
        line("#   \"balanced\"  100 ms (wav) or 300 ms (aac) less, for fewer dropouts on Wi-Fi");
        line("#   \"stable\"    nothing is skipped: about 0.5 s of delay with wav, 7 s with aac");
        line(&format!("mode = {}", toml_string(mode_key(l.mode))));
        line("# One fixed trim in milliseconds for every room, instead of the mode.");
        line(&optional("trim_ms", l.trim_ms, "300"));
        line("# Audio is captured in blocks of this many milliseconds, 2 to 100.");
        line("# Smaller blocks shorten the delay a little and use more CPU.");
        line(&format!("capture_block_ms = {}", l.capture_block_ms));
        line("# The skip waits this many seconds (0 to 30) for a quiet moment before it");
        line("# cuts into the sound.");
        line(&format!("silence_wait_seconds = {}", l.silence_wait_seconds));
        line("");
        line("[network]");
        line("# The speakers fetch the stream from this TCP port. A firewall has to allow");
        line("# it from the speakers' network.");
        line(&format!("port = {}", self.network.port));
        line("# \"auto\" picks the address that reaches each speaker. Set an IPv4 address");
        line("# of this PC if the wrong network interface is chosen.");
        line(&format!("address = {}", toml_string(&self.network.address)));
        line("");
        line("[outputs]");
        line("# What a room's output is called in the sound settings.");
        line(&format!("name = {}", toml_string(&self.outputs.name)));
        line("# What the Sonos app shows as playing; {host} is this PC's name.");
        line(&format!("title = {}", toml_string(&self.outputs.title)));
        line("# A speaker is released after its output has been quiet this long.");
        line(&format!("idle_seconds = {}", self.outputs.idle_seconds));
        line("# Look for new, renamed or moved rooms this often; 0 looks only at the start.");
        line(&format!("rescan_minutes = {}", self.outputs.rescan_minutes));
        line("");
        line("[volume]");
        line("# The output's volume slider, the volume keys and mute control the speaker.");
        line(&format!("sync = {}", self.volume.sync));
        line("# The Sonos volume that 100 % on this PC stands for. Lower it to make sure");
        line("# a slip on the volume keys cannot get loud. Rooms can have their own value.");
        line(&format!("max = {}", self.volume.max));
        line("");
        line("[stream]");
        line("# Defaults for `klinke stream`.");
        line("# The room to stream to when --room is not given.");
        line(&optional("room", self.stream.room.as_deref().map(toml_string), "\"Kitchen\""));
        line("# What to capture:");
        line("#   \"virtual\"  a Klinke output that the sound is routed into (nothing plays on the PC)");
        line("#   \"default\"  the current output, which keeps playing on the PC as well");
        line("#   a device   the name of an output or an input, e.g. a line-in (see `klinke devices`)");
        line(&format!("source = {}", toml_string(&self.stream.source)));
        line("");
        line("[panel]");
        line("# The control panel in the browser, reachable from this PC only.");
        line(&format!("enabled = {}", self.panel.enabled));
        line(&format!("port = {}", self.panel.port));
        line("");
        line("[desktop]");
        line("# Show a desktop notification when a room cannot be started.");
        line(&format!("notifications = {}", self.desktop.notifications));
        line("# Show an icon in the tray, to switch rooms from. GNOME needs an extension for");
        line("# that (AppIndicator), which Ubuntu brings along.");
        line(&format!("tray = {}", self.desktop.tray));
        line("");
        line("[calibrate]");
        line("# Measure how much a room can skip, without a sound, after its first use.");
        line("# This is for wav, and for rooms without a trim of their own.");
        line(&format!("auto = {}", self.calibrate.auto));
        line("# Part of the name of the microphone `klinke calibrate --mic` listens with.");
        line(&optional("mic", self.calibrate.mic.as_deref().map(toml_string), "\"usb\""));
        line("");
        let m = &self.music_assistant;
        line("[music_assistant]");
        line("# Players of Music Assistant can be sound outputs too, about a second behind.");
        line("# Where its web page is, e.g. \"http://192.168.1.10:8095\"; empty turns this off.");
        line(&format!("address = {}", toml_string(&m.address)));
        line("# A long-lived access token, from the user profile in its settings.");
        line(&format!("token = {}", toml_string(&m.token)));
        line("# The ids of the players to offer; the control panel lists them by name.");
        line(&format!("players = [{}]", m.players.iter().map(|p| toml_string(p)).collect::<Vec<_>>().join(", ")));
        line("# What a player's output is called in the sound settings.");
        line(&format!("name = {}", toml_string(&m.name)));
        line("# The port Music Assistant takes sound on.");
        line(&format!("sendspin_port = {}", m.sendspin_port));
        line("");
        line("# Settings per room go into [rooms.\"Name\"], with the name `klinke scan` shows:");
        line("#   enabled       offer the room as a sound output (true if not given)");
        line("#   max_volume    the Sonos volume that 100 % on this PC stands for in this room");
        line("#   trim_wav_ms   the room's trim for wav, as found by `klinke calibrate`,");
        line("#                 or lowered by Klinke when the speaker stopped right after the start");
        line("#   trim_aac_ms   the same for aac");
        line("#   untrimmed_wav_ms   the room's delay with wav and nothing trimmed, as measured;");
        line("#                 only used to show the delay");
        for (name, room) in &self.rooms {
            line("");
            line(&format!("[rooms.{}]", toml_key(name)));
            line(&format!("enabled = {}", room.enabled));
            for (key, value) in [
                ("max_volume", room.max_volume.map(u64::from)),
                ("trim_wav_ms", room.trim_wav_ms),
                ("trim_aac_ms", room.trim_aac_ms),
                ("untrimmed_wav_ms", room.untrimmed_wav_ms),
            ] {
                if let Some(value) = value {
                    line(&format!("{key} = {value}"));
                }
            }
        }
        out
    }
}

fn mode_key(mode: DelayMode) -> &'static str {
    match mode {
        DelayMode::Low => "low",
        DelayMode::Balanced => "balanced",
        DelayMode::Stable => "stable",
    }
}

/// `key = value`, or the commented-out example if there is no value.
fn optional(key: &str, value: Option<impl std::fmt::Display>, example: &str) -> String {
    let mut text = String::new();
    match value {
        Some(value) => write!(text, "{key} = {value}"),
        None => write!(text, "# {key} = {example}"),
    }
    .expect("writing to a String");
    text
}

fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// A key as it is written in a table header: bare if possible, else quoted.
fn toml_key(key: &str) -> String {
    let bare = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare { key.to_string() } else { toml_string(key) }
}

/// Puts the values of `change` into `tree`, table by table.
fn merge(tree: &mut toml::Value, change: toml::Value) {
    match (tree, change) {
        (toml::Value::Table(tree), toml::Value::Table(change)) => {
            for (key, value) in change {
                match tree.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        tree.insert(key, value);
                    }
                }
            }
        }
        (tree, change) => *tree = change,
    }
}

trait GetPath {
    fn get_path(&self, path: &[String]) -> Option<&toml::Value>;
}

impl GetPath for toml::Value {
    fn get_path(&self, path: &[String]) -> Option<&toml::Value> {
        path.iter().try_fold(self, |node, segment| node.get(segment.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(d: Duration) -> u128 {
        d.as_millis()
    }

    fn sample() -> Config {
        let mut config = Config::default();
        config.encoding.format = Format::Wav;
        config.latency.trim_ms = Some(250);
        config.stream.room = Some("Küche".into());
        config.calibrate.mic = Some("auna \"usb\"".into());
        config.room_mut("Arbeitszimmer").set_trim(Format::Wav, Some(Duration::from_millis(275)));
        config.room_mut("Arbeitszimmer").trim_aac_ms = Some(6633);
        config.room_mut("Living Room").enabled = false;
        config.room_mut("Küche").max_volume = Some(60);
        config.music_assistant.address = "http://192.168.1.10:8095".into();
        config.music_assistant.token = "ey.x-y_z".into();
        config.music_assistant.players = vec!["up1".into(), "ma \"2\"".into()];
        config
    }

    #[test]
    fn the_written_file_reads_back_the_same() {
        for config in [Config::default(), sample()] {
            let text = config.to_toml();
            assert_eq!(Config::parse(&text).unwrap(), config, "{text}");
        }
        let text = sample().to_toml();
        assert!(text.contains("[rooms.\"Living Room\"]"), "{text}");
        assert!(text.contains("[rooms.Arbeitszimmer]\nenabled = true\ntrim_wav_ms = 275\ntrim_aac_ms = 6633"), "{text}");
        assert!(Config::default().to_toml().contains("\n# trim_ms = 300\n"), "unset options are shown as examples");
    }

    #[test]
    fn an_empty_or_partial_file_gets_the_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let config = Config::parse("[encoding]\nformat = \"wav\"\n[rooms.Bad]\nmax_volume = 40\n").unwrap();
        assert_eq!(config.encoding.format, Format::Wav);
        assert_eq!(config.encoding.aac_bitrate, 256);
        assert!(config.room_enabled("bad"));
        assert_eq!(config.max_volume("BAD"), 40);
        assert_eq!(config.max_volume("Küche"), 100);
    }

    #[test]
    fn mistakes_are_explained() {
        let error = |text: &str| format!("{:#}", Config::parse(text).unwrap_err());
        assert!(error("[encoding]\nfromat = \"wav\"").contains("fromat"));
        assert!(error("[encoding]\nformat = \"flac\"").contains("flac"));
        assert!(error("[encoding]\nsample_rate = 96000").contains("44100 or 48000"));
        assert!(error("[encoding]\naac_bitrate = 999").contains("between 64 and 320"));
        assert!(error("[outputs]\nname = \"Sonos\"").contains("{room}"));
        assert!(error("[network]\naddress = \"eth0\"").contains("IPv4"));
        assert!(error("[panel]\nport = 8000").contains("differ"));
        assert!(error("[volume]\nmax = 0").contains("between 1 and 100"));
    }

    #[test]
    fn music_assistant_needs_an_address_and_a_token() {
        let server = |address: &str, token: &str| {
            MusicAssistant { address: address.into(), token: token.into(), ..Default::default() }.server()
        };
        let expected = Some(("http://10.0.0.5:8095".to_string(), "10.0.0.5:8927".to_string()));
        for address in ["http://10.0.0.5:8095", "http://10.0.0.5:8095/", "10.0.0.5", " 10.0.0.5:8095 "] {
            assert_eq!(server(address, "t"), expected, "{address}");
        }
        assert_eq!(server("", "t"), None);
        assert_eq!(server("10.0.0.5", ""), None);
        let error = |line: &str| format!("{:#}", Config::parse(&format!("[music_assistant]\n{line}")).unwrap_err());
        assert!(error("address = \"https://ma.example\"").contains("https"));
        assert!(error("address = \"http://ma/path\"").contains("look like"));
        assert!(error("address = \"ma:0\"").contains("look like"));
        assert!(error("name = \"MA\"").contains("{room}"));
        assert!(error("token = \"a b\"").contains("token"));
    }

    #[test]
    fn a_file_with_a_token_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("klinke-token-{}", std::process::id()));
        let path = dir.join("config.toml");
        Config::default().save_to(&path).unwrap();
        sample().save_to(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Config::load_from(&path).config, sample());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trims_follow_flag_mode_fixed_room_and_default() {
        let mut config = Config::default();
        config.room_mut("Bad").trim_wav_ms = Some(250);
        let flag = Some(Duration::from_millis(100));

        assert_eq!(config.trim(flag, Some("Bad"), Format::Wav), (Duration::from_millis(100), TrimSource::Flag));
        assert_eq!(config.trim(None, Some("bad"), Format::Wav), (Duration::from_millis(250), TrimSource::Room));
        assert_eq!(config.trim(None, Some("Küche"), Format::Wav), (Duration::ZERO, TrimSource::Default));
        assert_eq!(ms(config.trim(None, None, Format::Aac).0), 6500);
        assert_eq!(config.trim(flag, None, Format::Mp3), (Duration::ZERO, TrimSource::Unsupported));

        config.latency.mode = DelayMode::Balanced;
        assert_eq!(ms(config.trim(None, Some("Bad"), Format::Wav).0), 150);
        assert_eq!(ms(config.trim(None, Some("Bad"), Format::Aac).0), 6200);
        assert_eq!(ms(config.trim(flag, Some("Bad"), Format::Wav).0), 100, "--trim is taken as given");

        config.latency.trim_ms = Some(200);
        assert_eq!(config.trim(None, Some("Bad"), Format::Wav), (Duration::from_millis(200), TrimSource::Fixed));

        config.latency.mode = DelayMode::Stable;
        assert_eq!(config.trim(None, Some("Bad"), Format::Wav), (Duration::ZERO, TrimSource::Off));
    }

    #[test]
    fn options_can_be_set_from_text() {
        let mut config = Config::default();
        config.set("encoding.format", "wav").unwrap();
        config.set("encoding.sample_rate", "44100").unwrap();
        config.set("latency.mode", "\"balanced\"").unwrap();
        config.set("volume.sync", "false").unwrap();
        config.set("stream.room", "Living Room").unwrap();
        config.set("stream.source", "default").unwrap();
        assert_eq!(config.encoding.format, Format::Wav);
        assert_eq!(config.encoding.sample_rate, 44_100);
        assert_eq!(config.latency.mode, DelayMode::Balanced);
        assert!(!config.volume.sync);
        assert_eq!(config.stream.room.as_deref(), Some("Living Room"));
        assert_eq!(Source::parse(&config.stream.source), Source::DefaultOutput);

        // Rooms are found whatever their case, and may need quotes.
        config.set("rooms.Küche.max_volume", "60").unwrap();
        config.set("rooms.küche.enabled", "false").unwrap();
        config.set("rooms.\"Living Room\".trim_wav_ms", "250").unwrap();
        config.set("rooms.Living Room.trim_aac_ms", "6000").unwrap();
        assert_eq!(config.rooms.len(), 2);
        assert_eq!(config.max_volume("Küche"), 60);
        assert!(!config.room_enabled("Küche"));
        assert_eq!(config.room("living room").unwrap().trim_wav_ms, Some(250));
        assert_eq!(config.room("living room").unwrap().trim_aac_ms, Some(6000));

        // A room called "123" or "true" still works as a string.
        config.set("stream.room", "123").unwrap();
        assert_eq!(config.stream.room.as_deref(), Some("123"));
    }

    #[test]
    fn bad_values_are_refused_and_change_nothing() {
        let mut config = Config::default();
        let before = config.clone();
        for (key, value) in [
            ("encoding.format", "flac"),
            ("encoding.sample_rate", "96000"),
            ("encoding.fromat", "wav"),
            ("volume.max", "250"),
            ("network.port", "0"),
            ("nonsense", "1"),
            ("rooms..x", "1"),
        ] {
            assert!(config.set(key, value).is_err(), "{key} = {value}");
        }
        assert_eq!(config, before);

        // The reason names what was wrong with the value as it was written.
        let reason = |key: &str, value: &str| format!("{:#}", Config::default().set(key, value).unwrap_err());
        assert!(reason("encoding.format", "flac").contains("expected one of `aac`, `mp3`, `wav`"), "{}", reason("encoding.format", "flac"));
        assert!(reason("network.port", "99999999").contains("99999999"), "{}", reason("network.port", "99999999"));
        assert!(reason("volume.sync", "maybe").contains("boolean"), "{}", reason("volume.sync", "maybe"));
        assert!(reason("volume.max", "250").contains("volume.max"), "{}", reason("volume.max", "250"));
    }

    #[test]
    fn options_can_be_read_and_reset() {
        let mut config = sample();
        assert_eq!(config.get("encoding.format").unwrap(), "\"wav\"");
        assert_eq!(config.get("latency.trim_ms").unwrap(), "250");
        assert_eq!(config.get("rooms.küche.max_volume").unwrap(), "60");
        assert!(config.get("rooms.Arbeitszimmer").unwrap().contains("trim_wav_ms = 275"));
        assert!(config.get("encoding.nothing").is_err());

        config.unset("latency.trim_ms").unwrap();
        assert_eq!(config.latency.trim_ms, None);
        assert_eq!(config.get("latency.trim_ms").unwrap(), "(not set)");
        config.unset("latency.trim_ms").unwrap();
        config.set("encoding.format", "aac").unwrap();
        config.unset("encoding.format").unwrap();
        assert_eq!(config.encoding.format, Format::Wav);
        config.unset("rooms.Küche").unwrap();
        assert!(config.room("Küche").is_none());
        assert!(config.unset("encoding.nothing").is_err());

        let keys: Vec<String> = Config::default().entries().into_iter().map(|(k, _)| k).collect();
        assert!(keys.contains(&"encoding.format".to_string()));
        assert!(keys.contains(&"panel.port".to_string()));
    }

    #[test]
    fn the_command_line_can_override_the_encoding() {
        let mut config = Config::default();
        config.override_encoding(Some(Format::Mp3), Some(192), Some(44_100)).unwrap();
        assert_eq!(config.encoding(), Encoding { format: Format::Mp3, bitrate: Some(192), sample_rate: 44_100 });
        config.override_encoding(None, None, None).unwrap();
        assert_eq!(config.encoding.mp3_bitrate, 192, "nothing given changes nothing");
        assert!(config.override_encoding(Some(Format::Wav), Some(192), None).is_err());
        assert!(config.clone().override_encoding(Some(Format::Aac), Some(999), None).is_err());
        config.override_encoding(Some(Format::Wav), None, None).unwrap();
        assert_eq!(config.encoding().bitrate, None);
    }

    #[test]
    fn settings_are_saved_and_a_broken_file_is_kept() {
        let dir = std::env::temp_dir().join(format!("klinke-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        let missing = Config::load_from(&path);
        assert!(!missing.exists && missing.error.is_none());
        assert_eq!(missing.config, Config::default());

        let config = sample();
        config.save_to(&path).unwrap();
        let again = Config::load_from(&path);
        assert!(again.exists);
        assert_eq!(again.config, config);

        // A file that does not parse is reported, not used, and kept when saving.
        std::fs::write(&path, "[encoding]\nformat = 7\n").unwrap();
        let broken = Config::load_from(&path);
        assert!(broken.error.as_deref().is_some_and(|e| e.contains("config.toml")), "{:?}", broken.error);
        assert_eq!(broken.config, Config::default());
        Config::default().save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("config.toml.broken")).unwrap(), "[encoding]\nformat = 7\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
