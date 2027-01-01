# spotify_player

## Table of Contents

- [Introduction](#introduction)
- [Examples](#examples)
- [Installation](#installation)
- [Authentication](#authentication)
  - [How authentication works](#how-authentication-works)
  - [Why you may be asked to authenticate multiple times](#why-you-may-be-asked-to-authenticate-multiple-times)
  - [Client ID and rate limits](#client-id-and-rate-limits)
  - [Using a custom client ID](#using-a-custom-client-id)
- [Features](#features)
  - [Spotify Connect](#spotify-connect)
  - [Streaming](#streaming)
  - [Audio Visualization](#audio-visualization)
  - [Media Control](#media-control)
  - [Image](#image)
  - [Notify](#notify)
  - [Mouse support](#mouse-support)
  - [Daemon](#daemon)
  - [Fuzzy search](#fuzzy-search)
  - [CLI commands](#cli-commands)
- [Commands](#commands)
  - [Playback commands and refreshes](#playback-commands-and-refreshes)
- [Configurations](#configurations)
- [Caches](#caches)
  - [Logging](#logging)
- [Acknowledgement](#acknowledgement)

## Introduction

`spotify_player` is a fast, easy to use, and configurable terminal music player.

**Features**

- Minimalist UI with an intuitive paging and popup system.
- Highly [configurable](https://github.com/aome510/spotify-player/blob/master/docs/config.md)
- Feature parity with the official Spotify application.
- Support remote control with [Spotify Connect](#spotify-connect).
- Support [streaming](#streaming) songs directly from the terminal.
- Support [audio visualization](#audio-visualization).
- Support synced lyrics.
- Support [cross-platform media control](#media-control).
- Support [image rendering](#image).
- Support [desktop notification](#notify).
- Support running the application as [a daemon](#daemon)
- Offer a wide range of [CLI commands](#cli-commands)

## Examples

A demo of `spotify_player` `v0.5.0-pre-release` on [youtube](https://www.youtube.com/watch/Jbfe9GLNWbA) or on [asciicast](https://asciinema.org/a/446913):

Checkout [examples/README.md](https://github.com/aome510/spotify-player/blob/master/examples/README.md) for more examples.

## Installation

By default, the application's installed binary is `spotify_player`.

### Requirements

A Spotify Premium account is **required**.

#### Dependencies

##### Windows and MacOS

- [Rust and cargo](https://www.rust-lang.org/tools/install) as the build dependencies

##### Linux

- [Rust and cargo](https://www.rust-lang.org/tools/install) as the build dependencies
- install `openssl`, `alsa-lib` (`streaming` feature), `libdbus` (`media-control` feature).
  - For example, on Debian based systems, run the below command to install application's dependencies:

    ```shell
    sudo apt install libssl-dev libasound2-dev libdbus-1-dev
    ```

  - On RHEL/Fedora based systems, run the below command to install application's dependencies :

    ```shell
    sudo dnf install openssl-devel alsa-lib-devel dbus-devel
    ```

    or if you're using `yum`:

    ```shell
    sudo yum install openssl-devel alsa-lib-devel dbus-devel
    ```

##### Termux (Android)

- Two default components require a JVM context that Termux processes don't have:
  the default TLS backend (`rustls-platform-verifier`, panics during the auth
  token exchange) and the rodio audio backend (cpal's AAudio host, panics when
  streaming starts). Build with the `native-tls` feature and the pulseaudio
  backend instead:

  ```shell
  pkg install rust openssl pulseaudio
  cargo install spotify_player --no-default-features --features pulseaudio-backend,media-control,native-tls
  ```

  This makes authentication, the Web API, and remote device control work. Integrated
  streaming additionally requires patching librespot's compile-time OS identity
  (`librespot-core`'s `config::OS`) to `"linux"` via `[patch.crates-io]`, because
  librespot built for `target_os = "android"` presents the Android-app identity, which
  Spotify rejects for keymaster-minted credentials.

### Binaries

Application's prebuilt binaries can be found in the [Releases Page](https://github.com/aome510/spotify-player/releases).

**Note**: to run the application, Linux systems need to install additional dependencies as specified in the [Dependencies section](#linux).

### Homebrew

Run `brew install spotify_player` to install the application.

### Scoop

Run `scoop install spotify-player` to install the application.

### Cargo

Install via Cargo:

```
cargo install spotify_player --locked
```

### Arch Linux

Install via Arch Linux:

```
pacman -S spotify-player
```

**Note**: Defaults to PulseAudio/Pipewire. For a different backend, modify the [official PKGBUILD](https://gitlab.archlinux.org/archlinux/packaging/packages/spotify-player) and rebuild manually. See [Audio Backends](#audio-backend).

### Void Linux

Install via Void Linux:

```
xbps-install -S spotify-player
```

### FreeBSD

Install via FreeBSD:

```
pkg install spotify-player
```

### NetBSD

Install via NetBSD:

```
pkgin install spotify-player
```

Build from source on NetBSD:

```
cd /usr/pkgsrc/audio/spotify-player
make install
```

### NixOS

[spotify-player](https://search.nixos.org/packages?channel=unstable&show=spotify-player&from=0&size=50&sort=relevance&type=packages&query=spotify-player) is available as a Nix package. Install via:

```
nix-shell -p spotify-player
```

To build from source locally, run `nix-shell` in the root of the source checkout. The provided `shell.nix` will install prerequisites.

### Docker

**Note**: The streaming feature is disabled in the Docker image.

Download the latest Docker image:

```
docker pull aome510/spotify_player:latest
```

Run the Docker container:

```
docker run --rm -it aome510/spotify_player:latest
```

To use your local config and cache folders:

```
docker run --rm \
-v $APP_CONFIG_FOLDER:/app/config/ \
-v $APP_CACHE_FOLDER:/app/cache/ \
-it aome510/spotify_player:latest
```

## Authentication

`spotify_player` requires a **Spotify Premium** account and authenticates against the Spotify Web API using the [OAuth 2.0 authorization code flow with PKCE](https://developer.spotify.com/documentation/web-api/tutorials/code-pkce-flow). No client secret is stored or required.

The simplest way to authenticate is to just **run the application** — on first use it prompts for whichever credentials are not yet cached. Each prompt opens the Spotify authorization page in your browser; after you approve access, Spotify redirects to a local loopback address (`http://127.0.0.1:8989/ncspot_login` for ncspot's client ID, otherwise `login_redirect_uri`, default `http://127.0.0.1:8989/login`) where `spotify_player` captures the authorization code and exchanges it for an access token. Credentials are cached in the application's [cache folder](#caches), so this is a one-time step per machine.

Alternatively, run the `spotify_player authenticate` CLI command to authenticate all required credentials up front — useful for setting things up ahead of a [daemon](#daemon) or headless launch. Unlike a normal launch, `authenticate` always forces fresh interactive logins, ignoring cached credentials, so it can also be used to re-authenticate from scratch.

### How authentication works

Two kinds of credentials are involved:

- One or two **Web API tokens**, used for REST calls (playback control, library, search, playlists, etc.). The default setup uses ncspot's client ID. When a custom `client_id` is configured, its token is used first and a separate ncspot token provides fallback access.
- A **librespot session**, used for the [streaming](#streaming) feature (direct playback and Spotify Connect device registration).

They authenticate through your Spotify account; the _client ID_ presented to Spotify differs between credentials (see below).

### Why you may be asked to authenticate multiple times

With the [streaming](#streaming) feature enabled (the default), the first launch normally opens the Spotify authorization page **twice**, in this order:

1. The **Web API token**, presented under the configured `client_id` (ncspot's by default). This is cached as `<client_id>_token.json`.
2. The **librespot session** credentials, presented under Spotify's official client ID. These are cached as `credentials.json`.

These are two independent OAuth flows with two different client IDs, so Spotify requires a separate approval for each, and each credential is cached separately in the [cache folder](#caches). This is a one-time step per machine — subsequent launches reuse and silently refresh them unless a cache is cleared or a credential is revoked.

When a custom `client_id` is configured, an ncspot fallback Web API token is also requested and cached as `<ncspot_client_id>_token.json`. Like the default ncspot client, it always uses `http://127.0.0.1:8989/ncspot_login`; `login_redirect_uri` applies only to the custom client and the librespot session. A custom setup with streaming enabled can therefore require three approvals on first launch. Web API token cache filenames include their client IDs, so changing `client_id` requires a new approval instead of reusing a token issued to another client.

A fallback ncspot client is integrated since the custom client might not be registered with [extended quota mode](https://developer.spotify.com/documentation/web-api/concepts/quota-modes) and could therefore doesn't have access to [certain endpoints](https://developer.spotify.com/blog/2024-11-27-changes-to-the-web-api).

The `spotify_player authenticate` command runs every required flow in one go, forcing a fresh login for each. Without streaming, the librespot flow is omitted, leaving one Web API approval for the default setup or two for a custom-client setup.

### Client ID and rate limits

Every request to the Spotify Web API is attributed to a Spotify _application_, identified by a **client ID**. The client ID — not your account — determines the [API quota](https://developer.spotify.com/documentation/web-api/concepts/rate-limits) you are subject to.

By default, `spotify_player` uses [ncspot](https://github.com/hrkfdn/ncspot)'s client ID. This client ID is shared by many users, so its API quota can be exhausted by aggregate usage and cause `429 Too Many Requests` responses. **Registering and configuring your own client ID is strongly recommended** so routine requests use a quota dedicated to your Spotify application.

The ncspot client ID remains available as a fallback because it is registered in [extended quota mode](https://developer.spotify.com/documentation/web-api/concepts/quota-modes) and predates Spotify's [November 2024 Web API changes](https://developer.spotify.com/blog/2024-11-27-changes-to-the-web-api). It can access endpoints (browse, personalized content, generated playlists, …) that newly-registered applications can no longer use.

When a custom `client_id` is configured, `spotify-player` sends most Web API requests through that client first. If Spotify returns a `4xx` response, `spotify-player` retries the request once through ncspot, except for `404 Not Found` responses from `/me/player` and its subpaths. These can indicate an inactive device, so `spotify-player` handles them directly. Successful requests and failures outside the `4xx` range do not trigger fallback.

The dispatcher coalesces duplicate context loads, playback refreshes, and queue refreshes. Playlist, album, and show loads reuse the first page returned with metadata. Playlist requests fetch up to 100 items per page. Artist album requests use 10 items per page with a custom client to accommodate Spotify's development-mode limits, or 50 when routed directly to ncspot.

When Spotify rate-limits the ncspot client, new GET requests wait for the `Retry-After` period to expire. The client retries rate-limited GET requests up to twice by default. This policy never delays or retries writes and does not apply to the custom client. Configure the ncspot retry count with [`api_rate_limit_retries`](docs/config.md#general).

### Using a custom client ID

Use a custom client ID to avoid competing for the shared ncspot client's rate limit. Most requests will be attributed to your own Spotify application instead. Newly registered applications use restricted default quota mode, so endpoints unavailable to the custom client transparently fall back to ncspot.

To configure one, [register an application](https://developer.spotify.com/dashboard) on the Spotify developer dashboard, add your `login_redirect_uri` (default `http://127.0.0.1:8989/login`) to the app's allowed redirect URIs, then set `client_id` (or `client_id_command`) in `app.toml`. See the [Client id command](https://github.com/aome510/spotify-player/blob/master/docs/config.md#client-id-command) section of the configuration docs for details.

After changing the client ID, re-run `spotify_player authenticate` to refresh the custom and fallback tokens.

## Features

### Spotify Connect

Control Spotify remotely with [Spotify Connect](https://support.spotify.com/us/article/spotify-connect/). Press **D** to list devices, then **enter** to connect.

### Streaming

Stream music directly from the terminal. The streaming feature is enabled by default and uses the `rodio-backend` audio backend unless otherwise specified.

The app uses [librespot](https://github.com/librespot-org/librespot) to create an integrated Spotify client, registering a `spotify-player` device accessible via Spotify Connect.

Use [`player_event_hook_command`](docs/config.md#player-event-hook-command) to run a script on playback events. When the integrated player's volume changes, the script receives `VolumeChanged` and the new volume as a percentage (`0` to `100`).

#### Audio backend

Default audio backend is [rodio](https://github.com/RustAudio/rodio). Available backends:

- `alsa-backend`
- `pulseaudio-backend`
- `rodio-backend`
- `portaudio-backend`
- `jackaudio-backend`
- `rodiojack-backend`
- `sdl-backend`
- `gstreamer-backend`

To use a different audio backend, specify the `--features` option when building. For example:

```shell
cargo install spotify_player --no-default-features --features pulseaudio-backend
```

**Notes**:

- Use `--no-default-features` to disable the default `rodio-backend`.
- Additional dependencies may be required for some backends. See [Librespot documentation](https://github.com/librespot-org/librespot/wiki/Compiling#general-dependencies).

To disable streaming, build with:

```shell
cargo install spotify_player --no-default-features
```

### Audio Visualization

Real-time audio visualization is displayed in the playback window as a frequency bar chart (log-scale, from 30 Hz on the left to 16 kHz on the right) while music is streamed locally via the integrated [librespot](https://github.com/librespot-org/librespot) player. The visualization area is hidden when playback is on an external Spotify Connect device or when the playback is not playing.

Set `enable_audio_visualization` to `true` in your config to enable this feature. The bars are colored by amplitude using the active theme's `visualization` component style (`low`/`mid`/`high` colors); see [config docs](https://github.com/aome510/spotify-player/blob/master/docs/config.md).

The player estimates how much audio is queued for playback. If the bars still run ahead of the sound, for example with Bluetooth headphones, set `audio_visualization_delay_ms` to the extra delay in milliseconds (default `0`, maximum `5000`). This delays only the bars, not the audio.

If the audio backend resamples the stream (for example, from 44.1 to 48 kHz), the bars may gradually drift out of sync during continuous playback. A fixed delay compensates for constant latency, not drift.

![Audio Visualization](https://github.com/user-attachments/assets/8c21c1b0-5276-4a9e-b719-e0c2bd555537)

### Media Control

Media control is enabled by default. Set `enable_media_control` to `true` in your config to use it. See [config docs](https://github.com/aome510/spotify-player/blob/master/docs/config.md#media-control).

Media control uses [MPRIS DBus](https://wiki.archlinux.org/title/MPRIS) on Linux and OS window events on Windows and macOS.

### Image

To enable image rendering, build with the `image` feature (disabled by default):

```shell
cargo install spotify_player --features image
```

Image rendering is powered by [`ratatui-image`](https://github.com/benjajaja/ratatui-image), which auto-detects the terminal's graphics protocol (Kitty, iTerm2, Sixel) on startup. Terminals without any graphics protocol support fall back to [block characters](https://en.wikipedia.org/wiki/Block_Elements).

**Notes**:

- For tracks, `spotify_player` prefers square artwork from the current release, even when Spotify lists a music video frame first.
- By default, the cover area adapts to the image's aspect ratio and uses at most half the playback window's columns. Set `cover_img_length` to a non-zero value to keep the text at a fixed position.
- Protocol detection queries the terminal via stdio. In nested terminals (e.g. Neovim's floating terminal), the query does not reach the outer terminal emulator, so the protocol falls back to block characters.

Image rendering examples:

- iTerm2:

![iTerm2](https://user-images.githubusercontent.com/40011582/172966798-0aadc431-b0c3-4433-adf3-7526684fc2a0.png)

- Kitty:

![kitty](https://user-images.githubusercontent.com/40011582/172967028-8cfb2daa-1642-499a-a5bf-8ed77f2b3fac.png)

- Sixel (`foot` terminal):

![sixel](https://user-images.githubusercontent.com/40011582/219880331-58ac1c30-bbb0-4c99-a6cc-e5b7c9c81455.png)

- Others:

![others](https://user-images.githubusercontent.com/40011582/172967325-d2098037-e19e-440a-a38a-5b076253ecb1.png)

#### Pixelate

For a pixelated look, enable the `pixelate` feature (also enables `image`):

```shell
cargo install spotify_player --features pixelate
```

Adjust the pixelation with the `cover_img_pixels` config option.

| `cover_img_pixels` | `8`                                                                                                                 | `16`                                                                                                                  | `32`                                                                                                                  | `64`                                                                                                                  |
| ------------------ | ------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| example            | <img width="100" alt="8x8" src="https://github.com/user-attachments/assets/4137aaea-ce28-4019-8cd5-2d14327e72e4" /> | <img width="100" alt="16x16" src="https://github.com/user-attachments/assets/0ca94748-093a-468c-8fb3-1f5639666eb6" /> | <img width="100" alt="32x32" src="https://github.com/user-attachments/assets/f5d0f2da-0439-47e4-91c9-3a2aa73ac90c" /> | <img width="100" alt="64x64" src="https://github.com/user-attachments/assets/d06ef731-38fa-424d-9672-313f56c193d0" /> |

To temporarily disable pixelation, set `cover_img_pixels` to a high value (e.g., `512`).

### Notify

To enable desktop notifications, build with the `notify` feature (disabled by default):

```shell
cargo install spotify_player --features notify
```

Notifications still show the track or episode text when cover art is unavailable. Notification support is limited on macOS and Windows compared to Linux.

On macOS, notifications are sent on behalf of the app that launched `spotify_player` (e.g. your terminal), so that app needs notification permission in System Settings. When it can't be detected (e.g. over SSH), Terminal is used. Under `tmux`, notifications are sent on behalf of the terminal that started the `tmux` server.

### Mouse support

Mouse support: You can seek to a position in the playback by left-clicking the progress bar.

### Daemon

To enable daemon mode, build with the `daemon` feature (disabled by default):

```shell
cargo install spotify_player --features daemon
```

Run as a daemon with `-d` or `--daemon`: `spotify_player -d`.

**Notes**:

- Daemon mode is not supported on Windows.
- Daemon mode requires streaming and an audio backend.
- On macOS (including Sonoma and newer), daemon mode does not work with the `notify` or media control features due to OS restrictions on forked processes. To use daemon mode on macOS, disable them:

  ```shell
  cargo install spotify_player --no-default-features --features daemon,rodio-backend
  ```

  As an alternative to the `notify` feature, use [`player_event_hook_command`](docs/config.md#player-event-hook-command) to run a notification tool (e.g. [`terminal-notifier`](https://github.com/julienXX/terminal-notifier) or [`alerter`](https://github.com/vjeantet/alerter)) on player events.

### Fuzzy search

To enable [fuzzy search](https://en.wikipedia.org/wiki/Approximate_string_matching), build with the `fzf` feature (disabled by default).

### CLI Commands

`spotify_player` provides several CLI commands for interacting with Spotify:

- `get`: Get Spotify data (playlist/album/artist data, user's data, etc)
- `playback`: Interact with playback (start, play-pause, next, etc). When the app is running, the CLI rejects volume changes or seeks if the app doesn't know the current volume or position, respectively.
- `search`: Search spotify
- `connect`: Connect to a Spotify device
- `like`: Like currently playing track
- `authenticate`: Authenticate the application
- `playlist`: Playlist editing (new, delete, import, fork, edit, etc)

Example: add a track or an album to a playlist, each given by ID or name (`delete` removes it):

```sh
spotify_player playlist edit add --playlist-name "My playlist" --track-name "The Wolven Storm"
spotify_player playlist edit add --playlist-id <playlist-id> --album-id <album-id>
```

Playlist names are matched exactly against the user's own playlists. Track and album names take the first search result.

For more details, run `spotify_player -h` or `spotify_player {command} -h`.

**Notes**

- On first use, run `spotify_player authenticate` to authenticate the app.
- CLI commands communicate with a client socket on port `client_port` (default: `8080`). If no instance is running, a new client is started, which may increase latency.

#### Scripting

The command-line interface is script-friendly. Use the `search` subcommand to retrieve Spotify data in JSON format, which can be processed with tools like [jq](https://jqlang.github.io/jq/).

Example: Start playback for the first track from a search query:

```sh
read -p "Search spotify: " query
spotify_player playback start track --id $(spotify_player search "$query" | jq '.tracks.[0].id' | xargs)
```

## Commands

Press `?` or `C-h` to open the shortcut help page (default for `OpenCommandHelp`).

**Tips**:

- Use the `Search` command to search in the shortcut help page and other pages.
- If the playback display looks out of date, press `r` to [refresh playback](#playback-commands-and-refreshes).
- `RestartIntegratedClient` is useful for switching audio devices without restarting the app.

List of supported commands:

| Command                         | Description                                                                                         | Default shortcuts  |
| ------------------------------- | --------------------------------------------------------------------------------------------------- | ------------------ |
| `NextTrack`                     | next track                                                                                          | `n`                |
| `PreviousTrack`                 | previous track                                                                                      | `p`                |
| `ResumePause`                   | resume/pause based on the current playback                                                          | `space`            |
| `PlayRandom`                    | play a random track in the current context                                                          | `.`                |
| `Repeat`                        | cycle the repeat mode                                                                               | `C-r`              |
| `Shuffle`                       | toggle the shuffle mode                                                                             | `C-s`              |
| `VolumeChange`                  | change playback volume by an offset (default shortcuts use 5%)                                      | `+`, `-`           |
| `Mute`                          | toggle playback volume between 0% and previous level                                                | `_`                |
| `SeekStart`                     | seek start of current track                                                                         | `^`                |
| `SeekForward`                   | seek forward by a duration in seconds (defaults to `seek_duration_secs`, supports vim-style count)  | `>`                |
| `SeekBackward`                  | seek backward by a duration in seconds (defaults to `seek_duration_secs`, supports vim-style count) | `<`                |
| `Quit`                          | quit the application                                                                                | `C-c`, `q`         |
| `ClosePopup`                    | close a popup                                                                                       | `esc`              |
| `SelectNextOrScrollDown`        | select the next item in a list/table or scroll down (supports vim-style count: 5j)                  | `j`, `C-n`, `down` |
| `SelectPreviousOrScrollUp`      | select the previous item in a list/table or scroll up (supports vim-style count: 10k)               | `k`, `C-p`, `up`   |
| `PageSelectNextOrScrollDown`    | select the next page item in a list/table or scroll a page down (supports vim-style count: 3C-f)    | `page_down`, `C-f` |
| `PageSelectPreviousOrScrollUp`  | select the previous page item in a list/table or scroll a page up (supports vim-style count: 2C-b)  | `page_up`, `C-b`   |
| `SelectFirstOrScrollToTop`      | select the first item in a list/table or scroll to the top                                          | `g g`              |
| `SelectLastOrScrollToBottom`    | select the last item in a list/table or scroll to the bottom                                        | `G`, `end`         |
| `ChooseSelected`                | choose the selected item                                                                            | `enter`            |
| `RefreshPlayback`               | manually refresh the current playback                                                               | `r`                |
| `RestartIntegratedClient`       | restart the integrated client (`streaming` feature only)                                            | `R`                |
| `ShowActionsOnSelectedItem`     | open a popup showing actions on a selected item                                                     | `g a`, `C-space`   |
| `ShowActionsOnCurrentTrack`     | open a popup showing actions on the current track                                                   | `a`                |
| `ShowActionsOnCurrentContext`   | open a popup showing actions on the current context                                                 | `A`                |
| `AddSelectedItemToQueue`        | add the selected item to queue                                                                      | `Z`, `C-z`         |
| `FocusNextWindow`               | focus the next focusable window (if any)                                                            | `tab`              |
| `FocusPreviousWindow`           | focus the previous focusable window (if any)                                                        | `backtab`          |
| `SwitchTheme`                   | open a popup for switching theme                                                                    | `T`                |
| `SwitchDevice`                  | open a popup for switching device                                                                   | `D`                |
| `Search`                        | open a popup for searching in the current page                                                      | `/`                |
| `BrowseUserPlaylists`           | open a popup for browsing user's playlists                                                          | `u p`              |
| `BrowseUserFollowedArtists`     | open a popup for browsing user's followed artists                                                   | `u a`              |
| `BrowseUserSavedAlbums`         | open a popup for browsing user's saved albums                                                       | `u A`              |
| `CurrentlyPlayingContextPage`   | go to the currently playing context page                                                            | `g space`          |
| `TopTrackPage`                  | go to the user top track page                                                                       | `g t`              |
| `RecentlyPlayedTrackPage`       | go to the user recently played track page                                                           | `g r`              |
| `LikedTrackPage`                | go to the user liked track page                                                                     | `g y`              |
| `LyricsPage`                    | go to the lyrics page of the current track                                                          | `g L`, `l`         |
| `FollowLyrics`                  | scroll the lyrics page back to the playing line and follow it                                       | `f`                |
| `LibraryPage`                   | go to the user library page                                                                         | `g l`              |
| `SearchPage`                    | go to the search page                                                                               | `g s`              |
| `BrowsePage`                    | go to the browse page                                                                               | `g b`              |
| `Queue`                         | go to the queue page                                                                                | `z`                |
| `OpenCommandHelp`               | go to the command help page                                                                         | `?`, `C-h`         |
| `PreviousPage`                  | go to the previous page                                                                             | `backspace`, `C-q` |
| `OpenLogs`                      | go the the application logs page                                                                    | `g o`              |
| `OpenSpotifyLinkFromClipboard`  | open a Spotify link from clipboard                                                                  | `O`                |
| `SortTrackByTitle`              | sort the track table (if any) by track's title                                                      | `s t`              |
| `SortTrackByArtists`            | sort the track table (if any) by track's artists                                                    | `s a`              |
| `SortTrackByAlbum`              | sort the track table (if any) by track's album                                                      | `s A`              |
| `SortTrackByAddedDate`          | sort the track table (if any) by track's added date                                                 | `s D`              |
| `SortTrackByDuration`           | sort the track table (if any) by track's duration                                                   | `s d`              |
| `SortLibraryAlphabetically`     | sort the library alphabetically                                                                     | `s l a`            |
| `SortLibraryByRecent`           | sort the library (playlists and albums) by recently added items                                     | `s l r`            |
| `ReverseTrackOrder`             | reverse the order of the track table (if any)                                                       | `s r`              |
| `MovePlaylistItemUp`            | move playlist item up one position                                                                  | `C-k`              |
| `MovePlaylistItemDown`          | move playlist item down one position                                                                | `C-j`              |
| `CreatePlaylist`                | create a new playlist                                                                               | `N`                |
| `JumpToCurrentTrackInContext`   | jump to the current track in the context                                                            | `g c`              |
| `JumpToHighlightTrackInContext` | jump to the currently highlighted search result in the context                                      | `C-g`              |

To add or modify shortcuts, see the [keymaps section](https://github.com/aome510/spotify-player/blob/master/docs/config.md#keymaps).

### Playback commands and refreshes

The running app executes playback commands in order, including those from the CLI and media keys. The TUI queues relative volume changes and seeks even when the current volume or position is unknown. It uses the value available when the command runs, so a seek after a skip applies to the new track.

- After starting or skipping a track or switching devices, the app waits one second and refreshes playback from Spotify before running the next command. Otherwise, it refreshes once, one second after the last command finishes.
- A new playback command cancels a pending background refresh, so outdated requests don't pile up while Spotify is rate-limiting the app.
- If starting playback or setting shuffle immediately afterward fails, the app shows the last known playback until the refresh, unless Spotify reports that the active device is missing.
- Manual (`r`, `RefreshPlayback`) and periodic refreshes run immediately when idle. If a command or refresh is in progress or a refresh is scheduled, they share the next or ongoing refresh.
- Changes reported by the integrated player, including volume changes, trigger a refresh after one second. Changes during the delay or refresh trigger one follow-up a second after that refresh finishes, without postponing it.

Spotify can still report the previous track, device, or settings after acknowledging a change. If the display is still out of date after a refresh, press `r` again.

### Actions

Not all actions are available for every Spotify item. To see available actions, use `ShowActionsOnCurrentTrack` or `ShowActionsOnSelectedItem`, then press enter to trigger the action. Some actions may not appear in the popup but can be bound to shortcuts.

The TUI runs library edits for the same item in order. `ToggleLiked` uses the local liked status when its turn starts. Adds, removals and moves within one playlist also run in order, but moves still use the positions selected when you requested them. Edits to other items or playlists don't have to wait.

List of available actions:

- `GoToArtist`
- `GoToAlbum`
- `GoToRadio`
- `GoToShow`
- `AddToLibrary`
- `AddToPlaylist`
- `AddToQueue`
- `AddToLiked`
- `DeleteFromLiked`
- `DeleteFromLibrary`
- `DeleteFromPlaylist`
- `ShowActionsOnAlbum`
- `ShowActionsOnArtist`
- `ShowActionsOnShow`
- `ToggleLiked`
- `CopyLink`
- `Follow`
- `Unfollow`

Actions can also be bound to shortcuts. To add new shortcuts, see the [actions section](https://github.com/aome510/spotify-player/blob/master/docs/config.md#actions).

### Search Page

When entering the search page, focus is on the search input. Enter text, use `backspace` to delete, and `enter` to search.

To move focus from the search input to other windows (track results, album results, etc.), use `FocusNextWindow` or `FocusPreviousWindow`.

## Configurations

By default, configuration files are located in `$HOME/.config/spotify-player`. Change this with `-c <FOLDER_PATH>` or `--config-folder <FOLDER_PATH>`.

If no configuration file is found, one will be created with default values.

See [configuration documentation](https://github.com/aome510/spotify-player/blob/master/docs/config.md) for details on available options.

## Caches

By default, cache files are stored in `$HOME/.cache/spotify-player` (logs, credentials, audio cache, etc.). Change this with `-C <FOLDER_PATH>` or `--cache-folder <FOLDER_PATH>`.

The app uses cached library data to speed up startup. It may show older data until the next successful refresh from Spotify. The app displays refreshed data without waiting for the cache to be written to disk.

If you save or remove an album or show, follow or unfollow an artist or playlist, or create a playlist while the list is loading, the app restarts that list's refresh after the edit succeeds. This prevents the earlier response from undoing the edit on screen.

### Logging

Logs are stored in `$APP_CACHE_FOLDER/spotify-player-*.log`. For debugging or issues, check the backtrace file in `$APP_CACHE_FOLDER/spotify-player-*.backtrace`.

Set `RUST_LOG` to control [logging filters](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html). The default is `spotify_player=info,librespot=info`.

## Acknowledgement

`spotify_player` is written in [Rust](https://www.rust-lang.org) and built on top of libraries like [ratatui](https://github.com/ratatui/ratatui), [rspotify](https://github.com/ramsayleung/rspotify), [librespot](https://github.com/librespot-org/librespot), and more. It is inspired by [spotify-tui](https://github.com/Rigellute/spotify-tui) and [ncspot](https://github.com/hrkfdn/ncspot).
