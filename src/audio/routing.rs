//! Virtual outputs and stream routing through `pactl`, which works on
//! PulseAudio and on PipeWire through pipewire-pulse.
//!
//! The Windows app mutes the speakers and captures the loopback. Here Klinke
//! adds null sinks instead. A null sink's monitor source is what gets encoded,
//! nothing reaches the local speakers, and capturing one application just
//! means moving that application's streams.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};

use crate::format::CHANNELS;

/// The output `klinke stream` creates.
pub const SINK_NAME: &str = "klinke";
/// Prefix of the per-room outputs `klinke speakers` creates.
pub const ROOM_SINK_PREFIX: &str = "klinke-";

/// A playback stream (a PulseAudio "sink input").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioStream {
    pub index: u32,
    pub sink: u32,
    pub app_name: String,
    pub binary: String,
    /// Flatpak/portal application id, e.g. `tv.plex.PlexDesktop`.
    pub app_id: String,
    pub media_name: String,
    /// Paused streams are corked.
    pub corked: bool,
}

impl AudioStream {
    pub fn label(&self) -> String {
        [&self.app_name, &self.binary, &self.app_id]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("stream #{}", self.index))
    }

    /// Case-insensitive substring match on the names a person would type.
    /// PIDs are not used: inside a Flatpak sandbox the reported PID is the
    /// sandbox's own, not the host's.
    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        !query.is_empty()
            && [&self.app_name, &self.binary, &self.app_id]
                .into_iter()
                .any(|field| field.to_lowercase().contains(&query))
    }
}

/// An output device (a PulseAudio "sink").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkInfo {
    pub index: u32,
    pub name: String,
    /// The name the desktop shows.
    pub description: String,
    /// Volume in percent as the desktop shows it (100 = 0 dB), averaged over channels.
    pub volume: u32,
    pub muted: bool,
}

