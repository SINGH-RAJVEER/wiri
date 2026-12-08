# M2 agent brief (shared by every M2 subagent; deleted when M2 lands)

Workspace: `C:\Users\Rajveer Singh\Projects\wiri-ws-shell` (a jj workspace of the wiri repo).
The shell is its own Cargo workspace under `shell/` (`core` = crate `wiri-shell-core`, UI-free;
`bar` = crate `wiri-shell`, GPUI). Read first:

- `docs/design/wiri-shell.md`: Goals, **Resource rules**, Providers (M2), Milestones.
- `shell/core/src/providers.rs`: the `Service` / `Provider` / `Context` / `Waker` pattern every
  provider must use. Each provider is `shell/core/src/providers/<name>.rs`, compiled only under the
  Cargo feature `provider-<name>` (already declared in `shell/core/Cargo.toml`, along with the
  `windows` features providers are expected to need, and `windows-core` for `#[implement]`).

## Hard rules

- Several agents work in this workspace at the same time. Edit **only the files your task lists**.
  If you truly need another file changed (e.g. a missing `windows` feature in
  `shell/core/Cargo.toml`), make the smallest possible edit, re-read the file right before editing,
  and mention it in your report.
- No version-control writes: no `jj new/commit/describe/squash/restore/abandon/rebase`, no git
  writes, no push. Read-only `jj diff` / `jj st` are fine.
- Never touch `C:\Users\Rajveer Singh\Projects\wiri` (the user's checkout with uncommitted work).
- Don't launch `wiri.exe`, don't send IPC to the running wiri daemon, don't pass `--hide-taskbar`.
- This is the user's real machine, in use. Live checks are **read-only**. Never change system state
  the user would notice: no toggling Wi-Fi/Bluetooth radios (turning Wi-Fi off also cuts your own
  connection), no connecting/disconnecting networks or devices, no switching the default audio
  device, no play/pause/skip, no changing volume, mute or brightness. To exercise a setter, set a
  value to exactly its current value. Unit-test the rest.
- Memory is tight: `export CARGO_BUILD_JOBS=4` before every cargo command.

## Building (from `shell/`)

- Core-only work: `CARGO_TARGET_DIR=target/providers` (shared by the provider agents; waiting on
  "Blocking waiting for file lock" is normal). E.g.
  `cargo test -p wiri-shell-core --features provider-audio` and
  `cargo clippy -p wiri-shell-core --features provider-audio --all-targets -- -D warnings`.
- Bar work: the default `target/`.
- `cargo fmt` only on files you own (`rustfmt <file>`), never the whole workspace.

## Code style (match the existing code)

- A module doc comment that says what the module does, which OS APIs it uses, what wakes it, and
  its idle cost. Comments explain why, not what.
- No polling. Wake on OS events (COM/WinRT callbacks → `Waker::wake`), commands, or a timer with a
  stated reason. Re-read state on wake and `cx.publish(...)` (publishing dedupes).
- Keep OS calls thin and separate from pure logic (mapping, sorting, dedup, parsing), and unit-test
  the pure logic. Tests that need hardware must not fail on machines without it.
- Errors: `anyhow` with context; `tracing` for logs (`debug` for routine, `warn` for degraded).
  A missing device/adapter/API is not a panic: `Service::start` returns an error (widget hidden)
  or the state says "unavailable", per your API spec.
- Undocumented APIs (e.g. `IPolicyConfig`) must fail soft and be isolated in one function.
- Public types: `#[derive(Debug, Clone, PartialEq, Default)]` where possible (`Default` = nothing
  available). Doc every public item.

## Live check tool

Add `shell/core/examples/provider_<name>.rs` that starts your provider and prints every snapshot
for N seconds (arg, default 20), read-only. Examples are auto-discovered and built by
`cargo test`/`clippy --all-targets` without features, so gate it:

```rust
#[cfg(feature = "provider-audio")]
fn main() { /* ... */ }
#[cfg(not(feature = "provider-audio"))]
fn main() { eprintln!("build with --features provider-audio"); }
```

## Report

End with: the public API (types and commands, exactly), what you verified live and how, known
limitations, any file you touched outside your list, and the test/clippy results.
