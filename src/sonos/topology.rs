//! Turns discovered players into the rooms and groups a person would pick.
//!
//! Only a group's coordinator accepts transport commands, stereo pairs and
//! home-theater sets show up as several players with one room name, and the
//! user-visible room names live in ZoneGroupTopology rather than in the
//! device descriptions. One player reports the whole household.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, warn};

use super::{Speaker, control, ssdp};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub uuid: String,
    pub zone_name: Option<String>,
    pub location: Option<String>,
    /// Second speaker of a stereo pair, a home-theater satellite, or a
    /// Boost/Bridge with no audio.
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub coordinator: String,
    pub members: Vec<Member>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Room {
    /// "Living Room", or "Kitchen + Office" for a group.
    pub name: String,
    /// The group coordinator, which is who streams are sent to.
    pub coordinator: Speaker,
    pub member_names: Vec<String>,
    pub member_uuids: Vec<String>,
}

impl Room {
    pub fn single(speaker: Speaker) -> Self {
        Room {
            name: speaker.name.clone(),
            member_names: vec![speaker.name.clone()],
            member_uuids: vec![speaker.uuid.clone()],
            coordinator: speaker,
        }
    }
}

pub fn fetch_zone_group_state(speaker: &Speaker) -> Result<String> {
    control::call(
        speaker,
        control::ZONE_GROUP_TOPOLOGY,
        "GetZoneGroupState",
        "",
        Duration::from_secs(5),
    )
}

/// Parses a GetZoneGroupState SOAP response.
///
/// The topology arrives as an XML document escaped into the text of the
/// `ZoneGroupState` element, so it is parsed twice.
pub fn parse_zone_group_state(soap: &str) -> Result<Vec<Group>> {
    let outer = roxmltree::Document::parse(soap).context("topology response is not XML")?;
    let inner = outer
        .descendants()
        .find(|n| n.has_tag_name("ZoneGroupState"))
        .and_then(|n| n.text())
        .context("topology response has no ZoneGroupState")?;
    parse_zone_groups(inner)
}

/// Parses the inner topology document. Newer firmware wraps it in
/// `<ZoneGroupState>`, older firmware starts at `<ZoneGroups>`.
pub fn parse_zone_groups(xml: &str) -> Result<Vec<Group>> {
    let doc = roxmltree::Document::parse(xml).context("ZoneGroupState is not valid XML")?;
    let groups = doc
        .descendants()
        .filter(|n| n.has_tag_name("ZoneGroup"))
        .filter_map(|group| {
            let coordinator = group.attribute("Coordinator")?.to_string();
            // Home-theater surrounds and subs are <Satellite> elements nested
            // inside their soundbar's member entry. They answer discovery like
            // any player, so they must be counted as part of the room or they
            // would be listed as rooms of their own.
            let members = group
                .descendants()
                .filter(|n| n.has_tag_name("ZoneGroupMember") || n.has_tag_name("Satellite"))
                .filter_map(|m| {
                    Some(Member {
                        uuid: m.attribute("UUID")?.to_string(),
                        zone_name: m.attribute("ZoneName").map(str::to_string),
                        location: m.attribute("Location").map(str::to_string),
                        hidden: m.has_tag_name("Satellite")
                            || m.attribute("Invisible") == Some("1")
                            || m.attribute("IsZoneBridge") == Some("1"),
                    })
                })
                .collect();
            Some(Group { coordinator, members })
        })
        .collect();
    Ok(groups)
}

pub fn rooms_from_groups(groups: &[Group]) -> Vec<Room> {
    let mut rooms = Vec::new();
    let mut seen = HashSet::new();
    for group in groups {
        if !seen.insert(group.coordinator.to_ascii_uppercase()) {
            continue;
        }
        if group.members.iter().all(|m| m.hidden) {
            continue;
        }
        let Some(coordinator) = group.members.iter().find(|m| m.uuid.eq_ignore_ascii_case(&group.coordinator)) else {
            continue;
        };
        let Some((ip, port)) = coordinator.location.as_deref().and_then(ssdp::parse_location) else {
            continue;
        };

        // Coordinator first. Stereo pairs and home-theater sets share one
        // room name, hence the de-duplication.
        let mut names: Vec<String> = Vec::new();
        let others = group.members.iter().filter(|m| !std::ptr::eq(*m, coordinator));
        for member in std::iter::once(coordinator).chain(others).filter(|m| !m.hidden) {
            if let Some(name) = member.zone_name.as_deref().filter(|n| !n.is_empty())
                && !names.iter().any(|n| n.eq_ignore_ascii_case(name))
            {
                names.push(name.to_string());
            }
        }
        if names.is_empty() {
            names.push(coordinator.zone_name.clone().unwrap_or_else(|| coordinator.uuid.clone()));
        }

        let name = display_name(&names);
        rooms.push(Room {
            coordinator: Speaker {
                name: coordinator.zone_name.clone().unwrap_or_else(|| name.clone()),
                ip,
                port,
                uuid: coordinator.uuid.clone(),
            },
            name,
            member_names: names,
            member_uuids: group.members.iter().map(|m| m.uuid.clone()).collect(),
        });
    }
    sort_rooms(&mut rooms);
    rooms
}

