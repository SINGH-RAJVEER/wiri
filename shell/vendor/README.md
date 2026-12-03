# Vendored crates

## `gpui/`: gpui 0.2.2 with an idle vsync thread

**What.** The published `gpui` 0.2.2 crate from crates.io (Apache-2.0, see `gpui/LICENSE-APACHE`)
with one patch applied, `gpui-idle-vsync.patch`. `shell/Cargo.toml` swaps it in with
`[patch.crates-io] gpui = { path = "vendor/gpui" }`, so `bar/Cargo.toml` keeps
`gpui = "=0.2.2"` unchanged. gpui's sibling crates (`gpui-macros`, `gpui_collections`,
`gpui_util`, `gpui_refineable`, `gpui_sum_tree`, `gpui_http_client`, ...) still come from
crates.io. A `[patch]` path is not a workspace member, so `cargo test` and `cargo clippy` in
`shell/` do not build or lint gpui's own tests.

**Why.** On Windows, gpui 0.2.2 wakes every window on every vblank (160-240 times a second),
even when nothing changed. That costs an idle bar about 2.5% of a core. The patch parks the
vsync thread until a window is invalidated, queues a frame callback, or gets input, resize,
DPI or visibility messages. Idle CPU goes to 0. The patch header has the design and every wake
source. Measurements are in `docs/design/wiri-shell.md`, under "Performance". When this was
vendored (2026-12), crates.io had nothing newer than 0.2.2. Upstream Zed `main`, where the
Windows backend is now its own crate (`crates/gpui_windows`), still redraws every window on
every vblank.

**Trimmed from the crate.** `examples/` (4.8 MB) and the `[[example]]` targets in
`Cargo.toml`, the crate's `Cargo.lock`, and `.cargo-ok`. Nothing else differs from the
registry copy apart from the patch.

**Updating to a newer gpui.**

1. Check whether upstream fixed it: find `begin_vsync_thread` in
   `src/platform/windows/platform.rs`. If the thread still calls `RedrawWindow` every vblank
   with no way to idle, the patch is still needed.
2. Get the new crate source: `cargo fetch` with the new version, then copy it from
   `~/.cargo/registry/src/index.crates.io-*/gpui-<version>/`.
3. Replace `vendor/gpui` with it. Delete `examples/`, the `[[example]]` sections of `Cargo.toml`,
   `Cargo.lock` and `.cargo-ok`.
4. From `vendor/gpui`, run `git apply -p1 --3way ../gpui-idle-vsync.patch` (or
   `patch -p1 < ../gpui-idle-vsync.patch`). Fix any rejects by hand, then regenerate the patch
   as a diff against the pristine sources (`diff -ruN a/src b/src`, keeping the header).
5. Bump `gpui = "=<version>"` in `bar/Cargo.toml`, then build and test.
6. Measure with `scripts/shell-perf.ps1`: idle CPU over 30 s should be 0 ms.

If upstream fixes it, delete `vendor/` and the `[patch.crates-io]` section.
