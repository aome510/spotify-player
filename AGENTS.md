# AGENTS.md

`spotify-player` is a Rust terminal client for Spotify Premium supporting remote playback control, local streaming via librespot, a TUI, a CLI, and daemon mode.

## Commands and verification

Run targeted tests while iterating. Note that plain `cargo test <name>` uses Cargo defaults and skips `image`/`notify`/`fzf` tests—pass `--features` (or the CI feature list below) when working on those paths.

Before committing Rust changes, run the Rust checks from [CI](.github/workflows/ci.yml):

```sh
cargo fmt --all -- --check
cargo test --no-default-features --features rodio-backend,media-control,image,notify,fzf
cargo clippy --no-default-features --features rodio-backend,media-control,image,notify,fzf -- -D warnings
cargo clippy --no-default-features -- -D warnings   # core paths, no features
```

- CI's feature set differs from the [Cargo defaults](spotify_player/Cargo.toml) (`rodio-backend`, `media-control`, `rustls-tls`). Gate feature-specific code with `#[cfg(feature = "...")]` and check affected paths with the feature enabled and disabled.
- For `streaming` or `daemon` changes on Unix, also run Clippy with `daemon` added to the CI feature list (`daemonize` is Unix-only; both `daemon` and audio backends enable `streaming`).
- For documentation-only changes, skip Rust checks. CI runs `typos` and `cargo-machete`, so they do not need to be installed or run locally.
- Report what passed, failed, or remains unverified. Distinguish code inspection and simulated tests from live Spotify, audio backend, or platform checks—a passing build alone does not verify behavior.

## Boundaries

- Workspace lints in [Cargo.toml](Cargo.toml) deny `unsafe_code` and `clippy::pedantic`.
- `spotify_player` depends on custom forks of `rspotify` (`spotify-player-rspotify`) and `librespot` (`spotify-player-librespot-*`); do not swap/upgrade those forks or add dependencies without confirming.
- Never commit credentials, tokens, or local cache/config files. Do not modify packaging/release files (`flake.nix`, `Dockerfile`, `Cross.toml`) or the standalone `lyric_finder/` crate unless asked.

## Architecture

Responsibilities in `spotify_player/src/`:

- `client/dispatcher.rs` coordinates requests, timers, and result publication; `client/mod.rs` executes API calls and playback recovery.
- `client/handlers.rs` watches for reconnects and refreshes; `client/spotify.rs` replaces sessions and routes API calls.
- `state/` holds shared playback, library caches, and UI state; `event/` handles input; `ui/` renders the TUI.
- `streaming.rs` sets up local playback (each connection owns its visualization state in `ui/streaming.rs`); `media_control.rs` handles OS media controls.
- `cli/` supports both standalone execution and loopback UDP requests to a running instance.
- `config/` loads settings once (read via `config::get_config()`); `command.rs`, `key.rs`, and `config/keymap.rs` define commands and bindings.

Cross-cutting invariants:

- Event/UI threads never await API calls. `AppClient::handle_request` takes captured inputs, not shared state. Only `RequestDispatcher` publishes playback results.
- The dispatcher orders membership edits per item and content edits per playlist. Apply the current result before resolving the next edit, including `ToggleLiked`.
- Only the current dispatcher task may publish a library collection. Successful edits replace an active read of that collection; Liked Tracks uses its own context refresh.
- Identify who owns each piece of state, avoid a second source of truth, and match guarantees to the data (e.g., stale results must not overwrite live state, whereas a failed startup cache write only logs a warning).
- **Before modifying `client/`, `state/`, or `streaming.rs`**, read [docs/architecture.md](docs/architecture.md) for the request flow, playback FIFO, session reconnect, and context-loading invariants.

## Implementation and review workflow

Keep routine edits lightweight. Use the full loop below for architectural changes, cross-module behavior, concurrency, lifecycle changes, or other work with significant regression risk:

- Trace affected paths (what changes, what stays the same, and how to verify both), clarify unresolved scope or user-visible decisions, and prefer the simplest design that reuses existing mechanisms.