fn pactl(args: &[&str]) -> Result<String> {
    let output = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        // Not in the terminal's process group, so that a second Ctrl+C
        // cannot interrupt the clean-up.
        .process_group(0)
        .output()
        .context("could not run pactl; install pulseaudio-utils (it works with PipeWire too)")?;
    if !output.status.success() {
        bail!(
            "pactl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn json_array(text: &str) -> Result<Vec<serde_json::Value>> {
    match serde_json::from_str(text).context("pactl returned invalid JSON")? {
        serde_json::Value::Array(items) => Ok(items),
        _ => bail!("expected a JSON array from pactl"),
    }
}

fn json_u32(item: &serde_json::Value, key: &str) -> Option<u32> {
    u32::try_from(item.get(key)?.as_u64()?).ok()
}

pub fn parse_sink_inputs(json: &str) -> Result<Vec<AudioStream>> {
    Ok(json_array(json)?
        .iter()
        .filter_map(|item| {
            let props = item.get("properties");
            let prop = |key: &str| {
                props
                    .and_then(|p| p.get(key))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            let mut app_id = prop("pipewire.access.portal.app_id");
            if app_id.is_empty() {
                app_id = prop("application.id");
            }
            Some(AudioStream {
                index: json_u32(item, "index")?,
                sink: json_u32(item, "sink")?,
                app_name: prop("application.name"),
                binary: prop("application.process.binary"),
                app_id,
                media_name: prop("media.name"),
                corked: item.get("corked").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect())
}

pub fn parse_sinks(json: &str) -> Result<Vec<SinkInfo>> {
    Ok(json_array(json)?
        .iter()
        .filter_map(|item| {
            let levels: Vec<u64> = item
                .get("volume")
                .and_then(|v| v.as_object())
                .map(|channels| channels.values().filter_map(|c| c.get("value")?.as_u64()).collect())
                .unwrap_or_default();
            let average = if levels.is_empty() { 0 } else { levels.iter().sum::<u64>() / levels.len() as u64 };
            let name = item.get("name")?.as_str()?.to_string();
            Some(SinkInfo {
                index: json_u32(item, "index")?,
                description: item.get("description").and_then(|d| d.as_str()).unwrap_or(&name).to_string(),
                name,
                // 65536 is 100 %.
                volume: ((average * 100 + 32768) / 65536) as u32,
                muted: item.get("mute").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect())
}

/// Module ids of Klinke null sinks in `pactl list modules short` output.
pub fn leftover_modules(text: &str) -> Vec<u32> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let id = fields.next()?.trim().parse().ok()?;
            let module = fields.next()?.trim();
            let args = fields.next().unwrap_or_default();
            let ours = args.split_whitespace().filter_map(|a| a.strip_prefix("sink_name=")).any(is_ours);
            (module == "module-null-sink" && ours).then_some(id)
        })
        .collect()
}

pub fn list_streams() -> Result<Vec<AudioStream>> {
    parse_sink_inputs(&pactl(&["-f", "json", "list", "sink-inputs"]).context("pactl 16 or newer is required")?)
}

pub fn list_sinks() -> Result<Vec<SinkInfo>> {
    parse_sinks(&pactl(&["-f", "json", "list", "sinks"]).context("pactl 16 or newer is required")?)
}

pub fn default_sink() -> Result<String> {
    let name = pactl(&["get-default-sink"])?.trim().to_string();
    if name.is_empty() {
        bail!("there is no default audio output");
    }
    Ok(name)
}

/// A recording device such as a microphone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Microphone {
    pub name: String,
    pub description: String,
}

/// Recording devices, without the monitors of outputs.
pub fn parse_microphones(json: &str) -> Result<Vec<Microphone>> {
    Ok(json_array(json)?
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let description = item.get("description").and_then(|d| d.as_str()).unwrap_or(&name).to_string();
            (!name.ends_with(".monitor")).then_some(Microphone { name, description })
        })
        .collect())
}

pub fn list_microphones() -> Result<Vec<Microphone>> {
    parse_microphones(&pactl(&["-f", "json", "list", "sources"]).context("pactl 16 or newer is required")?)
}

pub fn default_source() -> Result<String> {
    Ok(pactl(&["get-default-source"])?.trim().to_string())
}

pub fn set_default_sink(name: &str) -> Result<()> {
    pactl(&["set-default-sink", name]).map(|_| ())
}

/// The output the user has chosen as the default. That is not always the one
/// in effect: a chosen HDMI output that is switched off makes way for another
/// until it is back. PipeWire keeps the choice as metadata, and
/// `set-default-sink` overwrites it. So before Klinke makes one of its
/// outputs the default, it notes the choice, and puts that back afterwards
/// rather than whatever happened to be in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChosenDefault {
    /// Not PipeWire, or its tools are missing: only the output in effect is known.
    Unknown,
    /// Nothing chosen; the sound server picks.
    Automatic,
    Sink(String),
}

const CHOSEN_DEFAULT_KEY: &str = "default.configured.audio.sink";

fn pw_metadata(args: &[&str]) -> Option<String> {
    let output = Command::new("pw-metadata")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the choice from `pw-metadata 0 default.configured.audio.sink`:
/// `update: id:0 key:'…' value:'{ "name": "alsa_output…" }' type:'Spa:String:JSON'`
pub fn parse_chosen_default(output: &str) -> ChosenDefault {
    let value = output
        .lines()
        .filter(|line| line.contains(CHOSEN_DEFAULT_KEY))
        .find_map(|line| line.split_once("value:'")?.1.rsplit_once("' type:").map(|(value, _)| value));
    let name = value
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .and_then(|json| json.get("name")?.as_str().map(str::to_string));
    match name {
        // A choice of one of our own outputs is what is being undone.
        Some(name) if !is_ours(&name) => ChosenDefault::Sink(name),
        _ => ChosenDefault::Automatic,
    }
}

pub fn chosen_default_sink() -> ChosenDefault {
    match pw_metadata(&["0", CHOSEN_DEFAULT_KEY]) {
        Some(output) => parse_chosen_default(&output),
        None => ChosenDefault::Unknown,
    }
}

/// Puts the default output back: to the user's own choice if it is known,
/// else to `in_effect`, the output that was the default before.
pub fn restore_default_sink(chosen: &ChosenDefault, in_effect: Option<&str>) -> Result<()> {
    let restored = match chosen {
        ChosenDefault::Sink(name) => {
            let value = serde_json::json!({ "name": name }).to_string();
            pw_metadata(&["0", CHOSEN_DEFAULT_KEY, &value, "Spa:String:JSON"]).is_some()
        }
        ChosenDefault::Automatic => pw_metadata(&["-d", "0", CHOSEN_DEFAULT_KEY]).is_some(),
        ChosenDefault::Unknown => false,
    };
    match (restored, in_effect) {
        (true, _) => Ok(()),
        (false, Some(sink)) => set_default_sink(sink),
        (false, None) => bail!("the output that was the default before is not known"),
    }
}

/// Name and version of the sound server, e.g. "PulseAudio (on PipeWire 1.6.8)".
pub fn server_name() -> Result<String> {
    let info = pactl(&["info"])?;
    info.lines()
        .find_map(|l| l.strip_prefix("Server Name:"))
        .map(|name| name.trim().to_string())
        .context("pactl info did not name the sound server")
}

/// Whether the sound server answers.
pub fn server_alive() -> bool {
    pactl(&["info"]).is_ok()
}

/// "17.0" from `pactl --version`.
pub fn pactl_version() -> Result<String> {
    let output = Command::new("pactl").arg("--version").env("LC_ALL", "C").output().context("pactl is not installed")?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("pactl "))
        .map(|v| v.trim().to_string())
        .context("pactl --version printed no version")
}

/// Something `klinke stream` can capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub description: String,
    /// An input such as a microphone or line-in; otherwise an output.
    pub input: bool,
}

impl Device {
    /// What ffmpeg records: the input itself, or the output's monitor.
    pub fn source(&self) -> String {
        if self.input { self.name.clone() } else { format!("{}.monitor", self.name) }
    }
}

/// Outputs and inputs, without Klinke's own outputs.
pub fn list_devices() -> Result<Vec<Device>> {
    let outputs = list_sinks()?.into_iter().filter(|s| !is_ours(&s.name)).map(|s| Device {
        name: s.name,
        description: s.description,
        input: false,
    });
    let inputs = list_microphones()?.into_iter().map(|m| Device {
        name: m.name,
        description: m.description,
        input: true,
    });
    Ok(outputs.chain(inputs).collect())
}

/// Finds a device by its exact name, or by a part of its name or description
/// if that matches only one.
pub fn find_device<'a>(devices: &'a [Device], query: &str) -> Result<&'a Device> {
    if let Some(exact) = devices.iter().find(|d| d.name == query) {
        return Ok(exact);
    }
    let wanted = query.trim().to_lowercase();
    let found: Vec<&Device> = devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&wanted) || d.description.to_lowercase().contains(&wanted))
        .collect();
    let list = |devices: &[&Device]| devices.iter().map(|d| d.description.as_str()).collect::<Vec<_>>().join(", ");
    match found.as_slice() {
        [one] => Ok(one),
        [] => bail!("no audio device matches \"{query}\"; see `klinke devices`"),
        several => bail!("\"{query}\" matches several devices: {}", list(several)),
    }
}

