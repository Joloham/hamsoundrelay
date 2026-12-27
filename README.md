# Ham Sound Relay

Turn any phone into an extra speaker for your Linux PC — no phone app, just a browser tab.

Ham Sound Relay creates a virtual audio output, makes it the system default so everything that
plays on the PC is routed through it, captures that stream and sends it over your local network
(WebSocket, raw PCM) to a mobile web page. The same audio can keep playing on your PC speakers
or headset, so the phone simply joins in. When you stop, close the window, or the app crashes,
your previous audio output is restored.

- **PC side:** Rust (axum WebSocket server, in-process libpulse client, GTK4 + libadwaita window).
- **Phone side:** an embedded mobile-first web page served by the PC (`http://<lan-ip>:8765/`).
- **Flatpak-first:** packaged as `io.github.joloham.HamSoundRelay` on `org.gnome.Platform//51`.

## Features

- Everything on the PC goes to the phone — music, videos, games, calls — because the virtual
  output is the system default sink (per-app routing is not supported yet).
- **Phone + PC speakers** (default) tees the audio to your previous output as well, or
  **Phone only** to silence the PC.
- **Mono** (default) or **stereo**; 48 kHz, 16-bit PCM, 20 ms frames.
- Phone page: QR code / URL on the PC, a tap-to-start overlay (browsers require a gesture before
  audio), live status pill, buffer meter, gain slider 0…+12 dB with soft limiter, mute, and a
  target-buffer slider (40–200 ms) to trade latency for stability.
- Reconnecting phone page (exponential backoff), multiple phones simultaneously (up to 32,
  slow clients are dropped instead of stalling everyone).
- Crash-safe: the null sink and previous default sink are remembered in a state file; the next
  start or `ham-sound-relay --restore` cleans up leftovers.
- Debug helpers: `GET /pcm` (raw chunked PCM stream), `GET /api/status`, chunk-rate logging,
  `--headless` mode.

## Requirements

