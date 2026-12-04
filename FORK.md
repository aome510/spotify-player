# About this fork

This is a personal fork of [aome510/spotify-player](https://github.com/aome510/spotify-player).
The upstream [README](README.md) still applies. This file records why the fork exists, the setup that makes it work, and every change made to the code.

- **Forked from:** upstream `master` at `8d17ede` (v0.25.2 plus one fix, 2026-11-17)
- **Fork repository:** [ZyrusAlvez/spotify-player](https://github.com/ZyrusAlvez/spotify-player)

## Contents

- [The problem: built-in playback doesn't work](#the-problem-built-in-playback-doesnt-work)
- [The workaround: Soloist plays the audio](#the-workaround-soloist-plays-the-audio)
- [Setup](#setup)
- [Code changes](#code-changes)
- [Known limitations](#known-limitations)
- [Keeping up with upstream](#keeping-up-with-upstream)

## The problem: built-in playback doesn't work

`spotify_player` normally plays audio itself through [librespot](https://github.com/librespot-org/librespot).
On this account that fails: every track is skipped, and the log shows

```
ERROR librespot_core::audio_key: error audio key 0 1
WARN  librespot_playback::player: Unable to load key, continuing without decryption: Service unavailable { audio key error }
ERROR librespot_playback::player: Skipping to next track, unable to load track <...>
```

This isn't a bug in `spotify_player` or a configuration mistake. The librespot README explains it:

> Spotify has changed its audio DRM/key delivery mechanism. Accounts created after an apparent cutoff date can no longer obtain the audio decryption keys required by librespot. This affects all librespot versions, and playback will fail with audio key error 0 1. No workaround is currently known.
> This is a Spotify-side restriction, not a librespot configuration issue. See issue #1649 for details (locked).

So the built-in player can't be fixed from our side. Note that the app can also report a track as "playing", with the time advancing, while nothing is heard.

## The workaround: Soloist plays the audio

Playback is handed to a separate Spotify Connect player, **Soloist**, which isn't affected by the restriction.
`spotify_player` is kept as the interface: browsing, search, queue, lyrics, cover art and playback controls all work through the Spotify Web API and act on the Soloist device.

```
┌──────────────────┐   Spotify Web API    ┌──────────┐
│  spotify_player  │ ───── controls ────▶ │ Soloist  │ ──▶ speakers
│  (interface)     │                      │ (audio)  │
└────────┬─────────┘                      └────┬─────┘
         │      records Soloist's output only   │
         └─────────────── PipeWire ◀────────────┘
                   (audio visualization)
```

This had one side effect: the audio visualization stopped working, because upstream only visualizes audio that the built-in player plays itself.
That is the **main reason the fork changes code**: it lets the visualizer read Soloist's output instead.
The fork also fixes a track-change bug that shows up when playing on another device. See [Code changes](#code-changes).

## Setup

### 1. Build with cover images

Cover art needs the `image` feature, which is off by default:

```sh
sudo apt install libssl-dev libasound2-dev libdbus-1-dev pkg-config
cargo build --release --locked --features image
cp target/release/spotify_player ~/.local/bin/
```

Without a local Rust toolchain, build in Docker instead:

```sh
docker run --rm -v "$PWD":/src -v "$PWD/out":/out -w /src -e CARGO_TARGET_DIR=/build rust:trixie bash -c \
  "apt-get update -qq && apt-get install -y -qq libasound2-dev libdbus-1-dev libssl-dev pkg-config && \
   cargo build --release --locked --bin spotify_player --features image && cp /build/release/spotify_player /out/"
cp out/spotify_player ~/.local/bin/
```

Check the result with `spotify_player features`: `streaming` and `image` should both be ticked.

In terminals without a graphics protocol (for example, VTE-based ones such as GNOME Terminal), the cover is drawn with block characters, so it looks pixelated.
Kitty, Ghostty, WezTerm or foot show it sharply. A larger `playback_window_height` gives a larger cover.

### 2. Install Soloist

Install the `soloist` binary into `~/.local/bin` (tested with 1.4.0.33). It needs its own login and API key the first time; see `soloist --help`.

### 3. Configure `spotify_player`

The relevant part of `~/.config/spotify-player/app.toml`:

```toml
# The built-in player can't decrypt audio on this account, so don't start it.
enable_streaming = "Never"
# Play on Soloist's Spotify Connect device; must match --device-name in scripts/music.
default_device = "terminal-speaker"

enable_audio_visualization = true
# Draw the bars from Soloist's audio (added by this fork).
audio_visualization_capture_app = "soloist"

[layout]
playback_window_height = 6
```

### 4. Start everything with `scripts/music`

[`scripts/music`](scripts/music) starts both programs in the right order:

1. Starts Soloist as device `terminal-speaker`, unless it is already running.
2. Waits until Soloist has logged in, then makes it the active Spotify Connect device.
3. Starts `spotify_player`.
4. When the last `music` window closes, stops Soloist too. Several windows can be open at once; a shared lock keeps track of them.

Install it with `cp scripts/music ~/.local/bin/` and run `music` instead of `spotify_player`.
Soloist's log goes to `~/.cache/soloist-run.log`.

## Code changes

### Added: audio visualization for an external player

A new config option, `audio_visualization_capture_app`, names the player whose audio should feed the visualization.
`spotify_player` then records only that application's PipeWire output stream and draws the usual bar chart from it.

How it behaves:

- Only the named application's output is recorded. If its stream doesn't exist, nothing is recorded:
  the recorder is never allowed to fall back to the microphone or another app.
- The bars hide after 2 seconds of silence (pause, end of the queue) and come back when audio resumes.
- If the player restarts or replaces its audio stream, capture reconnects on its own.
- The option does nothing unless `enable_audio_visualization = true` and streaming is disabled,
  so the built-in player and the capture never feed the bars at the same time.

Requirements: Linux with PipeWire, and `pw-dump` and `pw-record` on `PATH` (Ubuntu/Debian package `pipewire-bin`).

| File                                                                   | Change                                                                                                                                                       |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `spotify_player/src/visualization_capture.rs`                          | New. Finds the app's PipeWire stream with `pw-dump`, records it with `pw-record`, feeds the analyzer, handles silence and reconnection. Includes unit tests. |
| `spotify_player/src/ui/streaming.rs`                                   | The FFT analysis moved out of `VisualizationSink` into a reusable `BandAnalyzer`. The built-in player's behaviour is unchanged.                              |
| `spotify_player/src/config/mod.rs`                                     | New `audio_visualization_capture_app` option (default: unset).                                                                                               |
| `spotify_player/src/main.rs`                                           | Starts the capture thread.                                                                                                                                   |
| `spotify_player/src/state/mod.rs`, `spotify_player/src/ui/playback.rs` | `is_local_streaming_active` renamed to `is_visualization_active`, since the audio may now come from another app.                                             |
| `scripts/music`                                                        | New. The launcher described in [Setup](#4-start-everything-with-scriptsmusic).                                                                               |
| `README.md`, `docs/config.md`, `FORK.md`                               | Document the fork and the new option.                                                                                                                        |

Verified with the same checks CI runs: `cargo fmt`, `cargo test` and `cargo clippy -D warnings`, with and without features.

### Fixed: playback stuck on a finished track

With playback on another device (Soloist) and `playback_refresh_duration_in_ms = 0`, the app only learns about a track change from one Web API request,
sent when its estimated progress reaches the end of the track.
Spotify often still reports the finished track at that moment, and the request was never repeated.
The playback window then stayed on the old track at full progress (for example `4:53/4:53`) while the next song played.

Now the request is repeated every second until Spotify reports a different track or playback stops.

| File                                    | Change                                                                    |
| --------------------------------------- | ------------------------------------------------------------------------- |
| `spotify_player/src/client/handlers.rs` | Re-fetch the playback every second while the current track is at its end. |

This is upstream code, so the fix would also suit an upstream PR.

## Known limitations

- **The built-in player stays unusable** on this account until Spotify changes its key delivery. Keep `enable_streaming = "Never"`.
- **Soloist reports that its client expires** (89 days left as of 2026-12-03, per `~/.cache/soloist-run.log`). Playback stops working when it does, until Soloist is updated.
- **The visualization capture is Linux + PipeWire only.**
- **Only one `spotify_player` window owns the CLI socket.** Others log `Failed to create a client socket ... Address already in use`, which is harmless.

## Keeping up with upstream

```sh
git remote add upstream https://github.com/aome510/spotify-player.git   # once
git fetch upstream
git merge upstream/master
```

Conflicts are most likely in `ui/streaming.rs`, because upstream's analysis code moved into `BandAnalyzer`.
After merging, rebuild with `--features image` (see [Setup](#1-build-with-cover-images)).
