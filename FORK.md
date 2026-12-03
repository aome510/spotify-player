# About this fork

This is a personal fork of [aome510/spotify-player](https://github.com/aome510/spotify-player).
Everything in the upstream [README](README.md) still applies; this file lists only what the fork changes.

- **Forked from:** upstream `master` at `8d17ede` (v0.25.2 plus one fix, 2026-11-17)
- **Fork repository:** [ZyrusAlvez/spotify-player](https://github.com/ZyrusAlvez/spotify-player)

## Changes

### Added: audio visualization for an external player

**Problem.** Upstream draws the audio visualization only while the integrated librespot player is playing.
When librespot can't play audio (for example, every track fails with `error audio key` and is skipped),
the usual workaround is to turn streaming off and let another Spotify Connect player on the same machine,
such as Soloist or `spotifyd`, play the audio. The visualization then never appears.

**Change.** A new config option, `audio_visualization_capture_app`, names that player's process.
`spotify_player` then records only that application's audio output through PipeWire and draws the usual bar chart from it.

```toml
enable_streaming = "Never"
enable_audio_visualization = true
audio_visualization_capture_app = "soloist"
```

How it behaves:

- Only the named application's output stream is recorded. If the stream doesn't exist, nothing is recorded:
  the recorder is never allowed to fall back to the microphone or another app.
- The bars hide after 2 seconds of silence (pause, end of the queue) and come back when audio resumes.
- If the player restarts or replaces its audio stream, capture reconnects on its own.
- The option does nothing unless `enable_audio_visualization = true` and streaming is disabled,
  so the integrated player and the capture never feed the bars at the same time.

Requirements: Linux with PipeWire, `pw-dump` and `pw-record` on `PATH` (Ubuntu/Debian package `pipewire-bin`),
and a build with the `streaming` feature (on by default).

Code:

| File                                                                   | Change                                                                                                                                                       |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `spotify_player/src/visualization_capture.rs`                          | New. Finds the app's PipeWire stream with `pw-dump`, records it with `pw-record`, feeds the analyzer, handles silence and reconnection. Includes unit tests. |
| `spotify_player/src/ui/streaming.rs`                                   | The FFT analysis moved out of `VisualizationSink` into a reusable `BandAnalyzer`. The integrated player's behaviour is unchanged.                            |
| `spotify_player/src/config/mod.rs`                                     | New `audio_visualization_capture_app` option (default: unset).                                                                                               |
| `spotify_player/src/main.rs`                                           | Starts the capture thread.                                                                                                                                   |
| `spotify_player/src/state/mod.rs`, `spotify_player/src/ui/playback.rs` | `is_local_streaming_active` renamed to `is_visualization_active`, since the audio may now come from another app.                                             |
| `README.md`, `docs/config.md`                                          | Document the option.                                                                                                                                         |

## Building

The fork builds like upstream. To get cover images as well:

```sh
cargo build --release --locked --features image
```

Linux build dependencies: `libssl-dev libasound2-dev libdbus-1-dev pkg-config`.

## Keeping up with upstream

```sh
git remote add upstream https://github.com/aome510/spotify-player.git   # once
git fetch upstream
git merge upstream/master
```

Conflicts are most likely in `ui/streaming.rs`, because upstream's version of the analysis code moved into `BandAnalyzer`.
