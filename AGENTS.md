# AGENTS.md

`spotify-player` is a Rust terminal client for Spotify Premium. It supports remote playback control, local streaming via librespot, a TUI, a CLI, and daemon mode.

## Engineering principles

- Prefer the simplest design that satisfies the current requirements. Reuse existing mechanisms before adding abstractions, dependencies, or synchronization.
- Identify who owns each piece of state, who can update it, and when it becomes invalid. Avoid a second source of truth.
- Match guarantees to the data. For example, stale results must not overwrite live state, but a failed startup cache write should only log a warning.

## Implementation workflow

Keep straightforward changes lightweight. For substantial changes:

1. **Understand the behavior.** Trace the affected paths, identify what must change and what must stay the same, and decide how to verify both. Clarify trade-offs that would change scope or user-visible behavior.
2. **Plan and implement.** Outline the smallest coherent change. Check it against the architecture below, then implement it with focused tests. Leave unrelated cleanup out.
3. **Review for regressions.** Trace a concrete failure scenario through the changed code. For async work, check what happens on failure, cancellation, or reconnect. Can a late result or an old connection affect its replacement?
4. **Fix and recheck.** Address in-scope blockers, rerun affected checks, and review the fixes. Stop when no blockers remain; don't expand the change to resolve optional follow-ups.
5. **Simplify and verify.** Remove unnecessary state, branches, and test scaffolding. Recheck behavior after cleanup and run the applicable checks below. Report what passed, what failed, and what still needs manual verification.

### Review criteria

- **Blockers:** Identify the trigger, violated requirement or invariant, and concrete impact. Support the finding with a reproduction, test, or code path.
- **Follow-ups:** Separate optional improvements and unrelated pre-existing issues from regressions. Don't treat a documented trade-off as a defect unless the change breaks its assumptions.

## Architecture

### Key modules in `spotify_player/src/`

| Module                        | Responsibility                                                              |
| ----------------------------- | --------------------------------------------------------------------------- |
| `main.rs`                     | Entry point; wires threads/tasks; CLI arg parsing; logging init             |
| `state/`                      | Shared app state (`Arc<State>`): UI, player data, library caches, queue     |
| `state/model.rs`              | Domain types and `PlaybackMetadata` snapshots for commands and rendering    |
| `state/player.rs`             | `PlayerState`: one playback state, progress, mute restoration, devices, queue |
| `state/data.rs`               | `AppData`: user library, TTL memory caches, file-cache persistence          |
| `state/ui/`                   | `UIState`: page history stack, popup state, key buffer, count prefix        |
| `client/request.rs`           | `ClientRequest` / `PlayerRequest`: intent, including relative seek and volume |
| `client/dispatcher.rs`        | `RequestDispatcher`: player FIFO, refresh timers, task ownership, publication |
| `client/mod.rs`               | `AppClient`: API calls, playback initialization, command execution, recovery |
| `client/response.rs`          | `ClientResponse`: typed snapshots, local updates, and invalidations          |
| `client/handlers.rs`          | Session restart/reconnect, page changes, queue and playback refresh triggers |
| `client/spotify.rs`           | Session replacement and primary/fallback API routing                        |
| `client/middleware.rs`        | ncspot `Retry-After` cooldown and bounded GET retries                        |
| `config/mod.rs`               | `Configs` loaded once into a `OnceLock`; read via `config::get_config()`    |
| `config/keymap.rs`            | Default keybindings and key sequence lookup                                 |
| `config/theme.rs`             | Theme definitions and style resolution                                      |
| `command.rs`                  | `Command` enum (all TUI commands), `Action` / `CommandOrAction`             |
| `key.rs`                      | `Key` / `KeySequence` types; vim-style key parsing (`C-x`, `M-x`)           |
| `event/mod.rs`                | crossterm input loop; routes events to page or popup handler                |
| `event/{page,popup}.rs`       | Key event dispatch per page / popup overlay                                 |
| `ui/mod.rs`                   | ratatui render loop; main layout dispatch                                   |
| `ui/{page,playback,popup}.rs` | Render functions for pages, playback bar, popups                            |
| `ui/streaming.rs`             | FFT audio visualizer: `VisualizationSink`, `VisBands`, bar chart            |
| `streaming.rs`                | librespot connection + audio backend setup (feature-gated)                  |
| `cli/`                        | Loopback UDP client/server and standalone CLI execution                     |
| `auth.rs`                     | OAuth scopes and librespot credential/session building                      |
| `media_control.rs`            | OS media key integration via `souvlaki` (feature-gated)                     |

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
- For performance claims, compare the same workload before and after. Distinguish simulated results from live Spotify, audio backend, or platform testing.