/// Whether a sink is one of Klinke's own outputs.
pub fn is_ours(sink_name: &str) -> bool {
    sink_name == SINK_NAME || (sink_name.starts_with(ROOM_SINK_PREFIX) && sink_name.len() > ROOM_SINK_PREFIX.len())
}

/// Plays interleaved 16-bit stereo into an output and waits until it has
/// finished. Uses `paplay`, which comes with `pactl`, or else `pw-play`.
pub fn play(sink: &str, sample_rate: u32, samples: &[i16]) -> Result<()> {
    let rate = sample_rate.to_string();
    let players: [(&str, Vec<String>); 2] = [
        (
            "paplay",
            vec![
                "--raw".into(),
                format!("--rate={rate}"),
                "--format=s16le".into(),
                format!("--channels={CHANNELS}"),
                format!("--device={sink}"),
                "--client-name=Klinke".into(),
                "--stream-name=Test sound".into(),
            ],
        ),
        (
            "pw-play",
            ["--raw", "--target", sink, "--format", "s16", "--channels", "2", "--rate", &rate, "-"].map(String::from).to_vec(),
        ),
    ];
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut last_error = anyhow!("no player found");
    for (program, args) in players {
        let spawned = Command::new(program)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                last_error = anyhow!("neither paplay nor pw-play is installed");
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("could not run {program}")),
        };
        let written = child.stdin.take().context("the player has no stdin")?.write_all(&bytes);
        let status = child.wait()?;
        if written.is_ok() && status.success() {
            return Ok(());
        }
        last_error = anyhow!("{program} could not play into {sink}");
    }
    Err(last_error)
}

