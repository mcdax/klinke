//! UPnP SOAP actions: start and stop a stream, read and set volume.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};

use super::{Speaker, element_text, http_agent};
use crate::format::Format;

#[derive(Clone, Copy, Debug)]
pub struct Service {
    pub namespace: &'static str,
    pub path: &'static str,
}

pub const AV_TRANSPORT: Service = Service {
    namespace: "urn:schemas-upnp-org:service:AVTransport:1",
    path: "/MediaRenderer/AVTransport/Control",
};
pub const RENDERING_CONTROL: Service = Service {
    namespace: "urn:schemas-upnp-org:service:RenderingControl:1",
    path: "/MediaRenderer/RenderingControl/Control",
};
/// Not advertised in the device description, but present on every group
/// coordinator. Bonded satellites (a Sub, surrounds) reject it.
pub const GROUP_RENDERING_CONTROL: Service = Service {
    namespace: "urn:schemas-upnp-org:service:GroupRenderingControl:1",
    path: "/MediaRenderer/GroupRenderingControl/Control",
};
pub const ZONE_GROUP_TOPOLOGY: Service = Service {
    namespace: "urn:schemas-upnp-org:service:ZoneGroupTopology:1",
    path: "/ZoneGroupTopology/Control",
};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Volume changes follow key presses; a slow answer is worse than none.
pub const VOLUME_TIMEOUT: Duration = Duration::from_secs(3);
/// Some players hold the Play response until they have buffered the stream.
const PLAY_TIMEOUT: Duration = Duration::from_secs(30);
const INSTANCE: &str = "<InstanceID>0</InstanceID>";

pub fn envelope(service: Service, action: &str, args: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{ns}\">{args}</u:{action}></s:Body></s:Envelope>",
        ns = service.namespace
    )
}

/// Sends one SOAP action and returns the response body.
pub fn call(speaker: &Speaker, service: Service, action: &str, args: &str, timeout: Duration) -> Result<String> {
    let url = speaker.url(service.path);
    debug!("SOAP {action} -> {url}");
    let mut response = http_agent(timeout)
        .post(&url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPACTION", format!("\"{}#{action}\"", service.namespace))
        .send(envelope(service, action, args))
        .with_context(|| format!("{action} request to {} failed", speaker.name))?;
    let status = response.status();
    let body = response
        .body_mut()
        .read_to_string()
        .with_context(|| format!("could not read the {action} response"))?;
    if !status.is_success() {
        match element_text(&body, "errorCode") {
            Some(code) => bail!("{action} on {} failed: UPnP error {code} (HTTP {})", speaker.name, status.as_u16()),
            None => bail!("{action} on {} failed: HTTP {}", speaker.name, status.as_u16()),
        }
    }
    Ok(body)
}

/// Arguments for SetAVTransportURI, including DIDL-Lite metadata so the Sonos
/// app shows a readable title instead of the stream's file name.
pub fn set_uri_args(stream_url: &str, format: Format, title: &str) -> String {
    let current_uri = if format.uses_radio_scheme() {
        format!("x-rincon-mp3radio://{}", strip_scheme(stream_url))
    } else {
        stream_url.to_string()
    };
    let protocol_info = format!("http-get:*:{}:*", format.content_type());
    let didl = format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"-1\" parentID=\"-1\" restricted=\"true\">\
         <dc:title>{}</dc:title>\
         <upnp:class>object.item.audioItem.audioBroadcast</upnp:class>\
         <res protocolInfo=\"{}\">{}</res>\
         </item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(&protocol_info),
        xml_escape(stream_url)
    );
    // The metadata is itself XML carried as text, so it is escaped a second time.
    format!(
        "{INSTANCE}<CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
        xml_escape(&current_uri),
        xml_escape(&didl)
    )
}

pub fn set_uri_and_play(speaker: &Speaker, stream_url: &str, format: Format, title: &str) -> Result<()> {
    call(speaker, AV_TRANSPORT, "SetAVTransportURI", &set_uri_args(stream_url, format, title), TIMEOUT)?;
    // By the time Play would time out the speaker has normally started
    // fetching the stream anyway, so a missing answer is not fatal.
    if let Err(e) = call(speaker, AV_TRANSPORT, "Play", &format!("{INSTANCE}<Speed>1</Speed>"), PLAY_TIMEOUT) {
        warn!("{} did not confirm Play ({e:#}); it may still start on its own", speaker.name);
    }
    Ok(())
}