fn display_name(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        2 | 3 => names.join(" + "),
        n => format!("{} + {} rooms", names[0], n - 1),
    }
}

fn sort_rooms(rooms: &mut [Room]) {
    rooms.sort_by_key(|r| r.name.to_lowercase());
}

/// Groups discovered players into rooms.
///
/// One answer normally covers everything, but two households on one network
/// (an S1 and an S2 system, say) each need their own query, so this keeps
/// asking until every discovered player has been accounted for.
pub fn resolve(speakers: &[Speaker]) -> Vec<Room> {
    merge(&fetch_groups(speakers), speakers)
}

/// Reads the topology, asking one player per household.
pub fn fetch_groups(speakers: &[Speaker]) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut reached_any = false;
    for speaker in speakers {
        if covered_uuids(&groups).contains(&speaker.uuid.to_ascii_uppercase()) {
            continue;
        }
        match fetch_zone_group_state(speaker).and_then(|xml| parse_zone_group_state(&xml)) {
            Ok(found) => {
                reached_any = true;
                groups.extend(found);
            }
            Err(e) => debug!("topology query to {} ({}) failed: {e:#}", speaker.name, speaker.ip),
        }
    }
    if !reached_any {
        warn!("Could not read the Sonos topology; listing players individually");
    }
    groups
}

/// A room as Sonos names it, whatever group it happens to be in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    pub name: String,
    /// Every player of the room: stereo partner, surrounds, sub.
    pub uuids: Vec<String>,
    /// A visible player of the room, to ask for the current topology.
    pub speaker: Speaker,
}

/// The individual rooms, plus discovered players the topology did not
/// mention. Boosts and Bridges, which have no audio, are left out.
pub fn zones(groups: &[Group], speakers: &[Speaker]) -> Vec<Zone> {
    let mut zones: Vec<(String, Vec<String>, Option<Speaker>)> = Vec::new();
    for member in groups.iter().flat_map(|g| &g.members) {
        let Some(name) = member.zone_name.as_deref().filter(|n| !n.is_empty()) else {
            continue;
        };
        let endpoint = (!member.hidden)
            .then(|| member.location.as_deref().and_then(ssdp::parse_location))
            .flatten()
            .map(|(ip, port)| Speaker {
                name: name.to_string(),
                ip,
                port,
                uuid: member.uuid.clone(),
            });
        match zones.iter_mut().find(|(n, _, _)| n.eq_ignore_ascii_case(name)) {
            Some((_, uuids, speaker)) => {
                uuids.push(member.uuid.clone());
                if speaker.is_none() {
                    *speaker = endpoint;
                }
            }
            None => zones.push((name.to_string(), vec![member.uuid.clone()], endpoint)),
        }
    }
    let covered = covered_uuids(groups);
    let mut zones: Vec<Zone> = zones
        .into_iter()
        .filter_map(|(name, uuids, speaker)| Some(Zone { name, uuids, speaker: speaker? }))
        .chain(
            speakers
                .iter()
                .filter(|s| !covered.contains(&s.uuid.to_ascii_uppercase()))
                .map(|s| Zone { name: s.name.clone(), uuids: vec![s.uuid.clone()], speaker: s.clone() }),
        )
        .collect();
    zones.sort_by_key(|z| z.name.to_lowercase());
    zones
}

/// The room or group a zone currently plays in.
pub fn room_of<'a>(rooms: &'a [Room], zone: &Zone) -> Option<&'a Room> {
    rooms
        .iter()
        .find(|r| r.member_uuids.iter().any(|u| zone.uuids.iter().any(|z| z.eq_ignore_ascii_case(u))))
}

fn covered_uuids(groups: &[Group]) -> HashSet<String> {
    groups
        .iter()
        .flat_map(|g| g.members.iter().map(|m| m.uuid.to_ascii_uppercase()))
        .collect()
}

/// Rooms from the topology, plus any discovered player the topology did not
/// mention, so that it stays reachable.
pub fn merge(groups: &[Group], speakers: &[Speaker]) -> Vec<Room> {
    let covered = covered_uuids(groups);
    let mut rooms = rooms_from_groups(groups);
    for speaker in speakers {
        if !covered.contains(&speaker.uuid.to_ascii_uppercase()) {
            rooms.push(Room::single(speaker.clone()));
        }
    }
    sort_rooms(&mut rooms);
    rooms
}

