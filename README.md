# Klinke

Play what your Linux PC plays on your Sonos speakers.

Every Sonos room shows up as a sound output of the PC, such as
"Kitchen (Sonos)". Pick one in your sound settings like any other speaker, and
the volume keys control it. Klinke runs in the background and comes with
a control panel for the rooms, the delay and every other setting. It opens
in a window of its own or in the browser, depending on how you install Klinke.

If you run [Music Assistant](https://www.music-assistant.io), its players can
be outputs too, with a longer delay: voice assistants, for example, and groups.
See [Music Assistant players](#music-assistant-players).

It is quick: the sound reaches the room about a quarter of a second after
the PC plays it, soon enough for videos. The other ways to get a Linux PC's sound onto Sonos measured twice that or more;
see [Compared with other ways](#compared-with-other-ways).

## Quick start

**1. Install.** One line, on any distribution, without root and without a
compiler:

```sh
curl -fsSL https://github.com/mcdax/klinke/releases/latest/download/install.sh | sh
```

The setup that follows finds your speakers and starts Klinke in the
background. Press Enter to take its suggestions.

**2. Open the control panel:** <http://127.0.0.1:8008>

It is also behind "Klinke" in your application menu, and `klinke open` in a
terminal.

**3. Play.** Click "Send it here" on a room, then play anything on the PC. Or
pick the room, such as "Kitchen (Sonos)", as the output in your desktop's sound
settings.

![The control panel: the PC's sound is plugged into a room](docs/panel.png)

*Klinke* is German for an audio jack, and for a door handle: it plugs your PC
into a room. It began as a Linux counterpart to the Windows
[RoomRelay](https://github.com/guicn555/RoomRelay) app. It is an independent
project, not affiliated with Sonos.

## Install

The line above works on x86-64 and ARM64. It downloads the latest release,
checks it against its checksum, puts `klinke` into `~/.local/bin` and starts
the setup. The setup

1. checks that the PC has what it needs (PipeWire or PulseAudio, ffmpeg) and
   offers to install what is missing,
2. finds your Sonos rooms and asks which ones should become outputs,
3. asks whether the shortest delay or robustness matters more,
4. opens the firewall for the speakers if one is on (it shows the command and
   asks first),
5. starts Klinke in the background, now and at every login, and adds it to
   the application menu.

At the end it tells you where the control panel is and offers to open it.

Other ways to install. Afterwards run `klinke setup` once, or, with a
package, just click "Klinke" in the application menu: it starts with every
room as an output and opens the control panel.

| | |
|---|---|
| Debian, Ubuntu, Mint | download the `.deb` from the [releases](https://github.com/mcdax/klinke/releases/latest), then `sudo apt install ./klinke_*.deb` |
| Fedora, openSUSE | download the `.rpm`, then `sudo dnf install ./klinke-*.rpm` (or `zypper install`) |
| Nix | `nix profile add github:mcdax/klinke` (on NixOS take `#full`, which brings ffmpeg and pactl; `#without-window` is a much smaller download and shows the control panel in the browser). Ubuntu may not let the window start its sandbox; the browser opens instead |
| From source | `git clone https://github.com/mcdax/klinke && cd klinke && ./install.sh` |

The packages bring ffmpeg and pactl along, and show the control panel in a
window of its own. Where the distribution has no libraries for that (Debian 12,
Ubuntu 22.04), or without them (`apt install --no-install-recommends`), it opens
in the browser. The downloaded program is one static file that runs on any distribution; it uses the ffmpeg and pactl that
are installed, and `klinke doctor` gives the command to install them if
they are not.

Would you rather read the installer first? Download `install.sh` from the
releases, look at it, and run `sh install.sh`. No questions wanted?
`sh install.sh --no-setup` followed by `klinke setup --yes` takes the
suggested answers.

**Updating** is installing again: the same line, or the newer package.
**Removing:** `klinke uninstall` takes the background service and the menu
entry away again; then delete `~/.local/bin/klinke` or remove the package.
Your settings stay in `~/.config/klinke`.

### Requirements

- PipeWire with `pipewire-pulse`, or PulseAudio
- `pactl` 16 or newer (package `pulseaudio-utils`; it works with PipeWire too)
- `ffmpeg` with the PulseAudio input device (standard in distribution builds)
- Sonos speakers on the same network as the PC
- Only to build from source: Rust 1.89 or newer with a C linker, or Nix
  (`install.sh` uses whichever is there)

`klinke doctor` checks all of this and says how to fix what is missing.

## Everyday use

- **Playing to a room:** make its output the default, or move one application
  there in your desktop's volume mixer. The room starts as soon as there is
  sound. A program that merely keeps a silent stream open, as some do all the
  time, does not take the speaker.
- **Volume:** the output's slider, the volume keys and mute act on the Sonos
  itself (on the whole group if the room is grouped). Changes made in the
  Sonos app show up on the slider.
- **Stopping:** when the output has been silent for 15 seconds, the speaker
  is released. The next sound starts it again.
- **A speaker that stops by itself** while there is sound to play is started
  again once. That happens after a long while with a much-shortened delay,
  when the speaker's buffer finally runs dry. If someone stops it again within
  a minute, it is left alone until something new plays.
- **A speaker that stops right after the start** buffers less than the trim
  assumed. Klinke then skips less of that room's buffer (50 ms less for WAV,
  250 ms for AAC), starts it again at once and saves the new value as the
  room's trim, so it starts right the next time. That repeats up to six
  times in a row; the panel and a notification say so.
- **A PC too busy to deliver the sound in time** drops some of it, and the
  speaker's buffer runs dry just the same. Klinke measures what is missing.
  If that explains the stop, it starts the speaker again and leaves the trim
  as it is; the panel and a notification name the PC as the cause.
- **The first time in a room** the sound is up to half a second behind. Once
  the output has gone quiet, Klinke measures how much of that it can leave out,
  without a sound and without a microphone, and the next sound comes sooner.
  See [Measuring a room](#measuring-a-room).
- **Groups:** if the room is grouped with others in the Sonos app at the
  time, the whole group plays.
- **Another source:** if someone picks another source on the speaker,
  Klinke leaves it alone until playback on the output stops and starts
  again.
- **New rooms** are found by themselves within ten minutes, or at once with
  "Search again" under "Choose outputs" in the panel.

Your desktop remembers the output you picked by name, so after a restart the
same room is selected again.

## Music Assistant players

Klinke can offer the players of a [Music Assistant](https://www.music-assistant.io)
server (2.11 or newer) as outputs next to the Sonos rooms: a voice assistant in
the kitchen, an ESPHome speaker, a group of players.

1. In Music Assistant, open Settings, Profile, Security and create a token
   under "Long-lived access tokens". Use an administrator's account: Klinke
   has to approve its own inputs there.
2. In the control panel, open Settings, Music Assistant, and enter the
   server's address, such as `http://192.168.1.10:8095`, and the token.
3. On the Rooms page, open "Choose outputs" and switch on the players you want.
   Each becomes an output such as "Kitchen (Music Assistant)". Where two players
   have the same name, the dialog says what sets them apart, and players that
   cannot be reached at the moment are at the end of the list.

From then on they behave like rooms: the sound starts the player, the output's
volume and mute control it, and after 15 seconds of silence it is released. If
someone starts something else on it, Klinke leaves it alone.

**The delay is about 1.1 seconds**, measured from the PC to a player's output.
Music Assistant buffers that much to keep its players together, and Klinke
cannot shorten it. That is fine for music and radio, too much for videos and
games. Sonos rooms keep their own, direct way and their short delay, so for a
Sonos take the room and not its Music Assistant player.

Klinke connects to the server, never the other way round, so the PC's firewall
does not matter here. For each output Music Assistant lists an input called
"Klinke: Kitchen". The token is stored in Klinke's settings file, readable by
your user only.

## The control panel

`klinke open`, or "Klinke" in the application menu. It is served by the
running Klinke at `http://127.0.0.1:8008` and reachable from this PC only.
It speaks English and German.

- **Rooms:** where the PC's sound goes now, with its volume, stays in sight at
  the top. "Send it here" in the list below plugs it into another room. "Details"
  has a room's volume, its delay, its loudest volume and a test sound.
  "Choose outputs" decides which rooms and players are in the list at all.
- **Expert values,** also on the Rooms page, unfold what the running stream is
  doing, second by second; see [Expert values](#expert-values).
- **Settings:** everything in the table below. Saving applies at once; only
  rooms whose stream is affected restart.
- **Help:** checks everything Klinke depends on, shows its latest
  messages, and restarts or quits it.

### Expert values

They follow the sound on its way:

- **On this PC:** the format, the length of the recorded blocks, and sound the
  PC failed to record in time.
- **On the way:** the data rate and what it should be, how much sound is waiting
  in the PC, how often the network could not keep up, and the way it takes:
  network interface, addresses, connections. Two curves show the last minute.
- **At the speaker:** the delay, how much was skipped, and what is left of the
  speaker's buffer. For a player of Music Assistant, the state of its input and
  the round trip to the server instead.

Values with ≈ are calculated: no speaker says how full its buffer is.
"Copy the values" puts them on the clipboard, for a bug report for example.

### The tray icon

While Klinke runs it has an icon in the desktop's tray, whether the control
panel is open or not. Its waves are orange while a room is playing.

- **Click:** opens the control panel.
- **Right click:** the rooms to switch to, the way back to this PC, and quit.
- **Mouse wheel:** the volume of the room that is playing.

KDE shows it by itself. GNOME needs the
[AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/),
which Ubuntu brings along; there a click opens the menu. Without it only the
icon is missing. `desktop.tray` turns it off.

## Settings

The settings live in `~/.config/klinke/config.toml`. The file explains
every option, and a running Klinke applies it within a few seconds when it
changes. Three ways to change them:

```sh
klinke open                                   # the control panel
klinke config set encoding.format wav         # one option
klinke config edit                            # the file, in your editor
```

`klinke config` lists every option with its value.

| Option | Default | What it does |
|---|---|---|
| `encoding.format` | `wav` | `wav`, `aac` or `mp3`; see [Formats](#formats) |
| `encoding.aac_bitrate`, `encoding.mp3_bitrate` | 256, 320 | kbit/s |
| `encoding.sample_rate` | 48000 | or 44100, which avoids a conversion for music |
| `encoding.fallback` | true | a room whose network does not keep up with WAV plays AAC until the network is good again |
| `latency.mode` | `low` | `low`, `balanced` or `stable`; see [Delay](#delay) |
| `latency.trim_ms` | not set | one fixed trim for every room, instead of the mode |
| `latency.capture_block_ms` | 5 | sound is picked up in pieces of this length (2–100) |
| `latency.silence_wait_seconds` | 3 | how long the trim waits for a quiet moment |
| `network.port` | 8000 | the speakers fetch the sound from this TCP port |
| `network.address` | `auto` | this PC's address to fetch from, if the wrong network is chosen |
| `outputs.name` | `{room} (Sonos)` | how a room's output is called |
| `outputs.title` | `Klinke from {host}` | what the Sonos app shows |
| `outputs.idle_seconds` | 15 | quiet time before a speaker is released |
| `outputs.rescan_minutes` | 10 | how often to look for new rooms; 0 only at the start |
| `volume.sync` | true | the output's volume and mute control the speaker |
| `volume.max` | 100 | the Sonos volume that 100 % on the PC stands for |
| `stream.room`, `stream.source` | none, `virtual` | defaults for `klinke stream` |
| `panel.enabled`, `panel.port` | true, 8008 | the control panel |
| `desktop.notifications` | true | a notification when a room cannot start |
| `desktop.tray` | true | an icon in the tray; see [The tray icon](#the-tray-icon) |
| `calibrate.auto` | true | measure a room by itself after its first use, without a sound (WAV) |
| `calibrate.mic` | default input | the microphone, for measuring with one |
| `music_assistant.address` | none | the server, such as `http://192.168.1.10:8095`; see [Music Assistant players](#music-assistant-players) |
| `music_assistant.token` | none | a long-lived access token from there |
| `music_assistant.players` | none | ids of the players offered as outputs; the control panel fills this in |
| `music_assistant.name` | `{room} (Music Assistant)` | how a player's output is called |
| `music_assistant.sendspin_port` | 8927 | where the server takes the sound |
| `rooms.NAME.enabled` | true | offer the room as an output |
| `rooms.NAME.max_volume` | `volume.max` | the room's own loudest volume |
| `rooms.NAME.trim_wav_ms`, `…trim_aac_ms` | none for WAV, 6500 for AAC | the room's trim, as measured, or lowered after the speaker stopped right after the start |
| `rooms.NAME.untrimmed_wav_ms` | as measured | the room's delay without a trim; only used to show the delay |

`volume.max` is worth a look: with 60, the PC's slider at 100 % is Sonos
volume 60, so a slip on the volume keys cannot get loud.

## Commands

```sh
klinke                 # where things stand; offers setup the first time
klinke setup           # guided setup
klinke open            # the control panel
klinke status          # what Klinke is doing, room by room
klinke doctor          # check everything it needs
klinke config          # show or change settings (set, get, unset, edit, reset)
klinke start | stop    # the background service
klinke install         # install the service and the menu entry (setup does this)
klinke uninstall       # remove them again; settings are kept
klinke speakers        # run the service in this terminal (alias: run)
klinke stream …        # a one-off stream, see below
klinke scan            # list rooms
klinke apps            # what is playing, and the names --app matches
klinke devices         # audio devices --source can capture
klinke volume -r Kitchen 30      # a room's Sonos volume; +5 / -5 work too
klinke calibrate -r Kitchen      # measure a room's delay limit, silently
klinke restore         # clean up after a crash
```

Add `-v` (or `-vv`) to any command for more detail.

## One-off streams

`klinke stream` sends something to one room until you press Ctrl+C, without
the background service (stop that first with `klinke stop`; only one
Klinke runs at a time).

```sh
klinke stream --room "Living Room"           # everything the PC plays
klinke stream -r Kitchen --app firefox --app spotify   # only these apps
klinke stream -r Kitchen --keep-local        # also keep playing on the PC
klinke stream -r Kitchen --source line       # an input, e.g. a turntable on the line-in
klinke stream -r Kitchen --format wav        # lowest delay (~0.2 s), lossless
klinke stream -r Kitchen -f wav --trim 0     # turn off buffer trimming
```

`--room` takes the name shown by `scan`, ignoring case. A room that is part of
a group selects the whole group, and a unique part of a name is enough. Use
`--ip` with a speaker's address if discovery does not find it.

`--source` takes part of a device's name from `klinke devices`. An output
is recorded while it keeps playing on the PC; an input such as a line-in or a
microphone is sent as it comes in.

`stream --serve-only` serves the stream without telling a speaker to play it
and prints the URL, which is handy for testing with VLC or curl.

## Formats

| Format | Bandwidth | Delay | Notes |
|---|---|---|---|
| `wav` (default) | ~1.5 Mbit/s | **~0.2 s**, once measured | Lossless 16-bit. Best for video and games; needs a solid network. |
| `aac` | 64–320 kbps | ~0.6 s | Sonos plays it as internet radio. The most forgiving on weak Wi-Fi. |
| `mp3` | up to 320 kbps | ~7 s | Also played as internet radio; its buffer is not trimmed. |

If the network to a room cannot keep up with WAV, Klinke notices and plays
that room as AAC instead. It watches how far each connection falls behind
the live sound; three times within ten minutes is enough. The control panel
says so when it happens.

After five minutes Klinke checks once a minute whether the network would
carry WAV again: for three seconds it sends the speaker large pings at a
little more than WAV's rate. When nearly all come back in time, the room
returns to WAV at the next quiet moment, such as between two songs. Each
further fallback doubles the five minutes, up to 40. A WAV session that has
run for half an hour, with no stall in its last ten minutes, starts again
from five; so do new sound settings and a restart. Where the system does not let programs ping
(`net.ipv4.ping_group_range`), WAV is simply tried again after the wait.
Turn all of this off with `encoding.fallback = false`.

There is no raw `audio/L16` option: Sonos does not support it (see the Windows
app's issue #32).

## Delay

The delays above were measured with a microphone on a Sonos One stereo pair:
short beeps went into Klinke, and the time until the microphone heard them
was recorded.

| Format | Untrimmed | Trimmed |
|---|---|---|
| WAV | 525 ms | 212 ms (300 ms skipped) |
| AAC | 7.1 s | 0.58 s (6.5 s skipped, the default) |

Most of the untrimmed delay is the speaker's own start-up buffer. Before it
starts playing, a Sonos collects about 0.4 s of a WAV stream, or about 7 s of
AAC, which it treats as internet radio. After that it plays what arrives and
never builds the buffer back up.

So once the speaker is playing, Klinke leaves out a piece of the stream, the
"trim". For AAC that is 6.5 s by default. For WAV it is whatever was
[measured](#measuring-a-room) for the room, and nothing before that, because
speakers differ too much for one value to suit them all. It takes silence when it can, and
otherwise cuts once with a short fade, a few seconds into the stream. The
delay stays low for the rest of the session. If the speaker reconnects, the
trim happens again.

Skipping more than the speaker has buffered makes it drop out. On the One pair
that happened at 375 ms with WAV, and 350 ms was still clean. A Beam and a
Play:1 stopped with 169 ms skipped and played on with 150 ms: they buffer
about 0.3 s less, which puts them at about 0.2 s with nothing skipped at all.
A weak network needs more buffer. `latency.mode`
chooses how close to the limit to go:

| Mode | Trim | When |
|---|---|---|
| `low` | the room's measured trim; until then none (WAV) or 6.5 s (AAC) | the shortest delay |
| `balanced` | 100 ms (WAV) or 300 ms (AAC) less | the sound sometimes drops out |
| `stable` | none | nothing else helps; the delay is the untrimmed one |

A speaker with a smaller buffer than the trim assumes stops by itself within
seconds. When a speaker stops within three minutes of the start, Klinke takes that as
a trim too deep for it and lowers the room's trim a step, as described under
[Everyday use](#everyday-use). It only ever lowers it; to go closer to the
limit again, measure the room. If the PC dropped sound at the time, the trim
is not to blame and stays. A trim from `--trim` or `latency.trim_ms` is
left as it is. Someone pressing stop on the speaker in those first minutes
looks the same, and also costs one step.

### Compared with other ways

The same Sonos One pair, measured the same way: beeps into each program's
sound output, a microphone in the room, two or three runs each.

| Way | Delay |
|---|---|
| Klinke, `wav`, room measured | **0.24 s** |
| [sinkrill](https://github.com/amoshydra/sinkrill) 0.4.0, as it comes | 0.51 s |
| PipeWire's AirPlay output, `raop.latency.ms = 300` | 0.57 s |
| PipeWire's AirPlay output, as it comes | 1.8 s |

Programs that send MP3 as internet radio take longer still;
[sonos-linux](https://github.com/LuisEGR/sonos-linux) gives 2–5 s for itself.
PipeWire's AirPlay discovery also missed one of four speakers here, and its
first run stayed silent. Other speakers and networks will give other numbers.

### Measuring a room

With WAV, Klinke finds a room's limit without a microphone and without a
sound. It does so by itself: when a room has played WAV for the first time and
its output has gone quiet, the measurement starts, takes about two minutes and
gives way as soon as there is something to play. Turn that off with
`calibrate.auto = false`.

To start it yourself, or to repeat it: the room's "Details" in the control
panel, then "Measure this room". Or, with the background service stopped:

```sh
klinke calibrate -r Office                    # WAV, without a sound
klinke calibrate -r Office --mic usb          # WAV, with a microphone
klinke calibrate -r Office --mic usb -f aac   # AAC, always with a microphone
```

How it works without a microphone:
1. Klinke plays the room noise far too quiet to hear, the smallest step
   16-bit sound has, and skips a piece of it.
2. A speaker whose buffer runs dry stops by itself after about 13 seconds
   and says so over the network. One that keeps playing had enough.
3. Klinke halves the range between the two until it is 20 ms wide, and tries
   the lowest failure a second time.
4. It saves the longest trim that kept playing, less 200 ms. The speaker only
   gives up well after the sound has begun to suffer, about 100 ms on the
   One pair, and the rest is reserve for the network.

A microphone near the speaker hears the dropouts themselves:
1. Klinke plays short beeps through the room and records the stream and the
   microphone together.
2. It measures once untrimmed, then trims a little more on each fresh
   connection until beeps go missing or arrive late. It then checks once
   halfway between the last clean and the first failing trim.
3. It saves a trim that keeps a safety distance from the first failure: 100 ms
   for WAV, 200 ms for AAC. It never saves more than a trim that measured
   clean.

For WAV both ways came to the same trim on the One pair, within 10 ms. AAC
needs the microphone, because a speaker short of AAC does not say so.

The result is saved as the room's `trim_wav_ms` or `trim_aac_ms` and used from
then on. `--mic` takes part of the microphone's name; without a name, the one
in the settings or the default input is used. Measuring with a microphone
needs PipeWire's `pw-play`, `pw-record` and `pw-link`.

## How it works

1. For each room Klinke adds a virtual output (a PulseAudio null sink,
   created through `pactl`). Nothing reaches the PC's own speakers from it.
2. When an application plays to such an output, ffmpeg records the output's
   monitor and encodes it as AAC, MP3 or WAV.
3. A small HTTP server offers the stream on a random URL.
4. Klinke tells the room's group coordinator to play that URL over UPnP.

The output's volume is not applied to the recording. Klinke passes it on to
the speaker instead, so the volume keys change the Sonos volume and the stream
always carries the full signal.

When Klinke stops, it stops the speakers it was playing on, unless someone
has switched one to another source in the meantime, and removes its outputs.
If the sound server restarts or the network is not there yet, it waits and
carries on.

A one-off `stream` uses a single output called **Klinke**. In whole-system
mode it makes that output the default; with `--app` it moves only the matching
applications' streams there, including ones that start later. On Ctrl+C it
moves every stream back and restores the default output.

## Troubleshooting

Start with `klinke doctor`, or "Check everything" on the panel's Help page.

- **A room stays silent.** Klinke warns after 10 seconds, in the panel and
  with a desktop notification. A firewall is the usual cause: the speakers have
  to reach TCP port 8000 on the PC. The warning shows the command for your
  firewall, for example `sudo ufw allow from 192.168.1.0/24 to any port 8000
  proto tcp`.
- **No rooms found.** The PC and the speakers must be on the same network or
  VLAN; guest networks and some mesh setups block discovery. Klinke keeps
  searching. For a one-off stream, try `--ip`.
- **No sound on the PC after a crash.** If Klinke was killed rather than
  stopped, a virtual output can stay behind. Run `klinke restore`, which
  is also done automatically the next time it starts.
- **Short dropouts, especially with WAV.** The trimmed buffer leaves less room
  for Wi-Fi hiccups. Choose the `balanced` delay mode, measure the room, or
  use `aac`. A room whose network clearly does not keep up switches to AAC
  by itself (see [Formats](#formats)).
- **No Music Assistant players.** The Rooms page and `klinke doctor` name the
  reason: a server that does not answer, a token it does not accept, or one
  that lacks rights. The sound takes a port of its own, 8927, which has to be
  reachable from the PC as well.
- **"already running".** Only one Klinke runs at a time. For a one-off
  `stream` or `calibrate`, stop the background service first with
  `klinke stop`.
- **The sound stops for a moment every so often.** The speaker's shortened
  buffer ran dry and Klinke started it again; the Help page's messages say
  so. Choose the `balanced` or `stable` delay mode to make that rare. If they
  say that this PC dropped sound, it is too busy: `pw-top` counts the
  dropouts in its ERR column. PipeWire also needs realtime priority to keep
  up on a busy PC; on many distributions its user has to be in the group
  `pipewire` for that.
- **What happened?** The panel's Help page shows Klinke's latest messages;
  `journalctl --user -u klinke -f` follows them.

## Limitations

- Discovery is IPv4 only.
- Music Assistant is reached over plain `http`, in the home network. The sound
  itself is encrypted; the token is not.
- No EQ or delay processing.
- The stream is not encrypted or authenticated. Use it on networks you trust.
  The control panel only listens on this PC.

## Development

```sh
cargo build
cargo test          # unit tests plus local socket tests; no speakers needed
```

A C linker is needed, as for any Rust project (`build-essential` on
Debian/Ubuntu). With Nix, `nix develop` opens a shell with everything,
including ffmpeg and pactl, and `nix build` builds the package. The control panel's
window is a separate program in `window/`; `nix develop .#window` has the GTK
and WebKit it needs.

A release is a tag: `git tag v0.2.0 && git push --tags` builds the static
programs, the packages and the installer and publishes them (see
`.github/workflows/release.yml`).

`AGENTS.md` describes the layout, the Sonos quirks that matter and how to try
the whole service against a stand-in speaker that makes no sound.

## License

MIT. Derived from RoomRelay for Windows; see [LICENSE](LICENSE).