pub fn set_sink_volume(name: &str, percent: u32) -> Result<()> {
    pactl(&["set-sink-volume", name, &format!("{percent}%")]).map(|_| ())
}

pub fn set_sink_mute(name: &str, muted: bool) -> Result<()> {
    pactl(&["set-sink-mute", name, if muted { "1" } else { "0" }]).map(|_| ())
}

fn sink_index(name: &str) -> Result<Option<u32>> {
    Ok(list_sinks()?.into_iter().find(|s| s.name == name).map(|s| s.index))
}

/// Unloads Klinke outputs that a crashed or killed run left behind.
pub fn remove_leftovers() -> Result<usize> {
    // A debug build can run next to a real Klinke for testing (see
    // AGENTS.md). Its outputs are not leftovers.
    #[cfg(debug_assertions)]
    if std::env::var_os("KLINKE_KEEP_LEFTOVERS").is_some() {
        return Ok(0);
    }
    let ids = leftover_modules(&pactl(&["list", "modules", "short"])?);
    for id in &ids {
        pactl(&["unload-module", &id.to_string()])?;
    }
    Ok(ids.len())
}

/// A null sink owned by Klinke. Dropping it removes it again.
pub struct OutputSink {
    pub name: String,
    pub index: u32,
    /// The module to unload; `None` once the sound server that had it is gone.
    module: Option<u32>,
}

