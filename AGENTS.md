# AGENTS.md

Klinke is a Rust program that plays PC audio, or one application's audio, on
Sonos speakers. It runs as a background service that offers every Sonos room
as a sound output, with a control panel in a window or the browser, and it can also do
one-off streams from the command line. Chosen players of a Music Assistant
server can be outputs too. It began as a port of the Windows
RoomRelay app (C#/WinUI) and was called "RoomRelay for Linux" until it got a
name of its own; the Sonos protocol handling follows that app's documented
fixes.

The name is German for both an audio jack and a door handle. "Sonos" is kept
out of the name and the command on purpose: it is someone else's trade mark.
It belongs in descriptions ("for Sonos speakers"), which is also what makes
the project findable.

## Build and test

```sh
cargo build
cargo test          # unit tests plus local socket tests; no speakers needed
```

A C linker is required. `nix develop` provides one, plus clippy, rustfmt,
ffmpeg and pactl. `cargo clippy --all-targets` is clean (checked with Rust
1.100); keep it that way. `nix build` builds the package; flakes only see files that
git tracks, so `git add` new files first (or build a copy with `path:`, as
`install.sh` does).

Runtime needs `pactl` 16+ (for `-f json`) and `ffmpeg` with the `pulse` input.
`calibrate` also needs PipeWire's `pw-play`, `pw-record` and `pw-link`.

## Layout

```
src/
  main.rs            CLI (clap), `stream` lifecycle and supervision loop,
                     the small commands (status, open, config, start/stop…)
  speakers.rs        the service: one output per room, start/stop on playback,
                     discovery, settings reload, the Snapshot the panel shows
  panel/
    mod.rs           control panel: routes, JSON API, request guard
    http.rs          one-request-per-connection HTTP for the panel
    client.rs        talking to the running service's panel (status, setup)
    ui.html          the whole page: markup, style, script, both languages
  live.rs            the numbers of the running streams, for the expert view
  tray.rs            the tray icon: menu, mouse wheel, the icon's pixels
  actions.rs         switching the output and setting volumes, for panel and tray
  setup.rs           `setup`: the guided first run
  doctor.rs          `doctor`: checks with fixes; also used by setup and panel
  service.rs         systemd user unit, menu entry, start/stop
  instance.rs        the one-instance lock and the running service's note
  logbuf.rs          the latest log lines, for the panel
  config.rs          settings in ~/.config/klinke/config.toml
  volume.rs          output volume/mute <-> Sonos group volume/mute
  calibrate.rs       `calibrate`: search for a room's largest clean trim
  measure.rs         beeps, pw-record/pw-link capture, delay analysis
  format.rs          aac / mp3 / wav: content types, ffmpeg arguments, bitrates
  net.rs             local address selection
  server.rs          HTTP/1.0 server, several streams on one port, fan-out (Broadcast)
  audio/
    routing.rs       pactl: null sinks, default output, moving streams, events
    encoder.rs       ffmpeg child process (pulse input -> encoded stdout)
    framing.rs       cuts encoder output at ADTS-frame / sample-frame boundaries
    trim.rs          per-connection skip of the Sonos start-up buffer (delay)
    tone.rs          the test sound
  ma/                Music Assistant (see "Things that matter")
    api.rs           its HTTP API: players, volume, play an input, approve it
    players.rs       one output and state machine per chosen player, the poller
    source.rs        the Sendspin connection that delivers an output's sound
    noise.rs         that connection's encryption and our inputs' identities
    clock.rs         that protocol's time filter
  sonos/
    ssdp.rs          discovery and device descriptions
    topology.rs      ZoneGroupState -> rooms and group coordinators
    control.rs       SOAP: SetAVTransportURI, Play, Stop, GetMediaInfo, volume
    mock.rs          scripted fake player for tests
assets/klinke.svg application icon, embedded in the binary
contrib/
  fake_sonos.py      a stand-in speaker that makes no sound (see "Testing")
packaging/
  build-release.sh   static binary, tarball, .deb and .rpm for one architecture
  debian/            postinst and postrm of the .deb (AppArmor)
  try-in-containers.sh  tries those in fresh containers of several distributions
  klinke.service  the systemd user unit the packages install
  io.github.mcdax.klinke.desktop  the menu entry the packages install
  io.github.mcdax.klinke.metainfo.xml  the description for software centres
.github/workflows/   ci.yml (tests), release.yml (a v* tag builds the release)
install.sh           download the release (or build from a checkout), run setup
```

## Things that matter

- **The recording is pinned (`encoder::pinned`).** ffmpeg records
  `<sink>.monitor` with `PULSE_PROP=node.dont-move=true`. Without it,
  PipeWire treats a recording of the default output's monitor as following
  the default: switching the desktop to the headset moved Klinke's recording
  to the headset's monitor, so the room played on until it was released
  15 s later for want of streams. Measured with a microphone, fixed and
  measured again.
- **Virtual sink instead of muting.** Audio is routed into a null sink and
  its `.monitor` is recorded. An idle null sink still produces real-time
  silence, so the stream needs no separate pacing. `stream` calls its sink
  `klinke`; `VirtualSink` restores everything in `Drop`.
  `remove_leftovers()` runs before every start, and `klinke restore`
  cleans up after a SIGKILL.
- **One instance at a time.** `stream`, `speakers`, `calibrate` and `restore`
  take a `flock` on `$XDG_RUNTIME_DIR/klinke.lock` (`instance.rs`). Without
  it a second instance mistook the running one's sink for a leftover and
  unloaded it. Leftovers are null sinks named `klinke` or `klinke-*`.
  The service also writes `klinke.json` next to the lock, with its pid and
  the panel's URL; `status`, `open` and `setup` find it through that.
- **Children get their own process group** (`process_group(0)` on ffmpeg,
  pactl, pw-record, pw-play). Ctrl+C in a terminal goes to the whole
  foreground group; before this, `pactl subscribe` died from the same signal
  and the service took that for a lost sound server and exited with an error,
  without stopping the speakers. The systemd unit uses `KillMode=mixed` for
  the same reason. Klinke stops its children itself.
- **Sink volume is kept out of the recording.** pipewire-pulse null sinks
  default to `monitor.channel-volumes=true`, which applies the sink volume to
  the monitor (measured: 20% gives -42 dB). `OutputSink` sets it to `false`,
  and `VolumeLink` forwards volume/mute to the Sonos group volume/mute
  instead. The link uses `SnapshotGroupVolume` once, then `SetGroupVolume` per
  change. It polls the Sonos every 3 s to pick up changes made in its app.
  Values it writes itself come back as change events and are no-ops.
  - `sink_properties` needs the whole value in single quotes:
    `sink_properties='device.description="Küche (Sonos)" monitor.channel-volumes=false'`.
    Otherwise everything after the first space is lost.
  - With a ceiling (`volume.max`, per room `max_volume`) the output's 0–100 %
    maps onto Sonos 0–max. Several slider positions then stand for one Sonos
    volume, so the link remembers the speaker's volume separately from the
    slider's and only sends when the Sonos volume really changes.
- **The service (`speakers.rs`).** One null sink per *zone*, meaning an
  individual room (`topology::zones`), not per group.
  - **One loop, one channel.** Everything that wakes the loop arrives as a
    `Msg`: sound events, the end of `pactl subscribe`, discovery results and
    commands from the panel. The loop owns the outputs and sessions; the
    panel only reads the published `Snapshot` and sends `Command`s.
    SOAP calls in the loop block it, so keep their timeouts short.
  - **Names:** sink names are stable ASCII slugs (`klinke-kueche`)
    because the desktop remembers its default output by name.
  - **Starting goes by sound, not by streams.** When the sink has an uncorked
    sink-input, the room only starts *listening* (`State::Listening`): the
    encoder runs and its reader marks every chunk that is not silence
    (`trim::is_quiet`, `Broadcast::last_sound`). The speaker is claimed at the
    first sound. Before this, a stream that stays open and silent for ever
    (`speech-dispatcher-dummy` is on most desktops) took the speaker at login
    and held it for good; and once the speaker had stopped, nothing brought it
    back. Listening costs one ffmpeg per room with an open stream: about 1 %
    of a core for WAV, 2.5 % for AAC. MP3 frames do not show silence, so MP3
    counts as sound all the time and behaves as before.
  - `pactl subscribe` events wake the loop, and there is a 5 s refresh as a
    fallback. Sink volumes are only forwarded from a just-read listing, so a
    stale value is never pushed.
  - **The test sound** begins with silence so that the speaker is connected
    for its first note; `claim_until` lets it take the speaker without sound.
  - **Who plays:** at start the zone's current group is looked up and its
    coordinator plays.
  - **Releasing:** after `outputs.idle_seconds` of silence, plus the delay the
    speaker is still behind (the untrimmed delay until the trim has happened),
    so the end of a short sound is not cut off. With a stream still open the
    room goes back to listening; with none, to idle.
  - **A speaker that stopped by itself** (still our URL, transport state
    `STOPPED`, sound on the output) is started again, once: a trimmed buffer
    runs dry in the end, because the PC's clock and the speaker's differ.
    Seen on real hardware: WAV with a calibrated 275 ms trim stopped after 21
    minutes. A person pressing stop looks the same, so a second stop within a
    minute is taken as meant, and the room is left alone until the output has
    been silent and something new plays (`RoomOutput::revive`).
  - **A speaker that stopped right after the start** (within `EARLY_STOP`,
    3 min, of the session's start) ran out of buffer: the trim was too deep
    for that model. Seen on a Beam: 300 down to 150 ms stopped after
    ~17-28 s every time, 100 ms played on; starting from 300 ms the service
    found 100 ms by itself in about two minutes. `RoomOutput::back_off` lowers the trim by
    `Format::trim_step` (50 ms WAV, 250 ms AAC), switches to a new session
    without stopping the speaker, and leaves the value in
    `RoomOutput::lowered`, which `claim` uses at once. The service then saves
    it as the room's trim (`Daemon::save_lowered`, with the `balanced` margin
    added back so `Config::trim` gives the lowered value) and changes its
    own settings the same way, so the save restarts nothing. Only the room's
    own or the built-in trim is lowered, never `--trim` or `latency.trim_ms`;
    it never goes up again by itself. `BACKOFF_LIMIT` (6) steps in a row,
    until a session lasts past `EARLY_STOP` or the playback ends; after that
    the old start-once rule applies. The panel shows notice `trim-lowered`
    for an hour.
  - **Unless the PC dropped sound.** PipeWire skips time when it is not
    scheduled soon enough, and the speaker never refills its buffer, so what
    is missing drains it as a deep trim does. Seen on a busy PC without
    realtime priority for PipeWire: WAV stopped after 48-81 s, and a good
    275 ms trim went down to 125 ms for nothing. `server::Pace` compares the
    recorded sound with the time gone by; its smallest lag so far is the
    zero point, so late delivery evens out and only a loss stays.
    `Session::starved` takes the loss since the session's start, read when
    the speaker went away and again at the decision. From one trim step on,
    `RoomOutput::start_over` starts a new session with the same trim. It
    counts towards `BACKOFF_LIMIT` too. The panel shows notice `pc-dropouts`
    for an hour.
  - **Released state:** when the speaker switches to another source it goes
    to `Released`, so an output that is still playing does not grab it back at
    once. Three seconds of silence end that; the next sound may claim the
    speaker again.
  - **Discovery** runs in its own thread: at start, every
    `outputs.rescan_minutes`, every 15 s while nothing has answered, and on
    request. A room that does not answer keeps its output for three searches;
    an empty result (network down) changes nothing.
  - **Sound server gone:** when `pactl subscribe` ends, the outputs are
    forgotten, not unloaded (`OutputSink::forget`): module numbers mean
    something else in a restarted server. The loop then waits for the server,
    removes leftovers and creates the outputs again.
  - **Server:** binds 0.0.0.0 (or `network.address`), one port, a random path
    per session.
- **Settings (`config.rs`).** `config.toml` is written by Klinke with a
  comment for every option (`Config::to_toml`), and read with `toml`/serde,
  unknown keys refused. A file that does not parse is never overwritten
  silently: the defaults apply, the reason is shown (log, panel, `doctor`),
  and a save keeps the broken file as `config.toml.broken`.
  - Adding an option: the struct field with its default, `validate`, the
    commented line in `to_toml`, the panel's `schema()` and both languages in
    `ui.html`, and the README table. The round-trip test catches a missing
    `to_toml` line.
  - **Reload:** the service compares the file's mtime and size every 2 s, and
    the panel hands new settings over directly (`Shared::apply`). Only rooms
    whose stream depends on what changed are restarted (`stream_settings`).
    A changed panel port restarts the process in place (`exec`), so systemd
    notices nothing.
  - **Command-line options** on `speakers` (`--format`, `--trim`…) apply
    until the settings are changed; saving from the panel saves what it
    shows, those options included.
- **Control panel (`panel/`).** Listens on 127.0.0.1. Requests must name the
  host as `127.0.0.1` or `localhost` (DNS rebinding), must not carry a foreign
  `Origin` or `Sec-Fetch-Site`, and need `Content-Type: application/json` to
  change anything (plain cross-site forms cannot send it). Keep new routes
  behind `guard`.
  - The page is one file with inline style and script, no external resources
    (the CSP allows nothing else), so it works offline.
  - Room names come from the network: the page builds DOM nodes with text,
    never markup.
  - **The page is built again every 1.5 s and compared** (`update`, `match`):
    only what differs is changed in place, so focus, open folds and a slider
    being dragged survive. What can move or come and go needs a `data-key`.
    Values just set win over the service's for a moment (`hold`), and writes of
    one value go out one after another (`send`).
  - **`GET /api/live`** (`live.rs`) has the running streams' numbers, apart from
    the snapshot because they change all the time; the page asks once a second,
    only while the expert values are open. Estimates are marked ≈. The stream's
    path is what keeps strangers out, so it is in neither.
  - **Players of the same name** get a `label` that tells them apart
    (`ma::players::label`). `missing` ones go to the end of the list.
  - **A volume slider's reach differs:** a Sonos room's in the panel moves that
    room only, the output's in the desktop the whole group, and a Music
    Assistant group's always the group.
  - The service words notices and checks in English and gives each a code;
    `ui.html` has the German wording per code.
  - Room volumes in the panel are per room (`RenderingControl` on the room's
    own player), read every 2 s only while the panel is open.
- **Music Assistant players (`ma/`).** Each chosen player gets a null sink
  like a room's and an *input* of its own at the server: a Sendspin client
  with the role `source@v1`. The API then has the player select that input
  (`players/cmd/select_source`). Such inputs exist since Music Assistant
  2.11.0. Nothing connects to the PC, so there is no firewall to open.
  - **Delay:** 1143–1151 ms from the PC to a virtual player's play-out time,
    half a second of buffer on either side. Jumps of 4–17 ms in the first
    seconds of a stream come from Music Assistant; a plain Python source shows
    them too.
  - **Identity:** all inputs' keys derive from `music-assistant.key` next to
    the settings (mode 0600) and the player's id. With another secret Music
    Assistant sees new devices. A new input waits to be approved; the token's
    owner may do that, and `Api::approve_input` does. It answers the setup
    with "connect without pairing" and "do not start by itself".
  - **The loop never waits for the API,** which can take seconds. Each output
    has a `Worker` that does its calls in order, one poller reads the players
    (3 s while one plays, else 20 s), and answers come back as a `Msg`.
  - **Volume** goes through the same `VolumeLink` as a room's, against the
    state in `Level`. What is read within 4 s of a change of ours is ignored,
    since it may be older. Groups have their own commands (`group_volume`).
  - **A stop and a shutdown look alike.** Music Assistant ends the streams
    before it closes the connections. A stop is taken as a person's and leads
    to `Released`; if the connection is lost within `SHUTDOWN_GRACE` (15 s) of
    it, it was a shutdown, and the output plays on once the server is back.
  - **The token never leaves the service:** the panel's API hands out a
    placeholder instead (`TOKEN_KEPT`) and takes it back as "unchanged". The
    settings file is written with mode 0600.
  - **Problems have codes** (`api::Problem`: `no-token`, `token`, `rights`,
    `unreachable`, `other`), worded in German in `ui.html`.
  - `snow` and `tungstenite` are set up without C code and TLS, for the static
    build; that is why `https://` addresses are refused.
- **Calibration from the panel** runs in a thread of the service, with the
  service's stream server (its port is the one the firewall lets through).
  The room's output is parked in `State::Calibrating` meanwhile.
- **Measured delay is ~250 ms in speaker mode** versus ~215 ms in `stream`.
  The first, untrimmed beep is also later (545–560 vs 515–525 ms). It is not
  the PipeWire quantum (`pw-top` shows 256) and not the capture path
  (`pw-record` gave the same ±10 ms). It may partly be the measurement: which
  node drives the graph changes the microphone path's buffering.
- **Delay is trimmed (`audio/trim.rs`).** A Sonos fills a start-up buffer
  before it plays (about 0.4 s for WAV, about 7 s for AAC radio) and never
  refills it afterwards. Skipping audio once it plays lowers the delay for the
  whole connection.
  - Trimming starts after it is sure to be playing: 1.5 s for WAV, 9 s for
    AAC. Trimming earlier only makes it wait longer.
  - Silence is skipped first: PCM below -54 dBFS, AAC frames of 32 bytes or
    less (the encoder writes 13-byte silent frames). After a grace period
    (`latency.silence_wait_seconds`, 3 s) it cuts anyway, with 5 ms fades for
    PCM.
  - The trim is per connection, so a reconnect is trimmed again.
  - The defaults are nothing (WAV) and 6.5 s (AAC). MP3 is not trimmed. WAV
    had 300 ms until a Beam and a Play:1 turned out to stop at 169 ms. Any
    value that helps a One is too much for them, so a WAV room is not trimmed
    until it has been measured, which happens by itself.
  - Whatever plays before the speaker has connected is lost, which is why the
    test sound starts with four seconds of silence.
- **Measured delays** (Sonos One stereo pair, microphone in the room):

  | Format | Untrimmed | Trimmed |
  |---|---|---|
  | WAV | 525 ms | 212 ms (300 ms skipped) |
  | WAV, 350 ms skipped | | 166 ms, clean for 2.5 min |
  | WAV, 400 ms skipped | | drops out |
  | AAC | 7.1 s | 0.58 s (6.5 s skipped) |
  | AAC, 6.7 s skipped | | 0.39 s |

  - Start-up buffers differ by model. Longest trim that kept playing / first
    that made the speaker stop, WAV, found silently: One pair 469 / 488 ms,
    Beam 150 / 169 ms, Play:1 150 / 169 ms. A second run days later gave the
    same limits.
  - 24-bit WAV changed almost nothing (489 ms), so the buffer is sized by
    time, not bytes.
  - 5 ms capture blocks gained about 10–15 ms over 20 ms blocks.
  - `GetPositionInfo` RelTime cannot calibrate the trim: it starts counting
    about 0.1 s after connecting, long before anything is audible.
  - Nothing here was measured for longer than a few minutes. The PC's and the
    speaker's clocks drift apart, so a session of hours may eat a trimmed
    buffer; that is untested.
- **Sample rate** is a setting (44100 or 48000) and travels with `Encoding`
  to the null sink, ffmpeg, the WAV header and the trimmer. `measure.rs`
  always works at 48 kHz; PipeWire converts.
- **Moving streams.** Whole-system mode sets the default sink, then moves only
  the streams that stayed pinned elsewhere. Each stream is considered once
  (`seen`), so a stream the user moves back to the local speakers on purpose
  stays there. Streams are matched by `application.name`,
  `application.process.binary` and the Flatpak `app_id`, never by PID: inside
  a sandbox the PID is the sandbox's own.
- **Only the group coordinator accepts transport commands.** `--ip` still
  consults the topology to find it.
- **Home-theater satellites are `<Satellite>` elements** nested inside the
  soundbar's `ZoneGroupMember`. They answer discovery, so they must count as
  part of the room, or `scan` lists them as separate rooms.
- **Sonos HTTP quirks:**
  - responses are HTTP/1.0 with no chunked encoding;
  - `x-rincon-mp3radio://` is used for AAC and MP3 but never for WAV (UPnP
    error 714);
  - ICY headers are sent only for compressed formats;
  - every WAV connection gets its own 44-byte header with `0xFFFFFFFF` sizes;
  - `Range` requests on WAV get 416.
- **Late joiners.** Sonos may connect at any time, so `Framer` only publishes
  whole ADTS frames (AAC) or whole 4-byte sample frames (WAV).
- **Slow listeners.** A full queue drops the listener, which then reconnects.
  Audio is never skipped for a listener that stays, because a gap corrupts PCM.
- **Falling behind, and the AAC fallback.** Each connection measures how far
  it is behind the live sound: bytes published since it subscribed
  (`Broadcast::subscribe_counted`, counted under the subscribers' lock) minus
  bytes it has taken from its queue. The socket's send buffer is set to
  16 KiB (Linux makes it 32, ~170 ms of WAV); otherwise the kernel
  autotunes it to megabytes and a lagging connection looks healthy. Crossing
  `server::BEHIND` (200 ms), a write timeout or a dropped queue counts one
  stall per stream (`StreamServer::stalls`), and every further second behind
  counts another; once the connection has caught up (50 ms) it starts from
  the bottom again. Bytes count as taken only once written: counting them
  when pulled into the batch hid up to a batch (333 ms) and made the lag
  swing. A trimmed WAV buffer holds little more than 200 ms, so a stall is
  roughly one audible hiccup. Three stalls within ten minutes on a WAV
  session, or one connection 2.2 s behind, make the room fall back to AAC
  (`RoomOutput::fall_back`): the speaker is pointed at a new AAC stream without
  being stopped. Speakers open a second connection at start and close it at
  once; that ends in an ordinary write error, which is not a stall.
- **Back to WAV (`speakers::Fallback`, `probe.rs`).** While on AAC nothing
  can be learnt from the stream: it needs a sixth of WAV's bandwidth. So after
  `FALLBACK_RETRY` (5 min, doubled per further fallback up to 40 min; reset
  once a WAV session is 30 min old with no stall in its last 10 min, on
  changed encoding settings and on restart) the network is checked every minute: three
  seconds of 1400-byte pings at 1.25 times WAV's rate, through an
  unprivileged ping socket, in a thread. At most 2 % lost or later than
  100 ms passes. Sonos refuses unsolicited POST bodies on port 1400 (405/500
  without reading), so pings are the one thing it takes at any rate. A Sonos
  One answered 514 of 514 on this network. The switch waits for 700 ms
  without sound on the output (between songs), or 5 min at most. A room that
  is not playing when the wait is over simply starts the next sound with WAV,
  without a check. No ping socket (`ping_group_range`), an IPv6 speaker or a
  failed thread: WAV is tried without a check. The probe only says the
  network has room; the stall count still decides. Debug builds read the first
  wait from `KLINKE_FALLBACK_RETRY_SECONDS`;
  `KLINKE_PROBE_IP=… cargo test real_speaker -- --ignored --nocapture` checks
  a real speaker.
- **Stopping.** Stop is only sent if the speaker still plays our URL. Someone
  may have picked another source, and stopping that would be rude. It uses a
  short timeout, so an unreachable speaker cannot block the exit.
- **Group volume.** Group volume uses `GroupRenderingControl`
  (`SnapshotGroupVolume`, then `SetGroupVolume`) and falls back to
  `RenderingControl` for players without it.
- **Formats.** Check `ConnectionManager#GetProtocolInfo` on a real speaker
  before adding a format; Sonos accepts SetAVTransportURI for types it cannot
  decode and only fails once it reads the stream.
- **The service file** is written by `klinke install` (`service.rs`) with
  the path Klinke was started by, preferring a stable link on the PATH
  (`~/.nix-profile/bin/klinke`) over the real file. Its PATH is the
  directories where ffmpeg, pactl and the other tools were found at install
  time, plus the usual system ones; not the installing shell's whole PATH,
  which is full of things that belong to that session.

- **The tray icon (`tray.rs`)** is registered by the service itself over
  D-Bus (`ksni`, pure Rust), so it needs neither the window nor GTK.
  - Callbacks run inside the desktop's call: they only send an event to the
    tray's thread, which does the work. `Handle::update` inside a callback
    panics.
  - The service may start before the desktop does. `assume_sni_available`
    waits for a tray to appear; only without a session bus is it tried again
    every minute.
  - The service does not have the session's display, language or `PATH`. As
    the systemd unit it asks `systemctl --user show-environment`, and opens
    the window in a unit of its own (`systemd-run`): anything it started
    itself would end with the service.
  - Desktops send different things for the wheel (`Wheel`): Qt ones 120 a
    notch, positive upwards; the others 1 a notch, positive downwards.
  - In menus `_` marks a letter, so names have it doubled; tooltips may
    contain markup, so names are escaped there.
  - To try it without a desktop, anything that owns
    `org.kde.StatusNotifierWatcher` on the bus will do; `busctl --user call`
    then clicks and scrolls.

## The window and the Flatpak

- **`window/` is a program of its own**, `klinke-window`: a GTK window around
  the control panel's page. GTK and WebKit stay out of the main program,
  which has to remain a static binary. It is not part of the root package:
  run cargo and clippy in `window/` as well (`nix develop .#window` has the
  libraries).
- **`klinke open` prefers it** when it lies next to `klinke` or on `PATH`, and
  falls back to the browser when it is missing or ends before it has said
  `open` on its standard output (no GTK, no display). WebKit gives up only
  after two seconds or so where its sandbox is not allowed, as Ubuntu does
  with programs from Nix, so a fixed waiting time will not do. The window never owns the service: closing it leaves the
  sound playing.
- **Only the panel is shown in it.** Links to anywhere else go to the
  browser. `confirm()` in the page becomes a dialog of the desktop, headed by
  the text up to the first question mark. The window's background colours
  repeat the page's `--panel`; change both.
- **In a Flatpak** (`instance::in_flatpak`) there is no systemd, and every
  `flatpak run` has its own process ids. Stopping goes through the panel, and
  starting at login through the Background portal (`klinke-window
  --autostart on|off`); the portal cannot be asked for the current state, so
  a file `autostart` next to the settings notes what was agreed.
- **The tray icon** needs `--talk-name=org.kde.StatusNotifierWatcher`, and no
  name of its own on the bus (`disable_dbus_name`).
- **`--device=all` is needed.** Without it PipeWire refuses to change the
  default output, to move streams and to set volumes.

- **The Nix package** (`flake.nix`) puts both programs next to each other;
  `#without-window` is the service alone, which `install.sh` builds. Outside
  NixOS, Nix programs do not find the graphics drivers; WebKit then draws in
  software, which is enough for this page (tested with an Intel GPU under
  Wayland). No need to bring drivers along.
- **Menu entries.** On Wayland a window's icon is looked up by the
  application's id, `io.github.mcdax.klinke.desktop`. In the packages that is
  the menu entry itself. The Nix package has a hidden one, as `klinke install`
  writes the visible one (`klinke.desktop`) there.

## Releases and packages

- **A release is a tag.** Set `version` in `Cargo.toml`, tag `vX.Y.Z` and push
  the tag. `release.yml` checks that the two agree, runs
  `packaging/build-release.sh` for x86-64 and ARM64, and publishes the
  tarballs with checksums, the `.deb`s, the `.rpm`s and `install.sh`.
- **The program is linked statically against musl**, so one binary runs on
  every distribution. That works because no dependency brings C code or TLS;
  keep it that way, or the release build has to change. `build-release.sh`
  refuses a binary that turns out dynamic.
- **`install.sh` has two modes.** Piped from curl, or with `--download`, it
  fetches the release for the machine, checks the checksum and installs into
  `~/.local/bin`. Inside a checkout it builds with cargo, or with Nix where
  there is no C linker. `KLINKE_DOWNLOAD_BASE` points it at another place
  to download from, which is how it is tested (see "Testing").
- **The window is in the packages only**, linked against the distribution's
  GTK and WebKit, so it is built on the oldest Ubuntu that has them (24.04).
  Its libraries are recommended, not required: older distributions can still
  install the package and get the browser. For the `.rpm` that takes
  `auto-req = "disabled"`.
- **AppArmor in the `.deb`.** Ubuntu 24.04 stops WebKit's sandbox for a
  program without a profile of its own, and the browser would open instead.
  `packaging/debian/postinst` writes one where AppArmor is new enough to read
  it, `postrm` takes it away. Containers do not show this; it takes a virtual
  machine with a stock Ubuntu (26.04 no longer needs it).
- **Packages** install `/usr/bin/klinke`, the user unit in
  `/usr/lib/systemd/user` and the menu entry. `klinke install` then enables
  the packaged unit instead of writing its own (`service::packaged`); a test
  keeps `packaging/` and what `service.rs` writes in step. Dependencies are
  the programs Klinke calls: `ffmpeg, pulseaudio-utils` for Debian, and by
  file (`/usr/bin/ffmpeg`, `/usr/bin/pactl`) for RPM, so that Fedora's
  `ffmpeg-free` will do.
- The package metadata is in `Cargo.toml` (`cargo-deb`,
  `cargo-generate-rpm`). The repository's address appears in `Cargo.toml`,
  `install.sh` and the README; change all three if it moves.

## Calibration

- **Choosing the trim** (`Config::trim`): an explicit `--trim` wins, then the
  `stable` mode (none), then `latency.trim_ms`, then the room's own value for
  the coordinator's room name, then `Format::default_trim`. The `balanced`
  mode takes `Format::balanced_margin` off the last two.
- **Two ways:** `silently` (WAV, no microphone, the default) and `by_ear`
  (beeps and a microphone; the only way for AAC). `calibrate` picks one from
  `Job.mic` and the format.
- **Silently:** the stream carries ±1 LSB noise, because a digital zero could
  be treated as silence somewhere. After skipping too much the speaker reports
  `STOPPED` about 12.7 s later; until then nothing in UPnP tells. `search`
  bisects 0–600 ms down to 20 ms and tries the lowest failure again, since one
  hiccup of the network looks the same as a limit. A trial in which this PC
  was 20 ms or more late with the noise does not count and is repeated.
  - It saves the limit less `SILENT_SAFETY` (200 ms). On the One pair the
    sound suffered from 375 ms on and the speaker stopped at 488 ms. **That
    distance was heard on the One pair only**; on other models it is assumed.
  - The untrimmed delay is taken as limit + `BEYOND_BUFFER` (50 ms), from the
    One's 525 ms; on a Beam or Play:1 (200 ms) nobody has checked it with a
    microphone. It is only shown, never used to choose a trim.
  - AAC gave no usable signal this way: a dry speaker did not stop reliably.
- **By itself:** `measure_by_itself` in `speakers.rs` starts a silent run
  three seconds after a WAV session was released, if the coordinator has no
  trim of its own and still has our stream selected. Sound on any of the
  room's outputs ends it at once. A run that was cut short is tried again
  after the next use, a failed one not before a restart.
- **Trials:** each trial is a new stream path and `SetAVTransportURI`, so the
  speaker connects fresh and the trim applies to a full start-up buffer.
- **Waiting:** before beeping it waits for settle + trim + 2 s, because
  skipping live silence takes as long as the silence.
- **Clean (by ear):** all 8 beeps were heard and their delays spread by at most
  20 ms.
- **Detection:** the delay comes from the clearly detected beeps. Then each
  beep is looked for where it should be, and it counts if it is 6x above the
  noise floor, however quiet it is next to the others. A person moving in the
  room changes the stereo pair's interference; with a global threshold, quiet
  beeps used to look like dropouts. A real dropout shows up as a missing beep
  *and* a timing shift, because the speaker rebuffers.
- **Saving:** it saves `min(last clean, first failure − safety)`, with safety
  100 ms for WAV and 200 ms for AAC, after one midpoint check. Taking the
  margin from the last clean step instead made AAC (250 ms steps) more
  cautious than the default.
- **Ending:** however it ends (done, error, Ctrl+C, cancelled from the
  panel), `Cleanup` stops the speaker and withdraws the stream.
- **Results** (Sonos One pair):
  - WAV by ear: clean up to 350, fails at 375, saves 275. Silently: 469, saves
    269.
  - AAC: untrimmed 7.08 s, clean up to 6708, fails at 6833, saves 6633
    (about 450 ms delay).

## Testing

### Without speakers, without sound

`contrib/fake_sonos.py PORT NAME LOGFILE` is a stand-in player. It answers the
SOAP actions Klinke uses, fetches the stream when told to play, and logs
what it was asked to do. A debug build takes its rooms from
`KLINKE_FAKE_ZONES` instead of searching:

```sh
python3 contrib/fake_sonos.py 14001 Testraum /tmp/fake.log &
export XDG_CONFIG_HOME=/tmp/klinke-test        # keep the real settings out of it
KLINKE_FAKE_ZONES="Testraum=127.0.0.1:14001" cargo run -- speakers -v
# in another terminal: play into the room's output; a null sink makes no sound
paplay --device=klinke-testraum some.wav
klinke status          # the room is "playing"; /tmp/fake.log shows Play, volume, Stop
curl http://127.0.0.1:14001/status
```

This covers starting on sound, the fetch, the volume link (change the sink's
volume with `pactl set-sink-volume`), release on silence, the test sound,
live settings changes and shutdown. `curl http://127.0.0.1:14001/stop` makes
the stand-in stop by itself, to see it started again. `curl http://127.0.0.1:14001/slow/800`
makes it fetch at 800 kbit/s, less than WAV needs: within about ten seconds
the room falls back to AAC (`/status` shows `kind=audio/aac`); `/slow/0`
and `KLINKE_FALLBACK_RETRY_SECONDS=20` bring it back to WAV within a minute
(the stand-in is on 127.0.0.1, so the ping check always passes). The stand-in
connects again when a stream ends while it plays, as a speaker does. The panel is at the
URL the service prints; it can be driven headlessly with any Chromium.

To run such a test instance next to a Klinke that is really in use, keep
it out of the real one's way: its own lock (`XDG_RUNTIME_DIR` somewhere else,
with `PULSE_SERVER=unix:/run/user/$UID/pulse/native` so the sound server is
still found), its own ports (`network.port`, `panel.port` in its settings),
and `KLINKE_KEEP_LEFTOVERS=1`, without which it would take the real one's
outputs for leftovers and remove them. Both variables only work in debug
builds.

A one-off stream can be checked alone with `stream --serve-only --app NAME`
and a tone played into the `klinke` sink, then fetching the printed URL.

### Against a Music Assistant

Use a separate one, not the one in the living room:
`docker run ghcr.io/music-assistant/server:2.11.2`, with a user and a token
made in its web page. `aiosendspin`, which its image contains, makes a virtual
player in a few lines of Python: `SendspinClient` with `Roles.PLAYER`, noting
`compute_play_time` of what it receives. It has to answer volume commands with
`send_player_state`, as a real player does, or every change seems to be undone.
Run it outside the server's container, so that it survives a restart of the
server. Worth trying after a change: test sound, volume and mute, a group, a
stop in Music Assistant (the output lets go), and a restart of the server while
playing (it plays on by itself).

`KLINKE_MA=host KLINKE_MA_TOKEN=… KLINKE_MA_PLAYER=… KLINKE_MA_SECONDS=30 cargo
test live -- --ignored --nocapture` drives the connection alone.

### The release and the installer

`packaging/build-release.sh x86_64-unknown-linux-musl dist` builds everything
a release has, on any machine with rustup (a `rust` container will do).
`packaging/try-in-containers.sh` then tries the result without publishing
it, in fresh Alpine, Ubuntu, Debian, Fedora, openSUSE and Arch containers:
the static program starts, the packages install with what they depend on,
and the installer, pointed at a local server with `KLINKE_DOWNLOAD_BASE`,
installs the real download and refuses a tampered one. Its header says how
to run it.

### Against real hardware

`klinke scan`, `klinke doctor` and `klinke volume -r ROOM` (without a
level) only read. So does the service while nothing plays to its outputs,
apart from adding the outputs to the desktop. Anything that plays makes sound
in a room: `stream`, playing to a room's output, the panel's "Send it here",
test sound and volume sliders, and `calibrate --mic` (which beeps for
minutes). `calibrate` without a microphone makes no sound but takes the
speaker from whatever it was playing.
`contrib/fake_sonos.py` with `KLINKE_FAKE_BUFFER_MS=478` stands in for a
speaker whose buffer runs dry, for trying the measurement without one.
`stream` without `--app`, `--source` or `--keep-local` also changes the
desktop's default output for as long as it runs.

To measure delay acoustically:
1. Play irregularly spaced short 2 kHz beeps straight into the `klinke`
   sink (`pw-play --target klinke`).
2. Record two channels with `pw-record --target 0`, and use `pw-link` to
   connect `klinke:monitor_FL` and the microphone's capture port to them.
   Both channels then share one PipeWire clock.
3. Band-pass both channels at 2 kHz and match beep onsets.

The beep level at the microphone varies with position (a stereo pair causes
comb filtering), so detect onsets relative to each beep, not against a global
threshold.
