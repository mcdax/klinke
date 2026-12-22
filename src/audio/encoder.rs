//! Capture and encoding run in an ffmpeg child process that records an
//! output's monitor through the PulseAudio interface (PipeWire provides it
//! too) and writes the encoded stream to stdout.
//!
//! Recording natively with `pw-record` instead measured the same delay within
//! ±10 ms, so the PulseAudio path stays: it also works without PipeWire.

use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use log::{debug, warn};

use super::framing::Framer;
use super::trim::is_quiet;
use crate::format::{CHANNELS, Encoding, PCM_FRAME_BYTES};
use crate::server::Broadcast;

/// Bytes of 16-bit stereo in one capture block. Small blocks cut the delay
/// before audio reaches the encoder and make delivery smoother, which leaves
/// more room for trimming the Sonos buffer (20 ms blocks measured about 15 ms
/// slower end to end than the default 5 ms ones).
fn fragment_bytes(sample_rate: u32, block: Duration) -> usize {
    let frames = (u128::from(sample_rate) * block.as_micros() / 1_000_000).max(1) as usize;
    frames * PCM_FRAME_BYTES
}

/// The recording must stay on the output it was started for. PipeWire treats
/// a recording of the default output's monitor as following the default:
/// when the user picks another output, WirePlumber moves it to that one's
/// monitor, and the room went on playing whatever the PC played, until the
/// room was released for want of streams. `node.dont-move` keeps it put;
/// libpulse hands `PULSE_PROP` to the stream. Properties the user set are kept.
fn pinned(user: Option<&str>) -> String {
    match user.map(str::trim).filter(|p| !p.is_empty()) {
        Some(props) => format!("{props} node.dont-move=true"),
        None => "node.dont-move=true".to_string(),
    }
}

pub struct Encoder {
    child: Child,
    reader: Option<JoinHandle<()>>,
}

impl Encoder {
    /// Records what plays on the output `sink` and encodes it.
    pub fn start(sink: &str, encoding: Encoding, block: Duration, broadcast: Arc<Broadcast>) -> Result<Self> {
        Self::start_source(&format!("{sink}.monitor"), encoding, block, broadcast)
    }

    /// Records a source (an output's monitor, or an input such as a line-in)
    /// and encodes it.
    pub fn start_source(source: &str, encoding: Encoding, block: Duration, broadcast: Arc<Broadcast>) -> Result<Self> {
        let args = ffmpeg_args(source, encoding, block);
        debug!("ffmpeg {}", args.join(" "));
        let mut child = Command::new("ffmpeg")
            .args(&args)
            .env("PULSE_PROP", pinned(std::env::var("PULSE_PROP").ok().as_deref()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            // Its own process group: Ctrl+C in the terminal goes to Klinke
            // alone, which then stops ffmpeg in an orderly way.
            .process_group(0)
            .spawn()
            .context("could not start ffmpeg; is it installed?")?;
        let stdout = child.stdout.take().context("ffmpeg has no stdout")?;
        let reader = thread::Builder::new()
            .name("encoder".into())
            .spawn(move || pump(stdout, encoding, &broadcast))
            .context("could not start the encoder reader")?;
        debug!("Encoding {} from {source}", encoding.describe());
        Ok(Encoder {
            child,
            reader: Some(reader),
        })
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn ffmpeg_args(source: &str, encoding: Encoding, block: Duration) -> Vec<String> {
    let fragment = fragment_bytes(encoding.sample_rate, block).to_string();
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "pulse",
        "-name",
        "Klinke",
        "-stream_name",
        "Sonos stream",
    ]
    .map(String::from)
    .to_vec();
    args.extend([
        "-sample_rate".into(),
        encoding.sample_rate.to_string(),
        "-channels".into(),
        CHANNELS.to_string(),
        "-fragment_size".into(),
        fragment.clone(),
        "-frame_size".into(),
        fragment,
        "-i".into(),
        source.to_string(),
    ]);
    args.extend(encoding.ffmpeg_output_args());
    args
}

fn pump(mut output: ChildStdout, encoding: Encoding, broadcast: &Broadcast) {
    let format = encoding.format;
    let mut framer = Framer::for_format(format);
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match output.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(chunk) = framer.push(&buf[..n]) {
                    if !is_quiet(format, &chunk) {
                        broadcast.heard_sound();
                    }
                    if let Some(length) = encoding.playing_time(&chunk) {
                        broadcast.recorded(length, Instant::now());
                    }
                    broadcast.publish(chunk.into());
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                warn!("Reading from ffmpeg failed: {e}");
                break;
            }
        }
    }
    debug!("Encoder output closed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Format;

    #[test]
    fn the_recording_is_pinned_to_its_output() {
        assert_eq!(pinned(None), "node.dont-move=true");
        assert_eq!(pinned(Some("  ")), "node.dont-move=true");
        assert_eq!(pinned(Some("media.role=music")), "media.role=music node.dont-move=true");
    }

    const DEFAULT_BLOCK: Duration = Duration::from_millis(5);

    #[test]
    fn records_the_given_source_at_48k_stereo_in_5ms_blocks() {
        let args = ffmpeg_args("klinke.monitor", Encoding::of(Format::Aac), DEFAULT_BLOCK).join(" ");
        assert!(args.contains("-f pulse"), "{args}");
        assert!(args.contains("-sample_rate 48000 -channels 2"), "{args}");
        assert!(args.contains("-fragment_size 960 -frame_size 960"), "{args}");
        assert!(args.contains("-i klinke.monitor"), "{args}");
        assert!(args.contains("-f adts"), "{args}");
    }

    #[test]
    fn the_capture_block_follows_the_rate_and_the_setting() {
        let cd = Encoding::new(Format::Wav, None, 44_100).unwrap();
        let args = ffmpeg_args("x.monitor", cd, Duration::from_millis(20)).join(" ");
        assert!(args.contains("-sample_rate 44100"), "{args}");
        assert!(args.contains("-fragment_size 3528 -frame_size 3528"), "{args}");
        assert_eq!(fragment_bytes(48_000, Duration::from_millis(2)), 384);
    }
}