### Running checks

Run targeted tests while iterating. Before committing Rust changes, run the Rust checks from [CI](.github/workflows/ci.yml):

```sh
cargo fmt --all -- --check
cargo test --no-default-features --features rodio-backend,media-control,image,notify,fzf
cargo clippy --no-default-features --features rodio-backend,media-control,image,notify,fzf -- -D warnings
cargo clippy --no-default-features -- -D warnings   # core paths, no features
```

- CI's feature set differs from the [Cargo defaults](spotify_player/Cargo.toml) (`rodio-backend`, `media-control`, `rustls-tls`). Gate feature-specific code with `#[cfg(feature = "...")]` and check affected paths with the feature enabled and disabled.
- For `streaming` or `daemon` changes, also run Clippy with `daemon` added to the CI feature list. Both `daemon` and audio backends enable `streaming`.
- For documentation-only changes, run `typos` on the edited files; skip Rust checks.

## Conventions

### Error handling

- Return `anyhow::Result<T>` from fallible functions.
- Add context with `.context("...")` / `.with_context(|| ...)`; early-exit with `anyhow::bail!("...")`.
- Format error chains with `{err:#}` (alternate Display), never `{err}`.
- At async task boundaries, log and continue — never let one failure crash a long-running task:
  ```rust
  if let Err(err) = do_something().await {
      tracing::error!("Failed to ...: {err:#}");
  }
  ```

### Logging

Use `tracing` exclusively — never `println!`, `eprintln!`, or the `log` crate.

```rust
tracing::info!("...");
tracing::error!("...: {err:#}");
tracing::debug!("{value:?}");
```

### Comments and doc comments

- Use doc comments for a type or function's purpose and contract, not a walkthrough of its implementation.
- Explain non-obvious invariants, ordering constraints, and intentional limitations near the relevant code. Preserve useful rationale during refactors and update it when assumptions change.

## Keeping docs up to date

Update the relevant user-facing references when behavior changes:

- **Features and behavior** — update affected descriptions, tables, and examples in `README.md`.
- **Configuration** — document fields and defaults in `docs/config.md` and update `examples/app.toml` where applicable.
- **New feature flag** — add it to the feature-flags table in `README.md`.
- **New CLI subcommand** — document it under the CLI section of `README.md`.

Keep this `AGENTS.md` in sync when project structure, architecture, or conventions change significantly.

### Adding a new `Command`

1. Add the variant to `Command` in `command.rs` and update `Command::desc()`.
2. Add a default keybinding in `config/keymap.rs`.
3. Update the command table in `README.md`.

## Working with pull requests

- Confirm the target worktree and branch before editing. Keep reviews read-only and local drafts uncommitted unless asked otherwise.
- When asked to update a PR, check that its title and description still match the final diff against its actual base (`git diff origin/master...HEAD` for `master`).
- Report remote CI status separately from local checks. Don't wait for CI unless requested.

### Writing PR descriptions

Keep the description clear and concise:

- **Summary** — 2-4 sentences: what problem the change solves and the approach. State the _why_ (the prior behaviour / bug) before the _what_.
- **Changes** — a bullet per logical change, each tagged with the affected module/file. Lead with the user-facing or architectural change, not mechanical edits.
- Prefer plain prose over filler; omit empty sections. Add a short **Notes** section only for non-obvious trade-offs or follow-ups.

Output the description as raw markdown in a fenced code block so it can be copied and pasted directly into the PR.
