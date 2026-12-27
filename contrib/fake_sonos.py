#!/usr/bin/env python3
"""A stand-in Sonos player for trying Klinke out without making a sound.

It answers the SOAP actions Klinke uses and, when told to play, fetches
the stream like a speaker would. Everything it is asked to do goes to a log.

Usage: fake_sonos.py PORT NAME LOGFILE [SINK]

`curl http://127.0.0.1:PORT/status` says what it is doing, and
`curl http://127.0.0.1:PORT/stop` makes it stop by itself, as a real speaker
does when its buffer runs dry or someone presses stop on it.
`curl http://127.0.0.1:PORT/slow/800` makes it fetch at most 800 kbit/s, like
a speaker on a weak network; `/slow/0` lifts that again.

With KLINKE_FAKE_BUFFER_MS=478 in the environment it has a start-up buffer of
that size for WAV, and stops 12.7 s after more than that has been skipped, as
the real ones do. That is what a silent `calibrate` measures.

With SINK it also plays what it fetches (WAV only) into that output, through
a 400 ms start-up buffer that it never refills, much like the real thing. Make SINK a null sink and nothing is heard, yet a "microphone" on its
monitor hears the room. That lets `calibrate` run from start to finish:

    pactl load-module module-null-sink sink_name=fakeroom
    pactl load-module module-remap-source source_name=fakemic master=fakeroom.monitor
    fake_sonos.py 14001 Testraum /tmp/fake.log fakeroom
    # then calibrate the room "Testraum" with the microphone "fakemic"
"""
import os, re, struct, subprocess, sys, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT, NAME, LOG = int(sys.argv[1]), sys.argv[2], sys.argv[3]
PLAY_INTO = sys.argv[4] if len(sys.argv) > 4 else None
UUID = f"RINCON_FAKE{PORT}"
state = {"uri": "", "volume": 20, "mute": 0, "playing": False, "bytes": 0, "connections": 0, "first": b"", "kbps": 0, "kind": ""}
lock = threading.Lock()

BUFFER = int(os.environ.get("KLINKE_FAKE_BUFFER_MS", 0)) / 1000   # seconds; 0: never runs dry
STOPS_AFTER_DRY = 12.7

def log(text):
    with open(LOG, "a") as f:
        f.write(f"{time.strftime('%H:%M:%S')} {text}\n")

def fetch(uri, generation):
    # Like a speaker, it connects again when the stream ends while it plays.
    while True:
        fetch_once(uri, generation)
        if not (state["playing"] and state["generation"] == generation):
            break
        time.sleep(0.5)

def fetch_once(uri, generation):
    url = re.sub(r"^x-rincon-mp3radio://", "http://", uri)
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            with lock:
                state["connections"] += 1
            kind = response.headers.get("Content-Type")
            state["kind"] = kind
            log(f"FETCH connected {response.status} {kind}")
            since, fetched = time.monotonic(), 0
            player = None
            held = b""          # the start-up buffer, until playback begins
            started = False
            first = True
            heard, plays_since, dry_since = 0, None, None
            while state["playing"] and state["generation"] == generation:
                chunk = response.read(44 if first else 1920)
                if not chunk:
                    break
                with lock:
                    state["bytes"] += len(chunk)
                    if first:
                        state["first"] = chunk[:64]
                fetched += len(chunk)
                if BUFFER and kind == "audio/wav":
                    # It plays once the buffer is full, and from then on uses
                    # up as much as arrives, so whatever is skipped comes
                    # out of the buffer for good.
                    heard += len(chunk) / (48000 * 4)
                    now = time.monotonic()
                    if plays_since is None:
                        if heard >= BUFFER:
                            plays_since = now
                    elif dry_since is None:
                        if now - plays_since >= heard:
                            dry_since = now
                            log("RAN DRY")
                    elif now - dry_since >= STOPS_AFTER_DRY:
                        state["playing"] = False
                        log("STOPPED BY ITSELF")
                if state["kbps"]:
                    # A weak network: no faster than this on average.
                    time.sleep(max(0.0, since + fetched * 8 / 1000 / state["kbps"] - time.monotonic()))
                else:
                    since, fetched = time.monotonic(), 0
                if first and PLAY_INTO and kind == "audio/wav" and len(chunk) == 44:
                    rate = struct.unpack("<I", chunk[24:28])[0]
                    prebuffer = rate * 4 * 4 // 10   # 0.4 s of 16-bit stereo
                    player = subprocess.Popen(
                        ["paplay", "--raw", f"--rate={rate}", "--format=s16le", "--channels=2", f"--device={PLAY_INTO}",
                         "--client-name=fake-sonos"], stdin=subprocess.PIPE)
                elif player:
                    if not started:
                        held += chunk
                        if len(held) < prebuffer:
                            continue
                        chunk, held, started = held, b"", True
                    player.stdin.write(chunk)
                    player.stdin.flush()
                first = False
            if player:
                player.kill()
    except Exception as e:
        log(f"FETCH ended: {e}")
    log(f"FETCH closed after {state['bytes']} bytes")