impl OutputSink {
    pub fn create(name: &str, description: &str, sample_rate: u32) -> Result<Self> {
        // Quotes would end the property string early, so they are dropped.
        let description: String = description.chars().filter(|c| !matches!(c, '"' | '\'' | '\\')).collect();
        // monitor.channel-volumes=false keeps the sink's own volume out of
        // what gets recorded (pipewire-pulse applies it by default). The
        // volume is passed on to the speaker instead, so it is not applied twice.
        let properties = format!("sink_properties='device.description=\"{description}\" monitor.channel-volumes=false'");
        let output = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            &properties,
            &format!("rate={sample_rate}"),
            &format!("channels={CHANNELS}"),
        ])?;
        let module: u32 = output
            .trim()
            .parse()
            .with_context(|| format!("unexpected load-module output {output:?}"))?;
        let mut sink = OutputSink {
            name: name.to_string(),
            index: u32::MAX,
            module: Some(module),
        };
        // From here on, Drop cleans up even if the sink never shows up.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(index) = sink_index(name)? {
                sink.index = index;
                return Ok(sink);
            }
            if Instant::now() > deadline {
                bail!("the output {description} did not appear");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl OutputSink {
    /// The sound server was restarted and took the output with it. The module
    /// number is meaningless in the new server, where it may belong to
    /// something else, so it must not be unloaded.
    pub fn forget(&mut self) {
        self.module = None;
    }
}

impl Drop for OutputSink {
    fn drop(&mut self) {
        let Some(module) = self.module else { return };
        match pactl(&["unload-module", &module.to_string()]) {
            Ok(_) => debug!("Removed the output {}", self.name),
            Err(e) => warn!("Could not remove the output {}; run `klinke restore`: {e:#}", self.name),
        }
    }
}

/// The Klinke output for `klinke stream`, plus the routing into it.
/// Dropping it puts every stream and the default output back where they were.
pub struct VirtualSink {
    sink: OutputSink,
    previous_default: Option<String>,
    /// What the user had chosen as the default before we took it over.
    previous_choice: ChosenDefault,
    /// Streams we moved explicitly, with the output they came from.
    moved: HashMap<u32, u32>,
    seen: HashSet<u32>,
}

impl VirtualSink {
    pub fn create(sample_rate: u32) -> Result<Self> {
        let sink = OutputSink::create(SINK_NAME, "Klinke", sample_rate)?;
        info!("Created the virtual output \"Klinke\"");
        Ok(VirtualSink {
            sink,
            previous_default: None,
            previous_choice: ChosenDefault::Unknown,
            moved: HashMap::new(),
            seen: HashSet::new(),
        })
    }

    pub fn name(&self) -> &str {
        &self.sink.name
    }

    /// Makes Klinke the default output so everything plays through it.
    pub fn route_everything(&mut self) -> Result<()> {
        let previous = default_sink()?;
        if previous != SINK_NAME {
            self.previous_default = Some(previous.clone());
            self.previous_choice = chosen_default_sink();
        }
        pactl(&["set-default-sink", SINK_NAME])?;
        info!("Default output switched from {previous} to Klinke");
        // Streams that follow the default move by themselves. Give the session
        // manager a moment, then move the ones pinned to a specific output.
        thread::sleep(Duration::from_millis(300));
        self.capture_new_streams(|_| true)?;
        Ok(())
    }

    /// Moves streams we have not looked at before onto Klinke if `wanted`
    /// says so. Each stream is considered once, so if someone moves a stream
    /// back to the local speakers on purpose it stays there.
    pub fn capture_new_streams(&mut self, wanted: impl Fn(&AudioStream) -> bool) -> Result<Vec<AudioStream>> {
        let mut moved = Vec::new();
        for stream in list_streams()? {
            if !self.seen.insert(stream.index) {
                continue;
            }
            if stream.sink == self.sink.index || !wanted(&stream) {
                continue;
            }
            match pactl(&["move-sink-input", &stream.index.to_string(), SINK_NAME]) {
                Ok(_) => {
                    info!("Capturing {}", stream.label());
                    self.moved.insert(stream.index, stream.sink);
                    moved.push(stream);
                }
                Err(e) => warn!("Could not capture {}: {e:#}", stream.label()),
            }
        }
        Ok(moved)
    }
}

impl Drop for VirtualSink {
    fn drop(&mut self) {
        // Default first, so streams that follow it leave the virtual output on
        // their own. The output itself is removed when `sink` drops after this.
        if let Some(previous) = self.previous_default.take() {
            let still_ours = default_sink().map(|d| d == SINK_NAME).unwrap_or(true);
            let exists = sink_index(&previous).ok().flatten().is_some();
            if still_ours {
                match restore_default_sink(&self.previous_choice, exists.then_some(previous.as_str())) {
                    Ok(()) => info!("Default output restored to {previous}"),
                    Err(e) => warn!("Could not restore the default output: {e:#}"),
                }
            }
        }
        if !self.moved.is_empty() {
            match list_streams() {
                Ok(streams) => {
                    for stream in streams.iter().filter(|s| s.sink == self.sink.index) {
                        if let Some(original) = self.moved.get(&stream.index) {
                            // If the original output has gone, removing ours
                            // sends the stream to the default output.
                            if let Err(e) = pactl(&["move-sink-input", &stream.index.to_string(), &original.to_string()]) {
                                debug!("Could not move {} back: {e:#}", stream.label());
                            }
                        }
                    }
                }
                Err(e) => warn!("Could not list streams to move them back: {e:#}"),
            }
        }
        info!("Removing the virtual output");
    }
}

/// Runs `pactl subscribe` and reports when an output or a playback stream
/// changes, so nobody has to poll.
pub struct Watch {
    child: Child,
}

impl Watch {
    /// `on_event` is called for every change; `on_end` once, when pactl has
    /// gone, which happens when the sound server stops.
    pub fn start(on_event: impl Fn() + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Result<Self> {
        let mut child = Command::new("pactl")
            .arg("subscribe")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Its own process group, so that Ctrl+C in the terminal does not
            // end it before Klinke has cleaned up.
            .process_group(0)
            .spawn()
            .context("could not run pactl subscribe")?;
        let stdout = child.stdout.take().context("pactl subscribe has no stdout")?;
        thread::Builder::new()
            .name("pactl-events".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    // "Event 'change' on sink #69", "Event 'new' on sink-input #12"
                    if line.contains(" on sink") || line.contains(" on server") {
                        on_event();
                    }
                }
                on_end();
            })
            .context("could not start the event reader")?;
        Ok(Watch { child })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wakes its receiver whenever an output or a playback stream changes. The
/// receiver is disconnected when the sound server stops.
pub struct Events {
    _watch: Watch,
    pub receiver: Receiver<()>,
}

impl Events {
    pub fn subscribe() -> Result<Self> {
        // One pending wake-up is enough; bursts of events collapse into it.
        let (sender, receiver) = sync_channel(1);
        let watch = Watch::start(
            move || {
                let _ = sender.try_send(());
            },
            || {},
        )?;
        Ok(Events { _watch: watch, receiver })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINK_INPUTS: &str = r#"[
      {"index": 361808, "driver": "PipeWire", "sink": 73, "corked": false,
       "properties": {"pipewire.access.portal.app_id": "tv.plex.PlexDesktop",
                      "application.name": "Plex", "application.process.id": "5",
                      "application.process.binary": "plex-bin", "media.name": "Plex"}},
      {"index": 12, "sink": 69, "corked": true,
       "properties": {"application.name": "Firefox", "application.process.binary": "firefox",
                      "media.name": "AudioStream"}},
      {"index": 13, "sink": 69, "properties": {}}
    ]"#;

    #[test]
    fn parses_pactl_json() {
        let streams = parse_sink_inputs(SINK_INPUTS).unwrap();
        assert_eq!(streams.len(), 3);
        assert_eq!(streams[0].index, 361808);
        assert_eq!(streams[0].sink, 73);
        assert_eq!(streams[0].app_id, "tv.plex.PlexDesktop");
        assert!(!streams[0].corked);
        assert!(streams[1].corked);
        assert_eq!(streams[1].binary, "firefox");
        assert_eq!(streams[2].label(), "stream #13");
    }

    #[test]
    fn matches_by_name_binary_or_app_id() {
        let streams = parse_sink_inputs(SINK_INPUTS).unwrap();
        assert!(streams[0].matches("plex"));
        assert!(streams[0].matches("PlexDesktop"));
        assert!(streams[1].matches("FIREFOX"));
        assert!(!streams[1].matches("chrome"));
        assert!(!streams[1].matches("  "), "an empty pattern matches nothing");
        assert!(!streams[1].matches("AudioStream"), "media titles are not app names");
    }

    #[test]
    fn parses_sinks_with_volume_and_mute() {
        let json = r#"[
          {"index": 69, "name": "alsa_output.pci.Speaker__sink", "mute": false,
           "volume": {"front-left": {"value": 65536, "value_percent": "100%"},
                      "front-right": {"value": 65536, "value_percent": "100%"}}},
          {"index": 400, "name": "klinke-kueche", "description": "Küche (Sonos)", "mute": true,
           "volume": {"front-left": {"value": 22938}, "front-right": {"value": 22938}}}
        ]"#;
        let sinks = parse_sinks(json).unwrap();
        assert_eq!(sinks[0].volume, 100);
        assert!(!sinks[0].muted);
        assert_eq!(sinks[1].name, "klinke-kueche");
        assert_eq!(sinks[1].description, "Küche (Sonos)");
        assert_eq!(sinks[0].description, sinks[0].name, "the name stands in for a missing description");
        assert_eq!(sinks[1].volume, 35);
        assert!(sinks[1].muted);
    }

    #[test]
    fn reads_the_users_choice_of_default_output() {
        let chosen = "Found \"default\" metadata 42\n\
                      update: id:0 key:'default.configured.audio.sink' value:'{ \"name\": \"alsa_output.pci.HDMI3__sink\" }' type:'Spa:String:JSON'\n";
        assert_eq!(parse_chosen_default(chosen), ChosenDefault::Sink("alsa_output.pci.HDMI3__sink".into()));
        assert_eq!(parse_chosen_default("Found \"default\" metadata 42\n"), ChosenDefault::Automatic);
        let ours = "update: id:0 key:'default.configured.audio.sink' value:'{\"name\":\"klinke-kueche\"}' type:'Spa:String:JSON'\n";
        assert_eq!(parse_chosen_default(ours), ChosenDefault::Automatic, "our own output is not a choice to go back to");
        let other = "update: id:0 key:'default.audio.sink' value:'{\"name\":\"x\"}' type:'Spa:String:JSON'\n";
        assert_eq!(parse_chosen_default(other), ChosenDefault::Automatic);
    }

    #[test]
    fn devices_are_found_by_name_or_part_of_the_description() {
        let device = |name: &str, description: &str, input: bool| Device {
            name: name.into(),
            description: description.into(),
            input,
        };
        let devices = [
            device("alsa_output.usb-DAC", "DAC-X6 Analog Stereo", false),
            device("alsa_output.pci-hdmi", "Built-in HDMI", false),
            device("alsa_input.usb-Line", "USB Line In", true),
        ];
        assert_eq!(find_device(&devices, "alsa_output.pci-hdmi").unwrap().source(), "alsa_output.pci-hdmi.monitor");
        assert_eq!(find_device(&devices, "line in").unwrap().source(), "alsa_input.usb-Line", "inputs are recorded directly");
        assert_eq!(find_device(&devices, "dac").unwrap().name, "alsa_output.usb-DAC");
        assert!(find_device(&devices, "usb").unwrap_err().to_string().contains("several"));
        assert!(find_device(&devices, "bluetooth").unwrap_err().to_string().contains("klinke devices"));
        assert!(is_ours("klinke") && is_ours("klinke-bad") && !is_ours("klinke-") && !is_ours("klinke_x"));
    }

    #[test]
    fn finds_only_our_leftover_modules() {
        let text = "536870916\tmodule-null-sink\tsink_name=klinke sink_properties='device.description=\"Klinke\"' rate=48000 channels=2\n\
                    536870917\tmodule-null-sink\tsink_name=klinke_probe\n\
                    536870918\tmodule-loopback\tsink_name=klinke\n\
                    536870919\tmodule-null-sink\tsink_name=klinke-kueche sink_properties='device.description=\"Küche (Sonos)\"'\n\
                    536870920\tmodule-null-sink\tsink_name=klinke-\n\
                    7\tmodule-always-sink\t\n";
        assert_eq!(leftover_modules(text), vec![536870916, 536870919]);
    }
}
