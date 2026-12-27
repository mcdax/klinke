//! Keeps a Klinke output's volume and mute in step with the Sonos room, or
//! the Music Assistant player, it plays to, so the desktop's volume keys and slider act on the speaker.
//!
//! The output's own volume is kept out of the recording (`OutputSink` sets
//! `monitor.channel-volumes=false`), so the volume is only applied once, by
//! the speaker, and the stream always carries the full signal.
//!
//! A ceiling can be set: with `max` at 60, 100 % on the output is Sonos
//! volume 60, so a slip on the volume keys cannot get loud.

use std::time::{Duration, Instant};

use anyhow::Result;
use log::{debug, info, warn};

use crate::audio::routing::{self, SinkInfo};
use crate::sonos::{Speaker, control};

/// How often to look for changes made on the Sonos side, e.g. in its app.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// The desktop side of the link: something whose volume can be shown.
pub trait OutputControl {
    fn show(&self, percent: u32, muted: bool) -> Result<()>;
}

/// A Klinke output, by its sink name.
pub struct SinkControl(pub String);

impl OutputControl for SinkControl {
    fn show(&self, percent: u32, muted: bool) -> Result<()> {
        routing::set_sink_volume(&self.0, percent).and_then(|_| routing::set_sink_mute(&self.0, muted))
    }
}

/// The other side of the link: what plays the sound.
pub trait SpeakerControl {
    fn name(&self) -> &str;
    /// Called once, before anything else.
    fn prepare(&self) {}
    /// Volume and mute.
    fn read(&self) -> Result<(u8, bool)>;
    fn set_volume(&self, level: u8) -> Result<()>;
    fn set_mute(&self, muted: bool) -> Result<()>;
}

impl SpeakerControl for Speaker {
    fn name(&self) -> &str {
        &self.name
    }

    fn prepare(&self) {
        // SetGroupVolume scales each room against the last snapshot, which
        // keeps the rooms' relative levels while the slider moves.
        if let Err(e) = control::snapshot_group_volume(self) {
            debug!("No group volume snapshot for {}: {e:#}", self.name);
        }
    }

    fn read(&self) -> Result<(u8, bool)> {
        Ok((control::get_volume_within(self, control::VOLUME_TIMEOUT)?, control::get_mute(self)?))
    }

    fn set_volume(&self, level: u8) -> Result<()> {
        control::set_group_volume(self, level)
    }

    fn set_mute(&self, muted: bool) -> Result<()> {
        control::set_mute(self, muted)
    }
}

pub struct VolumeLink<S: SpeakerControl = Speaker, O: OutputControl = SinkControl> {
    output: O,
    speaker: S,
    /// The speaker's volume that 100 % on the output stands for.
    max: u8,
    /// Output volume in percent and mute that both sides agree on; `None`
    /// until known.
    applied: Option<(u32, bool)>,
    /// The speaker's volume that goes with `applied`, as last read or written.
    speaker_volume: Option<u8>,
    last_poll: Instant,
}

/// The Sonos volume for an output volume in percent.
pub fn to_speaker(percent: u32, max: u8) -> u8 {
    ((percent.min(100) * u32::from(max) + 50) / 100) as u8
}

/// The output volume in percent that shows a Sonos volume. Anything above
/// the ceiling shows as 100 %.
pub fn to_output(volume: u8, max: u8) -> u32 {
    let max = u32::from(max.max(1));
    ((u32::from(volume) * 100 + max / 2) / max).min(100)
}

impl<S: SpeakerControl> VolumeLink<S> {
    /// Starts the link by showing the speaker's current level on the output,
    /// so the desktop slider starts where the speaker already is.
    pub fn start(sink: &str, speaker: S, max: u8) -> Self {
        Self::start_with(SinkControl(sink.to_string()), speaker, max, Instant::now())
    }
}

impl<S: SpeakerControl, O: OutputControl> VolumeLink<S, O> {
    pub fn start_with(output: O, speaker: S, max: u8, now: Instant) -> Self {
        speaker.prepare();
        let mut link = VolumeLink {
            output,
            speaker,
            max: max.clamp(1, 100),
            applied: None,
            speaker_volume: None,
            last_poll: now,
        };
        match link.speaker.read() {
            Ok(state) => link.show(state),
            Err(e) => warn!("Could not read the volume of {}: {e:#}", link.speaker.name()),
        }
        link
    }

    /// The desktop changed the output; pass the change on to the speaker.
    pub fn sink_changed(&mut self, sink: &SinkInfo) {
        let wanted = (sink.volume.min(100), sink.muted);
        if self.applied == Some(wanted) {
            return;
        }
        let level = to_speaker(wanted.0, self.max);
        // Several positions of the slider can stand for one Sonos volume.
        if self.speaker_volume != Some(level)
            && let Err(e) = self.speaker.set_volume(level)
        {
            warn!("Could not set the volume of {}: {e:#}", self.speaker.name());
            return;
        }
        self.speaker_volume = Some(level);
        if self.applied.map(|a| a.1) != Some(wanted.1)
            && let Err(e) = self.speaker.set_mute(wanted.1)
        {
            warn!("Could not change mute on {}: {e:#}", self.speaker.name());
            return;
        }
        info!(
            "{} volume {level}{}",
            self.speaker.name(),
            if wanted.1 { " (muted)" } else { "" }
        );
        self.applied = Some(wanted);
    }

