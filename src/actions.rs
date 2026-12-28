//! What a person can do from more than one place: the control panel and the
//! tray icon both switch the PC's output and set volumes through here.

use anyhow::{Context, Result, bail};

use crate::audio::routing;
use crate::ma::api::Api;
use crate::sonos::control;
use crate::speakers::{Command, Shared};

/// Makes a room or a player the PC's sound output, by the name of its sink,
/// or goes back to the PC's own output.
pub fn choose_output(shared: &Shared, sink: Option<&str>) -> Result<()> {
    let snapshot = shared.snapshot();
    match sink {
        Some(sink) => {
            let players = snapshot.music_assistant.iter().flat_map(|m| &m.players).filter_map(|p| p.sink.as_ref());
            if !snapshot.rooms.iter().filter_map(|r| r.sink.as_ref()).chain(players).any(|s| s == sink) {
                bail!("that is not one of Klinke's outputs");
            }
            // Coming from the PC's own output: note what the user had chosen
            // there, to go back to exactly that.
            let from_own = routing::default_sink().is_ok_and(|current| !routing::is_ours(&current));
            if from_own {
                shared.note_own_output(routing::chosen_default_sink());
            }
            routing::set_default_sink(sink)
        }
        None => {
            let chosen = shared.take_own_output().unwrap_or(routing::ChosenDefault::Unknown);
            let own = snapshot.local_output.map(|o| o.name);
            routing::restore_default_sink(&chosen, own.as_deref())
        }
    }
}

/// Sets the volume, mute or both of one Sonos room.
pub fn set_room_level(shared: &Shared, room: &str, volume: Option<u8>, muted: Option<bool>) -> Result<()> {
    let snapshot = shared.snapshot();
    let room = snapshot.rooms.iter().find(|r| r.name == room).context("that room is not known")?;
    let player = room.player().context("that room has no address")?;
    if let Some(volume) = volume {
        control::set_room_volume(&player, volume)?;
    }
    if let Some(muted) = muted {
        control::set_room_mute(&player, muted)?;
    }
    Ok(())
}

/// Sets the volume, mute or both of one Music Assistant player.
pub fn set_player_level(shared: &Shared, id: &str, volume: Option<u8>, muted: Option<bool>) -> Result<()> {
    let music = shared.snapshot().music_assistant.context("Music Assistant is not set up")?;
    let player = music.players.iter().find(|p| p.id == id).context("that player is not known")?;
    let settings = shared.config().music_assistant;
    let (address, _) = settings.server().context("Music Assistant is not set up")?;
    let api = Api::new(address, settings.token);
    let volume = volume.map(|v| v.min(100));
    if let Some(volume) = volume {
        api.set_volume(&player.id, player.group, volume)?;
    }
    if let Some(muted) = muted {
        api.set_mute(&player.id, player.group, muted)?;
    }
    shared.command(Command::PlayerLevel { id: id.to_string(), volume, muted });
    Ok(())
}
