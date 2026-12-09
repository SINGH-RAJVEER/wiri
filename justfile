# Windows PowerShell runs the desktop scripts. PowerShell 7 handles argument forwarding and packaging.
set windows-shell := ["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"]
set script-interpreter := ["pwsh.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]

windows_target := arch() + "-pc-windows-msvc"
export WIRI_JUST_BIN_ROOT := env("CARGO_TARGET_DIR", "target")
export WIRI_JUST_SHELL_BIN_ROOT := env("CARGO_TARGET_DIR", "shell/target")

# Show the available recipes.
default:
    @just --list

# Build Wiri, its client and Settings, and the GPUI shell in debug mode.
[group("build")]
build:
    cargo build --locked --bins
    cargo build --locked --manifest-path shell/Cargo.toml -p wiri-shell

# Build both workspaces in release mode for the local machine.
[group("build")]
release:
    cargo build --locked --release --bins
    cargo build --locked --release --manifest-path shell/Cargo.toml -p wiri-shell

# Build release binaries for an explicit Windows target (x64 or ARM64).
[group("build")]
build-target $triple=windows_target:
    cargo build --locked --release --bins --target $env:triple
    cargo build --locked --release --manifest-path shell/Cargo.toml -p wiri-shell --target $env:triple

# Type-check all targets in both Cargo workspaces.
[group("checks")]
check:
    cargo check --locked --all-targets
    cargo check --locked --workspace --all-targets --manifest-path shell/Cargo.toml

# Run both test suites.
[group("checks")]
test: test-wiri test-shell

# Run Wiri tests, with optional Cargo test arguments.
[group("checks")]
[positional-arguments]
[script]
test-wiri *args:
    cargo test --locked --no-fail-fast @args
    exit $LASTEXITCODE

# Run shell tests, with optional Cargo test arguments.
[group("checks")]
[positional-arguments]
[script]
test-shell *args:
    cargo test --locked --workspace --no-fail-fast --manifest-path shell/Cargo.toml @args
    exit $LASTEXITCODE

# Format both workspaces.
[group("checks")]
fmt:
    cargo fmt --all
    cargo fmt --all --manifest-path shell/Cargo.toml

# Check formatting in both workspaces.
[group("checks")]
fmt-check:
    cargo fmt --all -- --check
    cargo fmt --all --manifest-path shell/Cargo.toml -- --check

# Run Clippy for the shell with warnings treated as errors.
[group("checks")]
clippy-shell:
    cargo clippy --locked --workspace --all-targets --manifest-path shell/Cargo.toml -- -D warnings

# Check formatting and types, run tests, and lint the shell.
[group("checks")]
verify: fmt-check check test clippy-shell

[private]
[script]
stage-debug: build
    $ErrorActionPreference = 'Stop'
    $shell = Join-Path $env:WIRI_JUST_SHELL_BIN_ROOT 'debug/wiri-shell.exe'
    $staged = Join-Path $env:WIRI_JUST_BIN_ROOT 'debug/wiri-shell.exe'
    if ([IO.Path]::GetFullPath($shell) -eq [IO.Path]::GetFullPath($staged)) { return }
    if ((Test-Path -LiteralPath $staged -PathType Leaf) -and
        (Get-FileHash -LiteralPath $shell).Hash -eq (Get-FileHash -LiteralPath $staged).Hash) {
        return
    }
    Copy-Item -LiteralPath $shell -Destination $staged

# Launch the debug daemon with the shell companion available.
[group("development")]
[positional-arguments]
[script]
run *args: stage-debug
    cargo run --locked --bin wiri -- @args
    exit $LASTEXITCODE

# Rebuild and restart the release daemon using the existing development script.
[group("development")]
restart:
    & ./scripts/dev-restart.ps1

# Open debug Wiri Settings with the shell companion available.
[group("development")]
[positional-arguments]
[script]
settings *args: stage-debug
    cargo run --locked --bin wiri-settings -- @args
    exit $LASTEXITCODE

# Run a wiri-ctl command, for example `just ctl --json workspaces`.
[group("development")]
[positional-arguments]
[script]
ctl +args:
    cargo run --quiet --locked --bin wiri-ctl -- @args
    exit $LASTEXITCODE

# Validate a KDL config offline. Defaults to the bundled example.
[group("development")]
validate-config $config="resources/default_config.kdl":
    cargo run --quiet --locked --bin wiri-ctl -- validate-config "$env:config"

# Check whether this desktop can run the live harness.
[group("desktop")]
live-probe $out=".scratch/live-probe":
    & ./scripts/ci/live-ci.ps1 -ProbeOnly -Out "$env:out"

# Drive the interactive desktop with the live harness and write its evidence.
[group("desktop")]
live-test $out=".live": release
    & ./scripts/live-test.ps1 -Bin (Join-Path $env:WIRI_JUST_BIN_ROOT 'release') -Out "$env:out"

# Measure the release shell's idle resource use.
[group("desktop")]
shell-perf $seconds="30":
    cargo build --locked --release --manifest-path shell/Cargo.toml -p wiri-shell
    & ./scripts/shell-perf.ps1 -Exe (Join-Path $env:WIRI_JUST_SHELL_BIN_ROOT 'release/wiri-shell.exe') -MeasureSeconds $env:seconds

# Build a portable ZIP and checksum for a release-style tag such as v0.2.0.
[group("packaging")]
[script]
package-zip $tag $triple=windows_target $out=".scratch/release": (build-target triple)
    $ErrorActionPreference = 'Stop'
    & ./scripts/ci/package-release.ps1 -Bin (Join-Path $env:WIRI_JUST_BIN_ROOT "$env:triple/release") `
        -ShellBin (Join-Path $env:WIRI_JUST_SHELL_BIN_ROOT "$env:triple/release") `
        -Tag $env:tag -Target $env:triple -Out $env:out

# Build the Windows installer. Pass the path to Inno Setup's ISCC.exe.
[group("packaging")]
[script]
package-installer $compiler $triple=windows_target $out=".scratch/release": (build-target triple)
    $ErrorActionPreference = 'Stop'
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $version = (($metadata | ConvertFrom-Json).packages | Where-Object name -CEQ 'wiri').version
    $commit = jj log -r '@' --no-graph -T 'commit_id'
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & ./scripts/package-windows.ps1 -Bin (Join-Path $env:WIRI_JUST_BIN_ROOT "$env:triple/release") `
        -ShellBin (Join-Path $env:WIRI_JUST_SHELL_BIN_ROOT "$env:triple/release") `
        -Compiler $env:compiler -Version $version -BuildCommit $commit -Target $env:triple -Out $env:out

# Run the portable-package fixture tests without building release binaries.
[group("packaging")]
test-package:
    pwsh.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ./scripts/ci/test-package-release.ps1

# Exercise the installer lifecycle using the repo's isolated fixtures.
[group("packaging")]
test-installer $compiler:
    pwsh.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ./scripts/ci/test-windows-setup.ps1 -Compiler "$env:compiler"