- Linux with PipeWire (PipeWire's PulseAudio compatibility layer) or PulseAudio.
- For native builds: Rust ≥ 1.85, GTK 4, libadwaita ≥ 1.4, libpulse and libpulse-simple headers
  (`pkg-config`), a C compiler, and `flatpak-builder` + `org.gnome.Sdk//51` for the Flatpak.

On Arch/CachyOS: `sudo pacman -S base-devel pkgconf gtk4 libadwaita libpulse flatpak flatpak-builder`.

## Build & run

### Native (development)

```sh
cargo build --release           # window build (default "gui" feature)
cargo build --release --no-default-features   # headless-only build, no GTK needed
cargo test

./target/release/ham-sound-relay            # opens the GTK window
./target/release/ham-sound-relay --headless # terminal mode, starts streaming immediately
```

### Flatpak

The manifest lives in `flatpak/io.github.joloham.HamSoundRelay.yml`; `flatpak/cargo-sources.json`
pins and vendors all crates so the build works offline.

```sh
# one-time
flatpak install --user flathub org.gnome.Platform//51 org.gnome.Sdk//51 \
    org.freedesktop.Sdk.Extension.rust-stable//26.08 org.flatpak.Builder

flatpak run --cwd="$(pwd)" org.flatpak.Builder --user --install --force-clean \
    --repo=flatpak/.flatpak-builder/repo \
    --state-dir=flatpak/.flatpak-builder \
    flatpak/build-dir flatpak/io.github.joloham.HamSoundRelay.yml

# optional: single-file bundle (app only; the runtime stays installed separately)
mkdir -p dist
flatpak build-bundle flatpak/.flatpak-builder/repo dist/ham-sound-relay.flatpak \
    io.github.joloham.HamSoundRelay
flatpak install --user dist/ham-sound-relay.flatpak

flatpak run io.github.joloham.HamSoundRelay
flatpak run --command=ham-sound-relay io.github.joloham.HamSoundRelay --headless
```

Note the argument order of `flatpak-builder` (`DIRECTORY MANIFEST`); keep the build directory
and state directory inside your home directory so the Builder sandbox can see them.

Permissions requested in the manifest: `--share=network` (LAN server), `--socket=pulseaudio`
(audio server), `--socket=wayland --socket=fallback-x11 --device=dri` (window), and
`--talk-name=org.freedesktop.Flatpak`.

**Why the Flatpak portal permission?** PipeWire/WirePlumber marks sandboxed applications as
restricted clients: loading a null sink and recording its monitor work over the sandboxed
PulseAudio socket, but changing the default sink is denied ("Access denied"). The app therefore
delegates only that single step (making `ham_sound_relay_sink` the default, and restoring the
previous one) to the host with `flatpak-spawn --host pactl set-default-sink …`. This requires
`pactl` on the host (`pulseaudio-utils`, part of a normal PipeWire/PulseAudio desktop install).
Everything else — null-sink load/unload, capture, local playback — stays in-process. Without the
permission, enabling "Stream to phone" in the Flatpak fails with an error explaining that the
default sink could not be changed; the native build is unaffected.

If you change `Cargo.lock`, regenerate the vendored sources with
[`flatpak-cargo-generator.py`](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo):

```sh
python3 flatpak-cargo-generator.py Cargo.lock -o flatpak/cargo-sources.json
```

## Using it

1. Start `ham-sound-relay`. The window shows the status and, under **Connect a phone…**, a QR code
   and the address (`http://<lan-ip>:<port>/`, default port 8765).
2. On the phone (same Wi-Fi/LAN) scan the code or type the address, then tap
   **Tap to start audio**.
3. Flip **Stream to phone** on. Status goes *Starting…* → *Streaming*. The phone shows **Live**
   once its buffer has filled; the PC speakers keep playing unless you choose **Phone only**.
4. Use the phone's sliders for volume boost / buffer and mute; change **Output** or
   **Channels** on the PC at any time (the stream restarts seamlessly, phones reconnect audio
   automatically).

Closing the window (or Ctrl-C in headless mode) stops streaming and restores your previous
default output. The port can be changed in the Connect dialog or with `--port <PORT>` /
`--port=<PORT>`; the setting is saved.

### Phone page notes

- Audio only starts after the first tap because mobile browsers block autoplay.
- The page needs a secure context (HTTPS) for a Screen Wake Lock, and this app serves plain
  HTTP over the LAN. **Keep the tab in the foreground while listening**; locking the phone or
  switching apps may pause audio in some browsers. This is a known limitation, not a bug.
- Browsers only expose `AudioWorklet` in secure contexts (HTTPS or localhost), so on a phone
  opened via `http://<lan-ip>:8765/` the page automatically uses a `ScriptProcessorNode` player
  with the same ring buffer, prebuffer, gain/limiter and drift trimming (≈85 ms of browser
  buffering at 48 kHz). `AudioWorklet` is used when the page is served over HTTPS.
- Default stream is mono 48 kHz; use the Output selector on the PC (or the stream indicator on
  the phone) for stereo. The phone shows which layout is active.
- Volume is controlled on the phone (media volume) plus the in-page gain boost (0…+12 dB,
  with a soft limiter above about −1.4 dBFS so boosted audio clips gracefully).

## CLI

```
ham-sound-relay [OPTIONS]

  --headless       Run without a window: print URL + QR, start streaming, log state changes
  --port <PORT>    HTTP/WebSocket port (default 8765, >= 1024; also --port=PORT)
  --restore        Undo a null sink / default-sink change left by a crashed run, then exit
  -h, --help       Show help
  -V, --version    Show version
```

`RUST_LOG=ham_sound_relay=debug` (or `info`, `warn`) controls logging on stderr.

## Configuration and files

| What | Path |
| --- | --- |
| Settings (`channels`, `mode`, `port`) | `$XDG_CONFIG_HOME/ham-sound-relay/config.json` (usually `~/.config/ham-sound-relay/`) |
| Crash-recovery state | `$XDG_CACHE_HOME/ham-sound-relay/state.json` (usually `~/.cache/ham-sound-relay/`) |

Inside Flatpak the same paths resolve inside the app's sandboxed config/cache directories. The
pre-rename app ID `io.github.joloham.PhoneSpeaker` is retired; to carry over its settings, copy
`~/.var/app/io.github.joloham.PhoneSpeaker/config/phonespeaker/config.json` to
`~/.var/app/io.github.joloham.HamSoundRelay/config/phonespeaker/config.json` (the app then
migrates it to the new `ham-sound-relay` path automatically).

More generally, settings and crash-recovery state from the pre-rename `phonespeaker` paths are
read once and migrated to `ham-sound-relay` automatically; leftover `phonespeaker_sink` null-sink
modules are also swept on start and `--restore`.

## HTTP endpoints

| Path | Purpose |
| --- | --- |
| `/` , `/app.js`, `/worklet.js`, `/style.css`, `/favicon.svg` | Phone web page (embedded in the binary). |
| `/ws` | WebSocket: binary PCM frames + JSON text control frames. |
| `/pcm` | Raw debug stream: chunked 48 kHz s16le PCM, mono or stereo matching the current setting. E.g. `curl -s http://<pc>:8765/pcm \| ffplay -f s16le -ar 48000 -ch_layout mono -`. |
| `/api/status` | JSON snapshot: state, chunk rate, listeners, current mode, port, URL, last error. |

### Wire protocol (v1)

- Server → phone, text on connect: `{"type":"hello","version":1,"sampleRate":48000,"frameMs":20,"channels":"mono"|"stereo","streaming":bool}`.
- Server → phone, text on (re)start/layout change: `{"type":"stream","channels":...,"sampleRate":48000,"frameMs":20}` (the phone flushes and resynchronises).
- Server → phone, binary: 8-byte little-endian `u64` sample index (frames per channel since the
  stream started, increments by 960 per 20 ms chunk; gaps signal a discontinuity) followed by
  interleaved s16le PCM (1920 bytes mono / 3840 bytes stereo). The server resets the index when
  the stream restarts.
- Phone → server, text status about once a second:
  `{"type":"status","bufferMs":73,"underruns":0}` (shown in the PC UI's connected-phones list).

Framing lives in `src/core.rs` and `src/server.rs`, separate from capture and playback, so an
Opus or WebRTC transport can be added later without touching the UI or the audio engine.

## Architecture

```
src/main.rs        CLI args, runtime, headless loop, --restore
src/core.rs        Actor: Idle → Starting → Streaming → Stopping, commands, server lifecycle,
                   fans chunks out to WebSocket listeners and /pcm
src/audio/mod.rs   Dedicated audio thread: null sink + default switch + restore, capture loop
                   (Stream::peek on <sink>.monitor), 20 ms reframing, mono downmix, local tee
src/audio/pulse.rs In-process libpulse control client (load/unload module, default sink, lists)
src/server.rs      axum router, WebSocket handler, static assets, /pcm, /api/status
src/shared.rs      Shared state: broadcast channels, snapshot watch, listener table
src/config.rs      Settings + RuntimeState persistence
src/discovery.rs   LAN IP detection, ASCII QR code
src/ui.rs          GTK4/libadwaita window and Connect dialog
web/               Phone page: index.html, style.css, app.js, worklet.js (AudioWorklet player)
flatpak/           Manifest, desktop file, metainfo, icon, generated cargo-sources.json
```

Audio path: apps → `ham_sound_relay_sink` (module-null-sink) → monitor source → capture thread →
20 ms stereo chunks → optional downmix → optional tee (`pa_simple` playback to the previous
default sink) → actor → broadcast to phones and `/pcm`. Each phone plays through an
`AudioWorklet` ring buffer (4 s capacity) with a target prebuffer, gentle drift trimming and a
soft limiter.

## Troubleshooting

- **Audio is stuck on "Ham Sound Relay" after a crash / power loss:** run
  `ham-sound-relay --restore` (or `flatpak run --command=ham-sound-relay io.github.joloham.HamSoundRelay --restore`).
  Starting the app again also performs the cleanup automatically.
- **Phone can't connect:** make sure both devices are on the same network and the PC firewall
  allows TCP 8765. On a PC with ufw enabled (default deny incoming), run for example
  `sudo ufw allow from 192.168.100.0/24 to any port 8765 proto tcp comment 'Ham Sound Relay'`
  (adjust the subnet to your LAN, and the port if you changed it). Some networks have "client
  isolation" enabled, which blocks phone ↔ PC traffic; `--port` can move the server to another
  port. If the PC itself can open `http://<lan-ip>:8765/` but the phone cannot, the firewall or
  network isolation is the cause, not the app.
- **Another process already uses port 8765:** change the port with `--port` or in the Connect
  dialog.
- **No audio on the phone:** tap the page first (autoplay policy), check the phone's media
  volume and the in-page gain, and keep the tab in the foreground.
- **`--headless` with no URL:** check the logged error (port in use, no audio server, etc.).

## Known limitations (v1)

- Phone page is plain HTTP on the LAN: no wake lock, so screen-off may stop playback.
- No mDNS discovery (URL + QR code instead); no HTTPS.
- No per-application routing: all system audio goes through the virtual sink.
- One stream layout at a time (mono or stereo, 48 kHz); phones resample if their audio device
  runs at another rate.
- No native phone app, no Opus/WebRTC (planned via the transport abstraction).
- Inside the Flatpak, the default-sink switch/restore is delegated to the host
  (`flatpak-spawn --host pactl`, see above), so the host needs `pactl` and the app needs the
  `org.freedesktop.Flatpak` talk permission. If that is unavailable the Flatpak cannot make the
  virtual output the default; the native build does everything in-process.

## License

MIT