/// Finds a room by name: exact room name, then a member room of a group,
/// then a unique partial match.
pub fn find_room<'a>(rooms: &'a [Room], query: &str) -> Result<&'a Room> {
    let wanted = query.trim().to_lowercase();
    let pick = |matches: Vec<&'a Room>| -> Option<Result<&'a Room>> {
        match matches.as_slice() {
            [] => None,
            [only] => Some(Ok(*only)),
            several => Some(Err(anyhow!(
                "\"{query}\" matches several rooms: {}",
                several.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
            ))),
        }
    };

    let exact = rooms.iter().filter(|r| r.name.to_lowercase() == wanted).collect();
    if let Some(result) = pick(exact) {
        return result;
    }
    let member = rooms
        .iter()
        .filter(|r| r.member_names.iter().any(|n| n.to_lowercase() == wanted))
        .collect();
    if let Some(result) = pick(member) {
        return result;
    }
    let partial = rooms.iter().filter(|r| r.name.to_lowercase().contains(&wanted)).collect();
    if let Some(result) = pick(partial) {
        return result;
    }

    let available: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
    if available.is_empty() {
        bail!("no Sonos rooms were found");
    }
    bail!("no room called \"{query}\". Rooms: {}", available.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    /// A household with a home-theater room, a two-room group, a stereo
    /// pair and a Boost, escaped the way Sonos sends it.
    const RESPONSE: &str = r##"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:GetZoneGroupStateResponse xmlns:u="urn:schemas-upnp-org:service:ZoneGroupTopology:1"><ZoneGroupState>&lt;ZoneGroupState&gt;&lt;ZoneGroups&gt;&lt;ZoneGroup Coordinator=&quot;RINCON_A01400&quot; ID=&quot;RINCON_A01400:1&quot;&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_A01400&quot; Location=&quot;http://192.168.1.10:1400/xml/device_description.xml&quot; ZoneName=&quot;Living Room&quot;&gt;&lt;Satellite UUID=&quot;RINCON_S01400&quot; Location=&quot;http://192.168.1.13:1400/xml/device_description.xml&quot; ZoneName=&quot;Living Room&quot; Invisible=&quot;1&quot;/&gt;&lt;/ZoneGroupMember&gt;&lt;/ZoneGroup&gt;&lt;ZoneGroup Coordinator=&quot;RINCON_B01400&quot; ID=&quot;RINCON_B01400:7&quot;&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_C01400&quot; Location=&quot;http://192.168.1.12:1400/xml/device_description.xml&quot; ZoneName=&quot;Office&quot;/&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_B01400&quot; Location=&quot;http://192.168.1.11:1400/xml/device_description.xml&quot; ZoneName=&quot;Kitchen&quot;/&gt;&lt;/ZoneGroup&gt;&lt;ZoneGroup Coordinator=&quot;RINCON_D01400&quot; ID=&quot;RINCON_D01400:3&quot;&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_D01400&quot; Location=&quot;http://192.168.1.14:1400/xml/device_description.xml&quot; ZoneName=&quot;Bedroom&quot;/&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_E01400&quot; Location=&quot;http://192.168.1.15:1400/xml/device_description.xml&quot; ZoneName=&quot;Bedroom&quot; Invisible=&quot;1&quot;/&gt;&lt;/ZoneGroup&gt;&lt;ZoneGroup Coordinator=&quot;RINCON_F01400&quot; ID=&quot;RINCON_F01400:2&quot;&gt;&lt;ZoneGroupMember UUID=&quot;RINCON_F01400&quot; Location=&quot;http://192.168.1.16:1400/xml/device_description.xml&quot; ZoneName=&quot;BOOST&quot; IsZoneBridge=&quot;1&quot;/&gt;&lt;/ZoneGroup&gt;&lt;/ZoneGroups&gt;&lt;VanishedDevices/&gt;&lt;/ZoneGroupState&gt;</ZoneGroupState></u:GetZoneGroupStateResponse></s:Body></s:Envelope>"##;

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
    }

    #[test]
    fn parses_escaped_topology() {
        let groups = parse_zone_group_state(RESPONSE).unwrap();
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].members.len(), 2, "the satellite belongs to the room");
        assert!(groups[0].members[1].hidden);
        assert_eq!(groups[1].coordinator, "RINCON_B01400");
        assert_eq!(groups[1].members.len(), 2);
        assert!(groups[2].members[1].hidden);
        assert!(groups[3].members[0].hidden, "a Boost is not a room");
    }

    fn speaker(uuid: &str, last: u8) -> Speaker {
        Speaker { name: format!("player {last}"), ip: ip(last), port: 1400, uuid: uuid.into() }
    }

    #[test]
    fn satellites_are_not_listed_as_rooms() {
        // Discovery finds the soundbar's surrounds as separate players.
        let discovered = [speaker("RINCON_A01400", 10), speaker("RINCON_S01400", 13), speaker("RINCON_E01400", 15)];
        let rooms = merge(&parse_zone_group_state(RESPONSE).unwrap(), &discovered);
        let names: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Bedroom", "Kitchen + Office", "Living Room"]);
        let living = &rooms[2];
        assert!(living.member_uuids.contains(&"RINCON_S01400".to_string()), "--ip on a satellite finds its room");
    }

    #[test]
    fn zones_are_single_rooms_whatever_the_grouping() {
        let groups = parse_zone_group_state(RESPONSE).unwrap();
        let zones = zones(&groups, &[speaker("RINCON_Z01400", 99)]);
        let names: Vec<&str> = zones.iter().map(|z| z.name.as_str()).collect();
        assert_eq!(names, ["Bedroom", "Kitchen", "Living Room", "Office", "player 99"], "no Boost");
        assert_eq!(zones[0].uuids, ["RINCON_D01400", "RINCON_E01400"], "both halves of the pair");
        assert_eq!(zones[2].uuids, ["RINCON_A01400", "RINCON_S01400"], "the satellite too");
        assert_eq!(zones[2].speaker.ip, ip(10), "a visible player, not the satellite");

        let rooms = rooms_from_groups(&groups);
        let office = room_of(&rooms, &zones[3]).unwrap();
        assert_eq!(office.name, "Kitchen + Office");
        assert_eq!(office.coordinator.ip, ip(11), "a grouped room plays through the group's coordinator");
    }

    #[test]
    fn players_missing_from_the_topology_stay_reachable() {
        let discovered = [speaker("RINCON_A01400", 10), speaker("RINCON_Z01400", 99)];
        let rooms = merge(&parse_zone_group_state(RESPONSE).unwrap(), &discovered);
        assert_eq!(rooms.len(), 4);
        assert!(rooms.iter().any(|r| r.coordinator.uuid == "RINCON_Z01400" && r.name == "player 99"));
    }

    #[test]
    fn builds_rooms_with_coordinators() {
        let rooms = rooms_from_groups(&parse_zone_group_state(RESPONSE).unwrap());
        let names: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Bedroom", "Kitchen + Office", "Living Room"]);

        let group = &rooms[1];
        assert_eq!(group.coordinator.ip, ip(11), "commands go to the coordinator");
        assert_eq!(group.coordinator.uuid, "RINCON_B01400");
        assert_eq!(group.member_names, ["Kitchen", "Office"], "coordinator first");

        let pair = &rooms[0];
        assert_eq!(pair.member_names, ["Bedroom"], "a stereo pair is one room");
        assert_eq!(pair.member_uuids.len(), 2);
    }

    #[test]
    fn accepts_the_older_document_root() {
        let xml = r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_A" ID="x"><ZoneGroupMember UUID="RINCON_A" Location="http://10.0.0.2:1400/xml/device_description.xml" ZoneName="Den"/></ZoneGroup></ZoneGroups>"#;
        let rooms = rooms_from_groups(&parse_zone_groups(xml).unwrap());
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].name, "Den");
    }

    #[test]
    fn large_groups_are_summarised() {
        let names: Vec<String> = ["A", "B", "C", "D"].map(String::from).to_vec();
        assert_eq!(display_name(&names), "A + 3 rooms");
        assert_eq!(display_name(&names[..3]), "A + B + C");
    }

    #[test]
    fn finds_rooms_by_name_member_or_part() {
        let rooms = rooms_from_groups(&parse_zone_group_state(RESPONSE).unwrap());
        assert_eq!(find_room(&rooms, "living room").unwrap().name, "Living Room");
        assert_eq!(find_room(&rooms, "Office").unwrap().name, "Kitchen + Office", "member selects its group");
        assert_eq!(find_room(&rooms, "bed").unwrap().name, "Bedroom");
        let err = find_room(&rooms, "Garage").unwrap_err().to_string();
        assert!(err.contains("Rooms: Bedroom, Kitchen + Office, Living Room"), "{err}");
    }

    #[test]
    fn ambiguous_names_are_rejected() {
        let rooms = rooms_from_groups(&parse_zone_group_state(RESPONSE).unwrap());
        let err = find_room(&rooms, "room").unwrap_err().to_string();
        assert!(err.contains("several rooms"), "{err}");
    }
}
