# Architecture

This document covers the async coordination, playback state machine, and context-loading invariants in `spotify_player/src/`. Read it before modifying `client/`, `state/`, or `streaming.rs`.

## Request flow

```mermaid
flowchart LR
    Input["TUI events / media keys / player watcher"] -->|flume| D
    CLI["Running-app CLI playback / connect"] -->|flume| D
    Restart["Manual restart / invalid session"] --> Watcher["Session watcher"]
    Watcher -->|Reconnect| Init["Playback initialization"]
    Startup["Startup"] --> Init --> D
    Streaming["librespot events"] -->|Notify| D
    D["RequestDispatcher (Tokio)"] -->|Ordered player commands| API["AppClient"]
    D -->|Ordered edits per item or playlist| API
    D -->|Concurrent reads| API
    API -->|ClientResponse via JoinSet| D
    D -->|Publish current results| State["Arc&lt;State&gt;"]
    State --> UI["ratatui render thread"]
```

- Event/UI threads never await API calls. `AppClient::handle_request` takes captured inputs, not shared state. Only the dispatcher publishes playback results.
- Replace the current session only after the new connection succeeds. An invalid session must remain visible to the watcher so it retries a failed reconnect.
- Running-app CLI playback commands acknowledge enqueueing; `connect` waits for the transfer result. Standalone CLI commands execute directly.
- The ncspot HTTP middleware uses `Retry-After` on `429` responses to set a shared cooldown. Only GETs wait and retry; writes proceed immediately.

## Playback FIFO

```mermaid
flowchart TD
    Next["Read PlayerState when dequeued"] --> Write["Execute command and recovery"]
    Write -->|Pause, seek, volume, mute, shuffle, repeat| Apply["Apply PlaybackUpdate locally"]
    Apply -->|More commands| Next
    Apply -->|Queue empty| Background["Background GET after 1 s"]
    Background -->|New command cancels timer or GET| Next
    Background -->|Still owns task ID| Snapshot["Apply Spotify snapshot"]
    Write -->|Start, skip, transfer or recovery| Required["Required GET after 1 s"]
    Write -->|Start or follow-up shuffle failed| Keep["Keep last known playback"] --> Required
    Write -->|Active device not found| Clear["Clear missing playback"] --> Required
    Required -->|FIFO waits for result| Snapshot
    Snapshot -->|More commands| Next
```

- Keep relative offsets in `PlayerRequest` until execution. `PlaybackMetadata` is a temporary snapshot, not a second playback buffer.
- `PlaybackTask` is `Idle`, `Writing`, `Pending`, or `Reading`. Writes and **required** timers/reads block the FIFO; **background** timers/reads do not. Abort superseded background reads so they cannot accumulate during a cooldown, and check the task ID in case completion raced cancellation. Initialization starts as an immediate required read.
- Manual, periodic, and end-of-track reads start immediately when idle; otherwise they share pending work. Consume `playback_changed` only when idle: streaming events (including volume changes) during a delay or read retain one follow-up without moving the first deadline.
- Queue page requests and watcher polls share one in-flight queue read, independent of the playback FIFO. Release it on success, error, or cancellation.
- Spotify's playback API is eventually consistent. The one-second delay reduces stale reads but cannot guarantee freshness. Accept the returned snapshot even if it differs from local state. A failed required read clears playback before queued commands resume.

## Library and playlist edits

The dispatcher runs one edit at a time per library item (type and ID) or playlist contents (playlist ID). Following a playlist and editing its contents are independent. Queue conflicts in receive order before spawning tasks. Resolve `ToggleLiked` from local membership when its turn starts, after publishing the preceding result. A save includes its membership check; a playlist add includes removing existing occurrences and adding the item back.

Each active task ID owns its pending edits. On completion, including failure or cancellation, advance only that task's queue. Drain accepted edits on channel close. Reads, playback and unrelated edits remain independent. This orders dispatcher requests, not direct CLI writes, and does not revalidate playlist positions.

## Library reads

The dispatcher shares one read per library collection (playlists, saved albums, saved shows, followed artists). A successful membership edit or playlist creation cancels and replaces only an active read of that collection, so an interrupted startup load can still populate the other entries. Failed edits leave reads alone. During shutdown, revoke stale reads without starting replacements.

Cancellation can race completion. Only the current task ID may publish a collection, schedule its background file-cache write, or release ownership on failure or cancellation. These reads run independently of playback, playlist contexts, and the Liked Tracks refresh below.

## Context loading

```mermaid
flowchart TD
    Request["GetContext"] --> Check{"Cached or already loading?"}
    Check -->|Yes| Reuse["Reuse context or active load"]
    Check -->|No| Load["Register URI and task ID; fetch pages"]
    Load --> Owner{"Task still owns URI?"}
    Edit["Playlist edit or reconnect"] -->|Revoke ownership| Owner
    Owner -->|No| Drop["Discard stale result"]
    Owner -->|Yes| Publish["Publish to AppData"]
```

The dispatcher deduplicates a whole context load by URI, including all pages. Opening Liked Tracks refreshes both the ordered context and `UserData::saved_tracks`. Repeated requests during a load queue one follow-up; a library edit also invalidates the active result. Check task ownership before publishing to memory, then write the best-effort startup cache in the background.