pub fn stop(speaker: &Speaker, timeout: Duration) -> Result<()> {
    call(speaker, AV_TRANSPORT, "Stop", INSTANCE, timeout).map(|_| ())
}

/// What the speaker is currently set to play, so we never stop a source
/// someone else has picked in the meantime.
pub fn current_uri(speaker: &Speaker) -> Result<Option<String>> {
    let body = call(speaker, AV_TRANSPORT, "GetMediaInfo", INSTANCE, Duration::from_secs(5))?;
    Ok(element_text(&body, "CurrentURI").filter(|u| !u.is_empty()))
}

/// What the speaker is doing: "PLAYING", "TRANSITIONING" (buffering),
/// "PAUSED_PLAYBACK" or "STOPPED".
pub fn transport_state(speaker: &Speaker) -> Result<String> {
    let body = call(speaker, AV_TRANSPORT, "GetTransportInfo", INSTANCE, Duration::from_secs(5))?;
    element_text(&body, "CurrentTransportState").context("GetTransportInfo response did not contain CurrentTransportState")
}

/// Whether the speaker is still set to our stream. Unknown counts as yes.
pub fn plays(speaker: &Speaker, stream_path: &str) -> bool {
    !matches!(current_uri(speaker), Ok(Some(uri)) if !uri.contains(stream_path))
}

/// Stops the speaker unless someone has switched it to something else.
/// Uses a short timeout so an unreachable speaker cannot hold anything up.
pub fn stop_if_playing(speaker: &Speaker, stream_path: &str, room: &str) {
    if !plays(speaker, stream_path) {
        info!("{room} is playing something else now; leaving it alone");
        return;
    }
    match stop(speaker, Duration::from_secs(3)) {
        Ok(()) => info!("Stopped {room}"),
        Err(e) => warn!("Could not stop {room}: {e:#}"),
    }
}

/// Volume of the whole group, falling back to the single player.
pub fn get_volume(speaker: &Speaker) -> Result<u8> {
    get_volume_within(speaker, TIMEOUT)
}

pub fn get_volume_within(speaker: &Speaker, timeout: Duration) -> Result<u8> {
    match call(speaker, GROUP_RENDERING_CONTROL, "GetGroupVolume", INSTANCE, timeout) {
        Ok(body) => {
            if let Some(volume) = parse_volume(&body) {
                return Ok(volume);
            }
        }
        Err(e) => debug!("GroupRenderingControl unavailable, using RenderingControl: {e:#}"),
    }
    let body = call(
        speaker,
        RENDERING_CONTROL,
        "GetVolume",
        &format!("{INSTANCE}<Channel>Master</Channel>"),
        timeout,
    )?;
    parse_volume(&body).context("GetVolume response did not contain CurrentVolume")
}

/// Volume and mute of one room, whatever group it is in. Asked of the
/// room's own player, not of its group's coordinator.
pub fn get_room_volume(player: &Speaker) -> Result<(u8, bool)> {
    let channel = format!("{INSTANCE}<Channel>Master</Channel>");
    let body = call(player, RENDERING_CONTROL, "GetVolume", &channel, VOLUME_TIMEOUT)?;
    let volume = parse_volume(&body).context("GetVolume response did not contain CurrentVolume")?;
    let body = call(player, RENDERING_CONTROL, "GetMute", &channel, VOLUME_TIMEOUT)?;
    let muted = element_text(&body, "CurrentMute").context("GetMute response did not contain CurrentMute")? == "1";
    Ok((volume, muted))
}

pub fn set_room_volume(player: &Speaker, level: u8) -> Result<()> {
    let level = level.min(100);
    let args = format!("{INSTANCE}<Channel>Master</Channel><DesiredVolume>{level}</DesiredVolume>");
    call(player, RENDERING_CONTROL, "SetVolume", &args, VOLUME_TIMEOUT).map(|_| ())
}

pub fn set_room_mute(player: &Speaker, muted: bool) -> Result<()> {
    let args = format!("{INSTANCE}<Channel>Master</Channel><DesiredMute>{}</DesiredMute>", u8::from(muted));
    call(player, RENDERING_CONTROL, "SetMute", &args, VOLUME_TIMEOUT).map(|_| ())
}