def envelope(action, inner=""):
    return (f'<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>'
            f'<u:{action}Response xmlns:u="urn:x">{inner}</u:{action}Response></s:Body></s:Envelope>')

def topology():
    inner = (f'<ZoneGroupState><ZoneGroups><ZoneGroup Coordinator="{UUID}" ID="{UUID}:1">'
             f'<ZoneGroupMember UUID="{UUID}" Location="http://127.0.0.1:{PORT}/xml/device_description.xml" ZoneName="{NAME}"/>'
             f'</ZoneGroup></ZoneGroups></ZoneGroupState>')
    escaped = inner.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace('"', "&quot;")
    return f"<ZoneGroupState>{escaped}</ZoneGroupState>"

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        action = self.headers.get("SOAPACTION", "").strip('"').split("#")[-1]
        value = lambda tag: (re.search(f"<{tag}>(.*?)</{tag}>", body, re.S) or [None, ""])[1]
        inner = ""
        if action == "GetZoneGroupState":
            inner = topology()
        elif action == "SetAVTransportURI":
            uri = value("CurrentURI").replace("&amp;", "&")
            state["uri"] = uri
            log(f"SetAVTransportURI {uri}")
        elif action == "Play":
            state["playing"] = True
            state["generation"] = state.get("generation", 0) + 1
            state["bytes"] = 0
            log("Play")
            threading.Thread(target=fetch, args=(state["uri"], state["generation"]), daemon=True).start()
        elif action == "Stop":
            state["playing"] = False
            log("Stop")
        elif action == "GetMediaInfo":
            inner = f"<NrTracks>1</NrTracks><CurrentURI>{state['uri']}</CurrentURI>"
        elif action == "GetTransportInfo":
            now = "PLAYING" if state["playing"] else "STOPPED"
            inner = f"<CurrentTransportState>{now}</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus>"
        elif action in ("GetGroupVolume", "GetVolume"):
            inner = f"<CurrentVolume>{state['volume']}</CurrentVolume>"
        elif action in ("SetGroupVolume", "SetVolume"):
            state["volume"] = int(value("DesiredVolume"))
            log(f"{action} {state['volume']}")
        elif action in ("GetGroupMute", "GetMute"):
            inner = f"<CurrentMute>{state['mute']}</CurrentMute>"
        elif action in ("SetGroupMute", "SetMute"):
            state["mute"] = int(value("DesiredMute"))
            log(f"{action} {state['mute']}")
        elif action == "SnapshotGroupVolume":
            pass
        else:
            log(f"UNKNOWN {action}")
        data = envelope(action, inner).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/xml")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        # /stop: stop by itself, as a speaker does when its buffer runs dry
        # or someone presses stop on it. Anything else: /status for a test script.
        if self.path == "/stop":
            state["playing"] = False
            log("STOPPED BY ITSELF")
        if self.path.startswith("/slow/"):
            state["kbps"] = int(self.path.rsplit("/", 1)[1] or 0)
            log(f"SLOW {state['kbps']} kbit/s")
        info = f"playing={state['playing']} kind={state['kind']} kbps={state['kbps']} bytes={state['bytes']} connections={state['connections']} volume={state['volume']} mute={state['mute']} first={state['first'][:16].hex()}"
        data = info.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

log(f"fake Sonos {NAME} on port {PORT}")
ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