    /// Picks up changes made elsewhere, such as in the Sonos app.
    pub fn poll(&mut self, now: Instant) {
        if now.duration_since(self.last_poll) < POLL_INTERVAL {
            return;
        }
        self.last_poll = now;
        match self.speaker.read() {
            Ok((volume, muted)) if Some(volume) != self.speaker_volume || self.applied.map(|a| a.1) != Some(muted) => {
                debug!("{} changed to {volume} (muted: {muted}) on the speaker's side", self.speaker.name());
                self.show((volume, muted));
            }
            Ok(_) => {}
            Err(e) => debug!("Could not read the volume of {}: {e:#}", self.speaker.name()),
        }
    }

    fn show(&mut self, (volume, muted): (u8, bool)) {
        // If only mute changed, the slider stays where the user left it.
        let percent = match self.applied {
            Some((percent, _)) if self.speaker_volume == Some(volume) => percent,
            _ => to_output(volume, self.max),
        };
        // The change events these cause come back through `sink_changed`,
        // find the same values and do nothing.
        if let Err(e) = self.output.show(percent, muted) {
            warn!("Could not update the output for {}: {e:#}", self.speaker.name());
        }
        self.applied = Some((percent, muted));
        self.speaker_volume = Some(volume);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sonos::mock::MockSonos;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct FakeOutput(Rc<RefCell<Vec<(u32, bool)>>>);

    impl OutputControl for FakeOutput {
        fn show(&self, percent: u32, muted: bool) -> Result<()> {
            self.0.borrow_mut().push((percent, muted));
            Ok(())
        }
    }

    fn response(element: &str, value: u8) -> (u16, String) {
        (200, format!("<r><{element}>{value}</{element}></r>"))
    }

    fn sink(volume: u32, muted: bool) -> SinkInfo {
        SinkInfo {
            index: 1,
            name: "klinke-test".into(),
            description: "Test".into(),
            volume,
            muted,
        }
    }

    fn actions(mock: &MockSonos) -> Vec<String> {
        mock.requests()
            .iter()
            .map(|r| r.soap_action.as_deref().unwrap_or_default().rsplit('#').next().unwrap_or_default().trim_matches('"').to_string())
            .collect()
    }

    #[test]
    fn volumes_scale_with_the_ceiling() {
        assert_eq!(to_speaker(100, 100), 100);
        assert_eq!(to_speaker(50, 60), 30);
        assert_eq!(to_speaker(150, 60), 60, "over-amplification stops at the ceiling");
        assert_eq!(to_output(30, 60), 50);
        assert_eq!(to_output(80, 60), 100, "louder than the ceiling shows as full");
        for max in [1u8, 7, 33, 60, 100] {
            for volume in 0..=max {
                assert_eq!(to_speaker(to_output(volume, max), max), volume, "volume {volume} of {max}");
            }
        }
    }

    #[test]
    fn the_output_starts_at_the_speakers_level_and_follows_the_slider() {
        // Snapshot, GetGroupVolume, GetGroupMute, then one SetGroupVolume.
        let mock = MockSonos::start(vec![
            (200, String::new()),
            response("CurrentVolume", 30),
            response("CurrentMute", 0),
            (200, String::new()),
        ]);
        let output = FakeOutput::default();
        let mut link = VolumeLink::start_with(output.clone(), mock.speaker.clone(), 60, Instant::now());
        assert_eq!(*output.0.borrow(), [(50, false)], "30 of 60 is half way");

        link.sink_changed(&sink(50, false)); // the event our own change caused
        link.sink_changed(&sink(51, false)); // 51 % of 60 is 30.6, so Sonos volume 31
        assert_eq!(actions(&mock), ["SnapshotGroupVolume", "GetGroupVolume", "GetGroupMute", "SetGroupVolume"]);
        assert!(mock.requests()[3].body.contains("<DesiredVolume>31</DesiredVolume>"));
    }

    #[test]
    fn slider_steps_within_one_sonos_step_send_nothing() {
        let mock = MockSonos::start(vec![(200, String::new()), response("CurrentVolume", 10), response("CurrentMute", 0)]);
        let output = FakeOutput::default();
        let mut link = VolumeLink::start_with(output.clone(), mock.speaker.clone(), 20, Instant::now());
        assert_eq!(*output.0.borrow(), [(50, false)]);
        link.sink_changed(&sink(51, false)); // 10.2 is still 10
        link.sink_changed(&sink(52, false));
        assert_eq!(mock.requests().len(), 3, "no SetGroupVolume");
    }

    #[test]
    fn changes_in_the_sonos_app_show_on_the_output() {
        let mock = MockSonos::start(vec![
            (200, String::new()),
            response("CurrentVolume", 20),
            response("CurrentMute", 0),
            // First poll: nothing changed. Second: louder and muted.
            response("CurrentVolume", 20),
            response("CurrentMute", 0),
            response("CurrentVolume", 45),
            response("CurrentMute", 1),
        ]);
        let output = FakeOutput::default();
        let start = Instant::now();
        let mut link = VolumeLink::start_with(output.clone(), mock.speaker.clone(), 100, start);
        link.poll(start + Duration::from_secs(1)); // too early: no request
        link.poll(start + Duration::from_secs(4));
        assert_eq!(output.0.borrow().len(), 1);
        link.poll(start + Duration::from_secs(8));
        assert_eq!(*output.0.borrow(), [(20, false), (45, true)]);
        link.sink_changed(&sink(45, true)); // the echo of that change
        assert_eq!(mock.requests().len(), 7, "nothing is sent back");
    }
}
