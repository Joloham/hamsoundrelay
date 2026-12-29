# Ham Sound Relay

Turn any phone into an extra speaker for your Linux PC — no phone app, just a browser tab.

Ham Sound Relay creates a virtual audio output, sends everything playing on your PC to the phone over
your local network, and restores your previous audio output when you stop.

Built with the help of an LLM.

<p align="center">
  <a href="README_Images/main.png"><img src="README_Images/main.png" alt="Ham Sound Relay main window" width="300"></a>
  <a href="README_Images/qr.png"><img src="README_Images/qr.png" alt="Connect dialog with QR code" width="300"></a>
  <a href="README_Images/web.jpg"><img src="README_Images/web.jpg" alt="Phone web page" width="146"></a>
</p>

## Features

- Send all PC audio to a phone browser; use **Phone + PC speakers** or **Phone only**.
- Mono or stereo, 48 kHz, 16-bit PCM in 10 ms chunks.
- Phone controls: gain boost (0…+12 dB) with limiter, mute, and buffer target (30–200 ms).
- Adaptive phone buffer: raises the active target after underruns, then relaxes it when playback is stable.
- Several phones at once (up to 32); slow clients are dropped.
- Reconnects automatically, and restores your default output on stop, window close, or crash.
- Headless mode for terminal-only use.

## Requirements

- Linux (x86_64) with Flatpak and PipeWire or PulseAudio.
- The `org.gnome.Platform//51` runtime, available from Flathub.

## Install (Flatpak bundle)

Download `ham-sound-relay.flatpak` from the Releases page, then:

```sh
flatpak install --user ham-sound-relay.flatpak
flatpak run io.github.joloham.HamSoundRelay
```

The bundle contains only the app. It needs the `org.gnome.Platform//51` runtime from
Flathub; if that isn’t installed yet, enable Flathub first:

```sh
flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
```

Uninstall with:

```sh
flatpak uninstall --user io.github.joloham.HamSoundRelay
```

**Upgrading from 0.2.1 or older:** quit any running instance before launching 0.2.2. Older
versions do not hold the single-instance lock, so starting 0.2.2 while one is still running can
leave two instances competing for the default audio output.

## Build the Flatpak

The manifest is `flatpak/io.github.joloham.HamSoundRelay.yml`; `flatpak/cargo-sources.json`
pins all Rust crates so the build works offline.

One-time setup:

```sh
flatpak install --user flathub org.gnome.Platform//51 org.gnome.Sdk//51 \
    org.freedesktop.Sdk.Extension.rust-stable//26.08 org.flatpak.Builder
```

Build and install:

```sh
flatpak run --cwd="$(pwd)" org.flatpak.Builder --user --install --force-clean \
    --repo=flatpak/.flatpak-builder/repo \
    --state-dir=flatpak/.flatpak-builder \
    flatpak/build-dir flatpak/io.github.joloham.HamSoundRelay.yml

flatpak run io.github.joloham.HamSoundRelay
flatpak run --command=ham-sound-relay io.github.joloham.HamSoundRelay --headless
```

To create a single-file bundle and install it:

```sh
mkdir -p dist
flatpak build-bundle flatpak/.flatpak-builder/repo dist/ham-sound-relay.flatpak \
    io.github.joloham.HamSoundRelay
flatpak install --user dist/ham-sound-relay.flatpak
```

Note the `flatpak-builder` argument order: `DIRECTORY MANIFEST`. Keep the build and state
directories inside your home directory so the Builder sandbox can access them.

If you change `Cargo.lock`, regenerate the vendored crate list with
[`flatpak-cargo-generator.py`](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo):

```sh
python3 flatpak-cargo-generator.py Cargo.lock -o flatpak/cargo-sources.json
```

**Flatpak permissions:** the app asks for network, PulseAudio, display/GPU access, and
`--talk-name=org.freedesktop.Flatpak`. Inside the Flatpak sandbox, PipeWire only allows changing
the default sink from the host, so the app calls `flatpak-spawn --host pactl set-default-sink`
for that one step (and to restore it). This needs `pactl` on the host, normally included with
PipeWire/PulseAudio. Everything else stays in-process.

## Usage

1. Start Ham Sound Relay. The window shows the status and, under **Connect a phone…**, a QR code
   and address (`http://<lan-ip>:<port>/`, default port 8765).
2. On a phone on the same Wi-Fi/LAN, scan the code or open the address, then tap
   **Tap to start audio**.