### Automatic review and refinement

Review and refine substantial changes without waiting for a separate request:
`Implement -> Review -> (Fix & Recheck)* -> Simplify -> Final review & checks`

- **Review:** Check behavior, architectural invariants, and test coverage. Consider an independent review for high-risk changes.
- **Async work:** Trace failure, cancellation, and reconnect paths. Verify that late results and retired connections cannot modify replacement state.
- **Fix and verify:** Fix in-scope blockers, rerun affected checks, and recheck the fixes. If attempts stop producing new evidence or progress, stop and report the unresolved blocker along with the decision or verification needed to proceed.
- **Simplify and clean up:** Remove unnecessary abstractions, state, dependencies, duplication, and redundant tests while preserving useful rationale and behavioral coverage. Leave simple code and unrelated work alone.
- **Final review:** Recheck the complete diff after cleanup and run the [applicable checks](#commands-and-verification); return to the fix step if new blockers emerge.
- **Blocker vs. follow-up criteria:** Blockers must identify the trigger, violated requirement or invariant, and concrete impact, backed by a reproduction, test, or code path. Separate optional improvements and unrelated pre-existing issues from regressions, and do not treat a documented trade-off as a defect unless the change breaks its assumptions.

## Conventions

### Error handling and logging

- Return `anyhow::Result<T>` from fallible functions; add context with `.context(...)` / `.with_context(...)` and early-exit with `anyhow::bail!(...)`.
- Format error chains with `{err:#}` (alternate Display), never `{err}`.
- At async task boundaries, log failures and keep long-running tasks alive.
- Use `tracing` for application logs; reserve stdout and stderr for intentional user-facing output (such as CLI results and errors).

### Testing

- Cover distinct, observable behavior owned by this application. For bug fixes, show that the regression test fails before the fix and passes afterward when practical.
- Extend an existing scenario when it covers the same behavior; preserve distinct race, recovery, and lifecycle cases, and avoid testing trivial accessors, debug formatting, or dependency internals.
- Prefer deterministic checks: `wiremock` for Spotify responses, paused Tokio time for async timers, and Ratatui's `TestBackend` for terminal rendering.
- For performance claims, compare the same workload before and after.

### Comments and doc comments

- Use doc comments for a type or function's purpose and contract, not an implementation walkthrough.
- Keep inline comments for non-obvious invariants, ordering constraints, and intentional limitations; preserve useful rationale during refactors and update it when assumptions change.

## Keeping docs up to date

- **User-visible changes:** Update affected descriptions, examples, and [CLI commands](README.md#cli-commands) in the README.
- **Configuration:** Document fields and defaults in [docs/config.md](docs/config.md) and update [examples/app.toml](examples/app.toml) where applicable.
- **Feature flags:** Update the relevant [feature documentation](README.md#features) and `print_features()` in `cli/handlers.rs` where applicable.
- **New TUI commands:** Add the `Command` variant and `Command::desc()` entry in `command.rs`, a default binding in `config/keymap.rs`, and a row in the [command table](README.md#commands).
- **Architecture and conventions:** Update this file and [docs/architecture.md](docs/architecture.md) when responsibilities or invariants change.

## Working with pull requests

- Confirm the target worktree and branch before editing. Keep review-only requests read-only and local drafts uncommitted unless asked otherwise.
- When asked to update a PR, check that its title and description still match the final diff against its actual base (`git diff origin/master...HEAD` for `master`).
- Report remote CI status separately from local checks; do not wait for CI unless requested.

### Writing PR descriptions

- **Summary:** In 2–4 sentences, explain the problem before describing the approach.
- **Changes:** Use one bullet per logical change, naming the affected module or file; lead with user-facing or architectural changes.
- **Verification:** *(optional)* Summarize what was run and what remains unverified.
- **Notes:** *(optional)* Include only non-obvious trade-offs or follow-ups.
- Omit empty sections. For copyable drafts in chat, wrap the Markdown in a code fence; publish the PR body without the outer fence.
