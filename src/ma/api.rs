//! Music Assistant's HTTP API: which players there are, and telling one
//! what to play and how loud.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sonos::http_agent;

/// Long enough for a player that has to wake up first.
const TIMEOUT: Duration = Duration::from_secs(12);
/// Asking for the players has to be quick.
const QUICK: Duration = Duration::from_secs(5);

/// Why Music Assistant cannot be used, in English. The panel words the
/// codes in the user's language.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub code: String,
    pub text: String,
}

impl Problem {
    pub fn new(code: &str, text: impl Into<String>) -> Self {
        Problem { code: code.to_string(), text: text.into() }
    }

    pub fn of(error: &anyhow::Error) -> Self {
        let code = error.downcast_ref::<Problem>().map_or("other", |p| &p.code);
        Problem::new(code, format!("{error:#}"))
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Problem {}

/// Something in Music Assistant that plays sound: a player or a group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Player {
    pub id: String,
    pub name: String,
    pub available: bool,
    /// A group, or a player that others are joined to: its volume is that of
    /// all of them.
    pub group: bool,
    /// `None` if it cannot be read.
    pub volume: Option<u8>,
    pub muted: bool,
}

impl Player {
    /// `None` for what cannot play: inputs such as our own, displays,
    /// remotes, and the halves of a player that Music Assistant hides.
    fn parse(item: &Value) -> Option<Player> {
        let text = |key: &str| item[key].as_str().filter(|s| !s.is_empty());
        let kind = text("type").unwrap_or("player");
        if !matches!(kind, "player" | "group" | "multi_channel" | "stereo_pair") || item["enabled"] == false {
            return None;
        }
        let id = text("player_id")?.to_string();
        let members = item["group_members"].as_array().is_some_and(|m| m.iter().any(|m| m.as_str() != Some(&id)));
        let group = kind == "group" || members;
        let level = |key: &str| item[key].as_f64().map(|v| v.round().clamp(0.0, 100.0) as u8);
        Some(Player {
            name: text("display_name").or(text("name")).unwrap_or(&id).trim().to_string(),
            available: item["available"].as_bool().unwrap_or(true),
            group,
            volume: if group { level("group_volume").or(level("volume_level")) } else { level("volume_level") },
            muted: item[if group { "group_volume_muted" } else { "volume_muted" }].as_bool().unwrap_or(false),
            id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Api {
    /// `http://host:port`
    base: String,
    token: String,
}

impl Api {
    pub fn new(base: String, token: String) -> Self {
        Api { base, token }
    }

    fn call(&self, command: &str, args: Value, timeout: Duration) -> Result<Value> {
        let body = json!({ "message_id": "klinke", "command": command, "args": args }).to_string();
        let mut response = http_agent(timeout)
            .post(format!("{}/api", self.base))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.token))
            .send(body)
            .map_err(|e| Problem::new("unreachable", format!("Music Assistant does not answer at {}: {e}", self.base)))?;
        let status = response.status().as_u16();
        let text = response.body_mut().with_config().limit(32 * 1024 * 1024).read_to_string().unwrap_or_default();
        match status {
            200 => Ok(serde_json::from_str(&text).unwrap_or(Value::Null)),
            401 => Err(Problem::new("token", "Music Assistant does not accept the token").into()),
            403 => Err(Problem::new("rights", format!("The token is not allowed to do this in Music Assistant ({command})")).into()),
            _ => {
                let details = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|e| e["details"].as_str().or(e["message"].as_str()).map(str::to_string))
                    .unwrap_or_else(|| text.chars().take(200).collect());
                Err(anyhow!("Music Assistant refused {command}: {details} ({status})"))
            }
        }
    }

    /// Every player there is, also those that are off right now.
    pub fn players(&self) -> Result<Vec<Player>> {
        let answer = self.call("players/all", json!({ "return_unavailable": true }), QUICK)?;
        let list = answer.as_array().context("Music Assistant sent no list of players")?;
        let mut players: Vec<Player> = list.iter().filter_map(Player::parse).collect();
        players.sort_by_key(|p| p.name.to_lowercase());
        Ok(players)
    }

    /// Plays one of our inputs on a player. Answers once it plays.
    pub fn play_input(&self, player: &str, input: &str) -> Result<()> {
        let source = format!("sendspin://audio_source/{input}");
        self.call("players/cmd/select_source", json!({ "player_id": player, "source": source }), TIMEOUT).map(|_| ())
    }

    pub fn stop(&self, player: &str) -> Result<()> {
        self.call("players/cmd/stop", json!({ "player_id": player }), QUICK).map(|_| ())
    }

    pub fn set_volume(&self, player: &str, group: bool, level: u8) -> Result<()> {
        let command = if group { "players/cmd/group_volume" } else { "players/cmd/volume_set" };
        self.call(command, json!({ "player_id": player, "volume_level": level }), QUICK).map(|_| ())
    }

    pub fn set_mute(&self, player: &str, group: bool, muted: bool) -> Result<()> {
        let command = if group { "players/cmd/group_volume_mute" } else { "players/cmd/volume_mute" };
        self.call(command, json!({ "player_id": player, "muted": muted }), QUICK).map(|_| ())
    }

    /// Lets one of our inputs in. Music Assistant asks its owner whether a
    /// new device may send sound; this answers in their name, for our own
    /// input only.
    pub fn approve_input(&self, input: &str) -> Result<()> {
        let mut step = self.call("config/players/setup", json!({ "player_id": input }), TIMEOUT)?;
        for _ in 0..4 {
            match step["type"].as_str() {
                Some("finish") => return Ok(()),
                Some("form") => {}
                other => bail!("Music Assistant did not let Klinke's input in ({})", other.unwrap_or("no answer")),
            }
            let flow = step["flow_id"].as_str().context("Music Assistant's setup has no id")?.to_string();
            let values = answers(&step)?;
            step = self.call("config/flows/submit", json!({ "flow_id": flow, "values": values }), TIMEOUT)?;
        }
        bail!("Music Assistant kept asking while letting Klinke's input in")
    }
}

/// What to answer to a step of the setup: connect without pairing, and do
/// not start playing by itself.
fn answers(step: &Value) -> Result<Value> {
    let mut values = serde_json::Map::new();
    for entry in step["entries"].as_array().into_iter().flatten() {
        let Some(key) = entry["key"].as_str() else { continue };
        let answer = match key {
            "connect_method" => "unpaired_with_input",
            "source_autostart_target" => "off",
            _ => continue,
        };
        let offered = entry["options"].as_array().into_iter().flatten().any(|o| o["value"] == answer);
        if !offered {
            bail!("Music Assistant does not offer \"{answer}\" for {key}");
        }
        values.insert(key.to_string(), answer.into());
    }
    if values.is_empty() {
        bail!("Music Assistant asks something Klinke does not know: {}", step["step_id"].as_str().unwrap_or("?"));
    }
    Ok(Value::Object(values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_plays_is_a_player() {
        let parse = |v: Value| Player::parse(&v);
        let kitchen = parse(json!({
            "player_id": "up1", "name": "Küche", "type": "player", "available": true, "enabled": true,
            "volume_level": 31, "volume_muted": false, "group_members": ["up1"], "group_volume": 0,
        }))
        .unwrap();
        assert_eq!((kitchen.name.as_str(), kitchen.volume, kitchen.group), ("Küche", Some(31), false));
        let all = parse(json!({
            "player_id": "g1", "name": "Alle", "type": "group", "volume_level": null, "group_volume": 40,
            "group_volume_muted": true, "group_members": ["up1", "up2"],
        }))
        .unwrap();
        assert_eq!((all.volume, all.group, all.muted), (Some(40), true, true));
        for kind in ["source", "protocol", "display", "controller"] {
            assert_eq!(parse(json!({ "player_id": "x", "name": "x", "type": kind })), None);
        }
        assert_eq!(parse(json!({ "player_id": "x", "name": "x", "type": "player", "enabled": false })), None);
    }

    #[test]
    fn a_problem_keeps_its_code_on_the_way() {
        let refused = anyhow::Error::from(Problem::new("token", "no")).context("while asking");
        assert_eq!(Problem::of(&refused), Problem::new("token", "while asking: no"));
        assert_eq!(Problem::of(&anyhow!("odd")).code, "other");
    }

    #[test]
    fn the_setup_is_answered_only_where_the_answer_is_offered() {
        let step = json!({ "entries": [{ "key": "connect_method", "options": [{ "value": "pair" }, { "value": "unpaired_with_input" }] }] });
        assert_eq!(answers(&step).unwrap(), json!({ "connect_method": "unpaired_with_input" }));
        let other = json!({ "entries": [{ "key": "connect_method", "options": [{ "value": "pair" }] }] });
        assert!(answers(&other).is_err());
        assert!(answers(&json!({ "step_id": "enter_token", "entries": [{ "key": "token" }] })).is_err());
    }
}