3. Turn on **Stream to phone**. The phone shows **Live** once its buffer has filled.
   Choose **Phone + PC speakers** or **Phone only** as needed.
4. Adjust gain, mute, buffer, output mode, and channel layout from the phone page or PC window.

Closing the window (or Ctrl-C in headless mode) stops streaming and restores your previous
default output. Change the port in the Connect dialog or with `--port`. The new port is bound
before the old server is replaced; if binding fails, the old port and address keep working.
After a successful port change, connected phones are disconnected and must scan the new QR code
or open the new address (close and reopen **Connect a phone…** to refresh it). Open the app via
the LAN IP or `localhost`; other hostnames are rejected to prevent DNS rebinding.

**LAN privacy:** there is no login or pairing token. Anyone on the same network who can reach the
server port can listen to the PC audio stream, and the phone page and WebSocket use unencrypted
plain HTTP. Use it only on a network you trust and keep the port firewalled from untrusted
networks.

**Phone page notes:**

- Audio starts only after the first tap, because mobile browsers block autoplay.
- The page uses plain HTTP, so screen wake lock isn’t available. Keep the tab in the foreground
  while listening; screen-off may pause audio in some browsers.
- `AudioWorklet` is only exposed in secure contexts (`https://` or `localhost`). Most phones
  opening the normal `http://<lan-ip>` address therefore use the ScriptProcessor fallback,
  which provides the same buffering, gain, limiter, and drift handling.
- The “Phone output (est.)” value is the phone browser’s estimated audio output plus processing
  block. It is not full PC-to-phone latency; PC capture, network/Wi-Fi delay, and hardware
  buffering are excluded.
- The buffer slider sets the base target. After an underrun the page temporarily raises the
  active target (shown as `using X ms`) and lowers it again after a stable period.

## CLI

```text
ham-sound-relay [OPTIONS]

  --headless       Run without a window: print URL + QR, start streaming, log state changes
  --port <PORT>    HTTP/WebSocket port (default 8765, >= 1024)
  --restore        Undo a null sink / default-sink change left by a crash, then exit
  -h, --help       Show help
  -V, --version    Show version
```

Set `RUST_LOG=ham_sound_relay=debug` for more logging on stderr.

Debug endpoints (`/pcm` raw chunked PCM, `/api/status` JSON status) are disabled by default.
Enable them with `HAM_SOUND_RELAY_DEBUG_HTTP=1`, e.g.:

```sh
flatpak run --env=HAM_SOUND_RELAY_DEBUG_HTTP=1 io.github.joloham.HamSoundRelay
# or for the headless command:
flatpak run --env=HAM_SOUND_RELAY_DEBUG_HTTP=1 --command=ham-sound-relay \
    io.github.joloham.HamSoundRelay --headless
```

## Settings and recovery

| What | Path |
| --- | --- |
| Settings (`channels`, `mode`, `port`) | `~/.config/ham-sound-relay/config.json` |
| Crash-recovery state | `~/.cache/ham-sound-relay/state.json` |

Inside Flatpak, these live under `~/.var/app/io.github.joloham.HamSoundRelay/`. Settings and
state from the old `phonespeaker` paths (and the old `io.github.joloham.PhoneSpeaker` app) are
migrated automatically where present.

## Troubleshooting

- **Audio is stuck on “Ham Sound Relay” after a crash:** run `ham-sound-relay --restore`; starting
  the app again also cleans up automatically.
- **Phone can’t connect:** check both devices are on the same network and TCP port 8765 is allowed
  through the firewall (on ufw: `sudo ufw allow from <your-subnet> to any port 8765 proto tcp`).
  Some networks block phone-to-PC traffic; try another port with `--port`.
- **Port 8765 is already in use:** pick another port with `--port` or in the Connect dialog.
- **No sound on the phone:** tap the page first, check phone media volume and in-page gain, and
  keep the tab in the foreground.

## Limitations

- Plain HTTP only: no HTTPS, wake lock, or mDNS discovery (use the QR code/URL).
- No authentication or pairing token: anyone on the LAN who can reach the port can hear PC audio.
- No per-app routing — all system audio goes through the virtual output.
- One layout at a time (mono or stereo, 48 kHz); the phone resamples if needed.
- No native phone app and no Opus/WebRTC transport yet.
- Inside Flatpak, making the virtual output the default needs `pactl` on the host and the
  `org.freedesktop.Flatpak` permission.

## License

[MIT](LICENSE)