/// Sets the volume of every room in the group, keeping their relative levels.
///
/// RenderingControl's SetVolume is per player, so on a group it would only
/// move the coordinator. GroupRenderingControl scales each member against the
/// snapshot taken just before.
pub fn set_volume(speaker: &Speaker, level: u8) -> Result<()> {
    let level = level.min(100);
    match call(speaker, GROUP_RENDERING_CONTROL, "SnapshotGroupVolume", INSTANCE, TIMEOUT).and_then(|_| {
        call(
            speaker,
            GROUP_RENDERING_CONTROL,
            "SetGroupVolume",
            &format!("{INSTANCE}<DesiredVolume>{level}</DesiredVolume>"),
            TIMEOUT,
        )
    }) {
        Ok(_) => return Ok(()),
        Err(e) => debug!("GroupRenderingControl unavailable, using RenderingControl: {e:#}"),
    }
    call(
        speaker,
        RENDERING_CONTROL,
        "SetVolume",
        &format!("{INSTANCE}<Channel>Master</Channel><DesiredVolume>{level}</DesiredVolume>"),
        TIMEOUT,
    )?;
    Ok(())
}

/// Captures each group member's level so later `set_group_volume` calls keep
/// the rooms' relative levels.
pub fn snapshot_group_volume(speaker: &Speaker) -> Result<()> {
    call(speaker, GROUP_RENDERING_CONTROL, "SnapshotGroupVolume", INSTANCE, VOLUME_TIMEOUT).map(|_| ())
}

/// Sets the group volume against the last snapshot. Meant for a stream of
/// changes from a volume slider or keys, where snapshotting every step would
/// let rounding drift the rooms' relative levels.
pub fn set_group_volume(speaker: &Speaker, level: u8) -> Result<()> {
    let level = level.min(100);
    let group = call(
        speaker,
        GROUP_RENDERING_CONTROL,
        "SetGroupVolume",
        &format!("{INSTANCE}<DesiredVolume>{level}</DesiredVolume>"),
        VOLUME_TIMEOUT,
    );
    if let Err(e) = group {
        debug!("SetGroupVolume failed, using RenderingControl: {e:#}");
        call(
            speaker,
            RENDERING_CONTROL,
            "SetVolume",
            &format!("{INSTANCE}<Channel>Master</Channel><DesiredVolume>{level}</DesiredVolume>"),
            VOLUME_TIMEOUT,
        )?;
    }
    Ok(())
}

pub fn get_mute(speaker: &Speaker) -> Result<bool> {
    if let Ok(body) = call(speaker, GROUP_RENDERING_CONTROL, "GetGroupMute", INSTANCE, VOLUME_TIMEOUT)
        && let Some(muted) = element_text(&body, "CurrentMute")
    {
        return Ok(muted == "1");
    }
    let body = call(
        speaker,
        RENDERING_CONTROL,
        "GetMute",
        &format!("{INSTANCE}<Channel>Master</Channel>"),
        VOLUME_TIMEOUT,
    )?;
    Ok(element_text(&body, "CurrentMute").context("GetMute response did not contain CurrentMute")? == "1")
}

pub fn set_mute(speaker: &Speaker, muted: bool) -> Result<()> {
    let flag = u8::from(muted);
    let group = call(
        speaker,
        GROUP_RENDERING_CONTROL,
        "SetGroupMute",
        &format!("{INSTANCE}<DesiredMute>{flag}</DesiredMute>"),
        VOLUME_TIMEOUT,
    );
    if let Err(e) = group {
        debug!("SetGroupMute failed, using RenderingControl: {e:#}");
        call(
            speaker,
            RENDERING_CONTROL,
            "SetMute",
            &format!("{INSTANCE}<Channel>Master</Channel><DesiredMute>{flag}</DesiredMute>"),
            VOLUME_TIMEOUT,
        )?;
    }
    Ok(())
}

fn parse_volume(body: &str) -> Option<u8> {
    let value: i64 = element_text(body, "CurrentVolume")?.parse().ok()?;
    Some(value.clamp(0, 100) as u8)
}

pub fn strip_scheme(url: &str) -> &str {
    for scheme in ["http://", "https://"] {
        if let Some(prefix) = url.get(..scheme.len())
            && prefix.eq_ignore_ascii_case(scheme)
        {
            return &url[scheme.len()..];
        }
    }
    url
}

pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sonos::mock::MockSonos;

    const URL: &str = "http://192.168.1.5:8000/stream/0123456789abcdef.aac";

    fn fault(code: u32) -> String {
        format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault>\
             <faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
             <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode></UPnPError>\
             </detail></s:Fault></s:Body></s:Envelope>"
        )
    }

    fn volume_response(action: &str, value: u8) -> String {
        format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
             <u:{action}Response xmlns:u=\"urn:x\"><CurrentVolume>{value}</CurrentVolume></u:{action}Response>\
             </s:Body></s:Envelope>"
        )
    }

    #[test]
    fn compressed_streams_use_the_radio_scheme() {
        let args = set_uri_args(URL, Format::Aac, "Klinke - Whole system");
        assert!(args.contains("<CurrentURI>x-rincon-mp3radio://192.168.1.5:8000/stream/0123456789abcdef.aac</CurrentURI>"));
        // The DIDL document is escaped once more than its own content.
        assert!(args.contains("&lt;dc:title&gt;Klinke - Whole system&lt;/dc:title&gt;"));
        assert!(args.contains("protocolInfo=&quot;http-get:*:audio/aac:*&quot;"));
    }

    #[test]
    fn wav_uses_a_plain_http_url() {
        let url = "http://192.168.1.5:8000/stream/x.wav";
        let args = set_uri_args(url, Format::Wav, "t");
        assert!(args.contains(&format!("<CurrentURI>{url}</CurrentURI>")));
        assert!(!args.contains("x-rincon-mp3radio"));
        assert!(args.contains("audio/wav"));
    }

    #[test]
    fn titles_are_double_escaped_inside_metadata() {
        let args = set_uri_args(URL, Format::Aac, "Tom & Jerry <live>");
        assert!(args.contains("Tom &amp;amp; Jerry &amp;lt;live&amp;gt;"), "{args}");
    }

    #[test]
    fn strips_schemes() {
        assert_eq!(strip_scheme("http://a:1/b"), "a:1/b");
        assert_eq!(strip_scheme("HTTPS://a/b"), "a/b");
        assert_eq!(strip_scheme("a/b"), "a/b");
    }

    #[test]
    fn set_uri_and_play_sends_both_actions() {
        let mock = MockSonos::start(vec![(200, String::new()), (200, String::new())]);
        set_uri_and_play(&mock.speaker, URL, Format::Aac, "title").unwrap();

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].request_line, "POST /MediaRenderer/AVTransport/Control HTTP/1.1");
        assert_eq!(
            requests[0].soap_action.as_deref(),
            Some("\"urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI\"")
        );
        assert!(requests[0].body.contains("x-rincon-mp3radio://"));
        assert_eq!(
            requests[1].soap_action.as_deref(),
            Some("\"urn:schemas-upnp-org:service:AVTransport:1#Play\"")
        );
    }

    #[test]
    fn upnp_errors_are_reported_with_their_code() {
        let mock = MockSonos::start(vec![(500, fault(714))]);
        let error = set_uri_and_play(&mock.speaker, URL, Format::Wav, "title").unwrap_err();
        assert!(format!("{error:#}").contains("UPnP error 714"), "{error:#}");
    }

    #[test]
    fn play_failure_is_not_fatal() {
        let mock = MockSonos::start(vec![(200, String::new()), (500, fault(701))]);
        set_uri_and_play(&mock.speaker, URL, Format::Aac, "title").unwrap();
    }

    #[test]
    fn volume_prefers_the_group() {
        let mock = MockSonos::start(vec![(200, volume_response("GetGroupVolume", 31))]);
        assert_eq!(get_volume(&mock.speaker).unwrap(), 31);
    }

    fn mute_response(action: &str, muted: bool) -> String {
        format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
             <u:{action}Response xmlns:u=\"urn:x\"><CurrentMute>{}</CurrentMute></u:{action}Response>\
             </s:Body></s:Envelope>",
            u8::from(muted)
        )
    }

    #[test]
    fn group_volume_changes_do_not_snapshot() {
        let mock = MockSonos::start(vec![(200, String::new())]);
        set_group_volume(&mock.speaker, 55).unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].soap_action.as_deref().unwrap().ends_with("#SetGroupVolume\""));
        assert!(requests[0].body.contains("<DesiredVolume>55</DesiredVolume>"));
    }

    #[test]
    fn mute_uses_the_group_and_falls_back() {
        let mock = MockSonos::start(vec![(200, mute_response("GetGroupMute", true))]);
        assert!(get_mute(&mock.speaker).unwrap());

        let mock = MockSonos::start(vec![(500, fault(401)), (200, mute_response("GetMute", false))]);
        assert!(!get_mute(&mock.speaker).unwrap());

        let mock = MockSonos::start(vec![(500, fault(401)), (200, String::new())]);
        set_mute(&mock.speaker, true).unwrap();
        let requests = mock.requests();
        assert!(requests[0].body.contains("<DesiredMute>1</DesiredMute>"));
        assert!(requests[1].soap_action.as_deref().unwrap().ends_with("RenderingControl:1#SetMute\""));
    }

    #[test]
    fn volume_falls_back_to_the_player() {
        let mock = MockSonos::start(vec![(500, fault(401)), (200, volume_response("GetVolume", 23))]);
        assert_eq!(get_volume(&mock.speaker).unwrap(), 23);
        let requests = mock.requests();
        assert!(requests[1].soap_action.as_deref().unwrap().ends_with("RenderingControl:1#GetVolume\""));
    }

    #[test]
    fn set_volume_snapshots_then_sets_the_group() {
        let mock = MockSonos::start(vec![(200, String::new()), (200, String::new())]);
        set_volume(&mock.speaker, 40).unwrap();
        let requests = mock.requests();
        assert!(requests[0].soap_action.as_deref().unwrap().ends_with("#SnapshotGroupVolume\""));
        assert!(requests[1].soap_action.as_deref().unwrap().ends_with("#SetGroupVolume\""));
        assert!(requests[1].body.contains("<DesiredVolume>40</DesiredVolume>"));
    }

    #[test]
    fn set_volume_falls_back_when_the_group_service_is_missing() {
        let mock = MockSonos::start(vec![(500, String::new()), (200, String::new())]);
        set_volume(&mock.speaker, 250).unwrap();
        let requests = mock.requests();
        assert!(requests[1].soap_action.as_deref().unwrap().ends_with("RenderingControl:1#SetVolume\""));
        assert!(requests[1].body.contains("<DesiredVolume>100</DesiredVolume>"));
    }

    #[test]
    fn room_volume_asks_the_player_itself() {
        let mock = MockSonos::start(vec![(200, volume_response("GetVolume", 17)), (200, mute_response("GetMute", true))]);
        assert_eq!(get_room_volume(&mock.speaker).unwrap(), (17, true));
        let mock = MockSonos::start(vec![(200, String::new()), (200, String::new())]);
        set_room_volume(&mock.speaker, 140).unwrap();
        set_room_mute(&mock.speaker, false).unwrap();
        let requests = mock.requests();
        assert!(requests[0].soap_action.as_deref().unwrap().ends_with("RenderingControl:1#SetVolume\""));
        assert!(requests[0].body.contains("<DesiredVolume>100</DesiredVolume>"));
        assert!(requests[1].body.contains("<DesiredMute>0</DesiredMute>"));
    }

    #[test]
    fn reads_the_transport_state() {
        let body = "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
                    <u:GetTransportInfoResponse xmlns:u=\"urn:x\"><CurrentTransportState>STOPPED</CurrentTransportState>\
                    <CurrentTransportStatus>OK</CurrentTransportStatus></u:GetTransportInfoResponse></s:Body></s:Envelope>";
        let mock = MockSonos::start(vec![(200, body.to_string())]);
        assert_eq!(transport_state(&mock.speaker).unwrap(), "STOPPED");
        assert!(mock.requests()[0].soap_action.as_deref().unwrap().ends_with("#GetTransportInfo\""));
    }

    #[test]
    fn reads_the_current_uri() {
        let body = format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
             <u:GetMediaInfoResponse xmlns:u=\"urn:x\"><NrTracks>1</NrTracks>\
             <CurrentURI>x-rincon-mp3radio://{}</CurrentURI></u:GetMediaInfoResponse></s:Body></s:Envelope>",
            strip_scheme(URL)
        );
        let mock = MockSonos::start(vec![(200, body)]);
        let uri = current_uri(&mock.speaker).unwrap().unwrap();
        assert!(uri.ends_with("/stream/0123456789abcdef.aac"));
    }
}
