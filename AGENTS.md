# AGENTS.md

`spotify-player` is a Rust terminal client for Spotify Premium. It supports remote playback control, local streaming via librespot, a TUI, a CLI, and daemon mode.

## Engineering principles

- Prefer the simplest design that satisfies the current requirements. Reuse existing mechanisms before adding abstractions, dependencies, or synchronization.
- Identify who owns each piece of state, who can update it, and when it becomes invalid. Avoid a second source of truth.
- Match guarantees to the data. For example, stale results must not overwrite live state, but a failed startup cache write should only log a warning.

## Implementation workflow

Keep routine edits lightweight. Use the full workflow for architectural changes, cross-module behavior, concurrency, lifecycle changes, or other work with significant regression risk.

- Trace the affected paths. Identify what must change, what must stay the same, and how to verify both.
- Clarify unresolved decisions that affect scope or user-visible behavior.
- Plan the smallest coherent change, check it against the [architecture](#architecture), and implement it with focused tests.

### Automatic review and refinement

Review and refine the implementation without waiting for a separate request.

```mermaid
flowchart TD
    Implement --> Review
    Review --> Blockers{Blocking findings?}
    Blockers -->|Yes| Resolve{Can make progress?}
    Resolve -->|Yes| Fix[Fix and verify] --> Review
    Resolve -->|No| Stop[Report unresolved blocker]
    Blockers -->|No| Cleanup[Simplify and clean up]
    Cleanup --> Final[Final review and verification]
    Final --> Recheck{Blocking findings?}
    Recheck -->|Yes| Resolve
    Recheck -->|No| Done[Ready for handoff]
```

- **Review:** Check behavior, architectural invariants, and test coverage. Consider an independent review for high-risk changes.
- **Async work:** Trace failure, cancellation, and reconnect paths. Verify that late results and retired connections cannot modify replacement state.
- **Fix and verify:** Fix in-scope blockers, rerun affected checks, and review the fixes. If attempts stop producing new evidence or progress, report the blocker and the decision or verification needed to proceed.
- **Simplify and clean up:** Remove unnecessary abstractions, state, dependencies, duplication, and redundant tests. Preserve useful rationale and behavioral coverage. Leave simple code and unrelated work alone.
- **Final review:** Recheck the complete change after cleanup and run the [applicable checks](#running-checks). Return to the fix step if new blockers emerge.

### Review criteria

- **Blockers:** Identify the trigger, violated requirement or invariant, and concrete impact. Support the finding with a reproduction, test, or code path.
- **Follow-ups:** Separate optional improvements and unrelated pre-existing issues from regressions. Don't treat a documented trade-off as a defect unless the change breaks its assumptions.

## Architecture

### Responsibilities in `spotify_player/src/`

- `client/dispatcher.rs` coordinates requests, timers, and result publication. `client/mod.rs` executes API calls and playback recovery.
- `client/handlers.rs` watches for reconnects and refreshes. `client/spotify.rs` replaces sessions and routes API calls.
- `state/` holds shared playback, library caches, and UI state. `event/` handles input; `ui/` renders the TUI.
- `streaming.rs` sets up local playback. Each connection owns its visualization state in `ui/streaming.rs`. `media_control.rs` handles OS media controls.
- `cli/` supports both standalone execution and loopback UDP requests to a running instance.
- `config/` loads settings once; read them via `config::get_config()`. `command.rs`, `key.rs`, and `config/keymap.rs` define commands and bindings.

### Request flow

```mermaid
flowchart LR
    Input["TUI events / media keys / player watcher"] -->|flume| D
    CLI["Running-app CLI playback / connect"] -->|flume| D
    Restart["Manual restart / invalid session"] --> Watcher["Session watcher"]
    Watcher -->|Reconnect| Init["Playback initialization"]
    Startup["Startup"] --> Init --> D
    Streaming["librespot events"] -->|Notify| D
    D["RequestDispatcher (Tokio)"] -->|Ordered player commands| API["AppClient"]
    D -->|Concurrent catalog and library work| API
    API -->|ClientResponse via JoinSet| D
    D -->|Publish current results| State["Arc&lt;State&gt;"]
    State --> UI["ratatui render thread"]
```

- Event/UI threads never await API calls. `AppClient::handle_request` takes captured inputs, not shared state. Only the dispatcher publishes playback results.
- Replace the current session only after the new connection succeeds. An invalid session must remain visible to the watcher so it retries a failed reconnect.
- Running-app CLI playback commands acknowledge enqueueing; `connect` waits for the transfer result. Standalone CLI commands execute directly.
- The ncspot HTTP middleware uses `Retry-After` on `429` responses to set a shared cooldown. Only GETs wait and retry; writes proceed immediately.

### Playback FIFO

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

### Context loading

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

## Testing and verification

### Choosing tests

- Cover distinct, observable behavior owned by this application. For a bug fix, show that the regression test fails before the fix and passes afterward when practical.
- Extend an existing scenario when it covers the same behavior. Preserve distinct race, recovery, and lifecycle cases. Avoid tests for trivial accessors, debug formatting, or dependency internals.
- Prefer deterministic checks: use `wiremock` for Spotify responses, paused Tokio time for async timers, and Ratatui's `TestBackend` for terminal rendering.
- For performance claims, compare the same workload before and after.

### Running checks

Run targeted tests while iterating. For documentation-only changes, run `typos` on the edited files and skip Rust checks.

Before committing Rust changes, run the Rust checks from [CI](.github/workflows/ci.yml):

```sh
cargo fmt --all -- --check
cargo test --no-default-features --features rodio-backend,media-control,image,notify,fzf
cargo clippy --no-default-features --features rodio-backend,media-control,image,notify,fzf -- -D warnings
cargo clippy --no-default-features -- -D warnings   # core paths, no features
```

- CI's feature set differs from the [Cargo defaults](spotify_player/Cargo.toml) (`rodio-backend`, `media-control`, `rustls-tls`). Gate feature-specific code with `#[cfg(feature = "...")]` and check affected paths with the feature enabled and disabled.
- For `streaming` or `daemon` changes, also run Clippy with `daemon` added to the CI feature list. Both `daemon` and audio backends enable `streaming`.

### Reporting results

Report what passed, failed, or remains unverified. Distinguish code inspection and simulated tests from live Spotify, audio backend, or platform checks. A passing build alone does not verify the requested behavior.

## Conventions

### Error handling and logging

- Return `anyhow::Result<T>` from fallible functions.
- Add context with `.context("...")` / `.with_context(|| ...)`; early-exit with `anyhow::bail!("...")`.
- Format error chains with `{err:#}` (alternate Display), never `{err}`.
- At async task boundaries, log failures and keep long-running tasks alive.
- Use `tracing` for application logs. Reserve stdout and stderr for intentional user-facing output, such as CLI results and errors.

### Comments and doc comments

- Use doc comments for a type or function's purpose and contract, not a walkthrough of its implementation.
- Explain non-obvious invariants, ordering constraints, and intentional limitations near the relevant code. Preserve useful rationale during refactors and update it when assumptions change.

## Keeping docs up to date

- **User-visible changes:** Update affected descriptions, examples, and [CLI commands](README.md#cli-commands) in the README.
- **Configuration:** Document fields and defaults in [docs/config.md](docs/config.md) and update [examples/app.toml](examples/app.toml) where applicable.
- **Feature flags:** Update the relevant [feature documentation](README.md#features) and `print_features()` in `cli/handlers.rs` where applicable.
- **New TUI commands:** Add the `Command` variant and `Command::desc()` entry in `command.rs`, a default binding in `config/keymap.rs`, and a row in the [command table](README.md#commands).
- **Architecture and conventions:** Update this file when responsibilities or invariants change.

## Working with pull requests

- Confirm the target worktree and branch before editing. Keep review-only requests read-only and local drafts uncommitted unless asked otherwise.
- When asked to update a PR, check that its title and description still match the final diff against its actual base (`git diff origin/master...HEAD` for `master`).
- Report remote CI status separately from local checks. Don't wait for CI unless requested.

### Writing PR descriptions

- **Summary:** In 2-4 sentences, explain the problem before describing the approach.
- **Changes:** Use one bullet per logical change, naming the affected module or file. Lead with user-facing or architectural changes.
- **Notes:** Include only non-obvious trade-offs or follow-ups. Omit empty sections.
- For copyable drafts in chat, wrap the Markdown in a code fence. Publish the PR body without the outer fence.
