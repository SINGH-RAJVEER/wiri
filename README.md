<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wiri-banner-dark.svg">
    <img src="docs/assets/wiri-banner-light.svg" alt="wiri: a scrollable-tiling window manager for Windows" width="860">
  </picture>
</p>

<p align="center">
  wiri is a scrollable-tiling window manager for Windows: windows sit in columns on an endless strip, and opening a new window never resizes the others.
</p>

<p align="center">
  <a href="https://github.com/jolionlands/wiri/actions/workflows/ci.yml"><img alt="CI status" src="https://github.com/jolionlands/wiri/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-green"></a>
  <img alt="Platform: Windows x64 and ARM64" src="https://img.shields.io/badge/platform-Windows%20x64%20%7C%20ARM64-0078D4">
  <img alt="Built with Rust" src="https://img.shields.io/badge/built%20with-Rust-DEA584?logo=rust&logoColor=black">
  <a href="https://github.com/jolionlands/wiri/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/jolionlands/wiri?color=8957e5"></a>
</p>

<p align="center">
  <a href="https://github.com/jolionlands/wiri/releases/latest"><img alt="Download wiri for Windows (x64 and ARM64)" src="https://img.shields.io/badge/Download-Windows%20x64%20%7C%20ARM64-2ea44f?style=for-the-badge&logo=windows11&logoColor=white"></a>
</p>

<p align="center">
  <a href="docs/assets/demo.mp4"><img src="docs/assets/demo.webp" alt="wiri on a live desktop: columns on an endless strip, move and resize, tabbed columns, workspaces, the pannable overview, floating and fullscreen, and the unified XY grid" width="860"></a>
  <br>
  <em>wiri on a live desktop, recorded by <a href="scripts/demo/record-demo.ps1">scripts/demo/record-demo.ps1</a>. Click it for the full-quality MP4.</em>
</p>

## Status

Download prebuilt binaries for x86_64 and ARM64 Windows from the [latest release](https://github.com/jolionlands/wiri/releases/latest). The measurements below come from one x64 laptop, and multi-monitor, mixed-DPI and ARM64 testing on real hardware are still in progress.

## Why wiri

- **niri's model, on Windows.** Windows are columns on an endless strip, and each monitor has its own stack of dynamic workspaces. Opening a window never resizes the others.
- **Light and quick.** Idle CPU measures effectively zero, and a key press has the window in its new place in under 6 ms at the median. See [Performance](#performance).
- **Speaks niri's language.** The config uses niri's KDL syntax, so `binds {}` blocks and `window-rule`s paste in as they are. `wiri-ctl` mirrors `niri msg`, with niri-shaped JSON for windows and workspaces.
- **Tested on a real desktop.** An automated harness sends real keyboard input to real windows and checks the results. The run behind v0.1.0 passed 911 of its 915 checks.

## Screenshots

| | |
| :---: | :---: |
| ![The overview: workspaces zoomed out](docs/assets/shot-overview.png)<br>**Overview.** The workspaces zoomed out, with live window thumbnails. Toggle it with `Win+O`. | ![A tabbed column](docs/assets/shot-tabbed.png)<br>**Tabbed column.** A tab indicator sits on the column's edge, and the second window is the one shown. |
| ![A focused window with a focus ring and border](docs/assets/shot-decorated.png)<br>**Focus ring and border.** The focused window gets a coloured ring and border. The others keep a grey frame. | ![The Important Hotkeys overlay](docs/assets/shot-hotkeys.png)<br>**Important Hotkeys.** The overlay lists the bound keys and what they do. Any key or click closes it. |
| ![A workspace switch in progress](docs/assets/shot-workspace-slide.png)<br>**Workspace switch.** Caught mid-animation: the windows slide as the workspace changes. | ![Three tiled columns with gaps](docs/assets/shot-three-windows.png)<br>**Columns on the strip.** Three columns with gaps. The focused window has a blue ring. |

Screenshots come from the live desktop test harness on a 1366×768 display.

## wiri-shell

The optional [GPUI](https://www.gpui.rs/) companion puts a status bar on each monitor. It appears when the pointer reaches the screen edge and briefly when you switch workspaces. The default layout shows numbered workspaces with the active one highlighted, the date and time centered, and a power menu at the far right.

<p align="center">
  <img src="docs/assets/shot-shell-bar.png" alt="Shortened view of the wiri-shell bar with numbered workspaces, centered date and time, and system controls ending with the power button" width="812">
</p>

| | |
| :---: | :---: |
| ![Battery panel with a brightness slider, battery charge, energy saver and Caffeine](docs/assets/shot-shell-battery-panel.png)<br>**System panels.** Open controls for Wi-Fi, Bluetooth, audio, battery or media from the bar. | ![Power menu with Lock, Sleep, Sign out, Restart and Shut down](docs/assets/shot-shell-power.png)<br>**Power menu.** Lock, sleep, sign out, restart or shut down from the bar. |
| ![App launcher with a search for Calculator](docs/assets/shot-shell-launcher.png)<br>**App launcher.** `Win+Space` searches the Start menu’s app list and ranks matches by how often you use them. | ![Build finished notification from an example app](docs/assets/shot-shell-notification.png)<br>**Notification pop-ups.** The shell can display notifications and suppress Windows banners while keeping them in Notification Center. |

Wiri starts the shell, restarts it after a crash, and stops it on exit. The shell can also hide the Windows taskbar and show its own volume and brightness pop-ups. [Shell configuration](docs/DOCUMENTATION.md#shell-) · [Design notes](docs/design/wiri-shell.md)

## Wiri Settings

A native settings app (no web runtime) edits the same `config.kdl`, keeps your comments and validates every change before saving. It starts and stops Wiri, sets it to start with Windows, and has pages for layout, shortcuts, app rules, displays, the shell and diagnostics.

| | |
| :---: | :---: |
| ![Wiri Settings: the Home page with status and everyday shortcuts](docs/assets/shot-settings-home.png)<br>**Home.** Status, start with Windows and the everyday shortcuts. | ![Wiri Settings: the Shell page with the bar's options](docs/assets/shot-settings-shell.png)<br>**Shell.** The bar's position, height, auto-hide, clock and modules, and which Windows pieces it replaces. |

## Quick start

**Download** the `WiriSetup` EXE for your machine (`x64` for most PCs, `arm64` for Windows on Arm). Setup adds **Wiri Settings** to Start and enables Wiri at your next sign-in. A portable ZIP and SHA-256 checksums are also available. Windows SmartScreen may prompt because the builds are unsigned. [Wiri releases](https://github.com/jolionlands/wiri/releases)

**Build from source:** you need [Rust](https://rustup.rs) and Git. In PowerShell:

```pwsh
git clone https://github.com/jolionlands/wiri.git
cd wiri
cargo build --release
.\target\release\wiri.exe
```

The build produces `wiri.exe` (the window manager), `wiri-ctl.exe` (the command-line client), and `wiri-settings.exe` (native configuration). Open Settings to configure Wiri before starting window management. You can also build a per-user installer with Start Menu shortcuts, repair, and removal. See [Windows setup](docs/WINDOWS-SETUP.md).

A tray icon appears. New tiled windows fill the monitor's work area and join the workspace's scrollable strip. To quit, run `wiri-ctl quit`, use the tray menu, or press `Win+Shift+E`. Change **Start with Windows** in Wiri Settings, or enable it for a portable build with `wiri.exe --register-autostart`.

wiri normally reads `%APPDATA%\wiri\config.kdl`. Use [native Settings](docs/NATIVE-SETTINGS.md) for common changes, or edit the KDL directly. The full walkthrough is in [docs/QUICKSTART.md](docs/QUICKSTART.md).

## Default key bindings

The default Mod key is **Win**, and you can remap shortcuts in your config. Press `Win+Shift+/` for the hotkey sheet or run `wiri-ctl bindings` for your active bindings.

| Key combo | Action |
| --- | --- |
| `Win+H` / `Win+Right` | Focus column left / right |
| `Win+K` / `Win+J` | Focus window or workspace up / down |
| `Win+Shift+H/L` | Move the focused column left / right |
| `Win+1..9` | Switch to workspace N |
| `Win+O` | Toggle overview (zoom out) |
| `Win+Space` | Open or close the Start menu (the app launcher while wiri-shell runs) |
| `Win+Tab` | Return to the previous workspace |
| `Win+F` / `Win+Shift+F` | Maximize the column / toggle fullscreen |
| `Win+V` | Toggle floating |
| `Win+Q` | Close the focused window |
| `Win+T` | Open a terminal |
| `Win+E` | Open File Explorer |
| `Win+Enter` | Lock the session |
| `Win+Shift+E` | Quit wiri |

## Configuration

wiri reads [KDL](https://kdl.dev), the config syntax niri uses. This is a trimmed copy of [`examples/minimal.kdl`](examples/minimal.kdl):

```kdl
version "1.0"

input {
    mod-key "ctrl-alt"
}

// Keep wiri's built-in binds. Without extend-defaults, a binds block
// binds only what it lists.
binds {
    extend-defaults
}

layout {
    gaps 12
    column-width 700

    border {
        width 3
        inactive-color "#3c3836"
        active-color "#83a598"
    }
}

animations {
    on
    duration 180
    easing "ease-out-cubic"
}
```

Add your own binds to the same `binds` block. A bind on the same keys as a built-in wins. [`examples/cheatsheet.kdl`](examples/cheatsheet.kdl) binds every action to a memorable chord, which is a good way to learn the keymap. A mistake in the file is reported with its line and column, and the last good config stays in use. For every option, see [docs/DOCUMENTATION.md](docs/DOCUMENTATION.md) (section 4).

## Unified XY grid (opt-in wiri extension)

With `unified-grid` on, the desktop is one 2D grid: every workspace row on a monitor shares one horizontal camera, so moving up or down lands on the column under you, and you can move diagonally in one step. Columns keep their own widths. Without the flag, wiri behaves exactly like niri.

```kdl
layout {
    unified-grid
    unified-grid-chord-ms 150   // two arrows within this window make one diagonal move; 0 turns it off
}

binds {
    Mod+Alt+U { focus-up-left; }
    Mod+Alt+I { focus-up-right; }
    Mod+Alt+J { focus-down-left; }
    Mod+Alt+L { focus-down-right; }
}
```

The same four directions exist as `move-window-up-left` … `move-window-down-right` and `pan-up-left` … `pan-down-right`, from binds, `wiri-ctl action` and IPC. Hold one arrow and press the perpendicular one to make a single diagonal move; a single press never waits. It can be turned on for one monitor only. The overview draws the same grid: with the flag on, every workspace row of the zoomed-out view uses that monitor's one camera, so columns line up across rows, and the diagonal actions, the two-arrow chord and a two-axis scroll pan the overview camera diagonally too. The full design is in [docs/design/unified-grid.md](docs/design/unified-grid.md).


## Scripting with wiri-ctl

`wiri-ctl` talks to the running daemon over a named pipe. Its output is readable by default, and `--json` gives raw output for scripts.

```pwsh
wiri-ctl state                          # summary of the running daemon
wiri-ctl switch-workspace 3             # jump to workspace 3
wiri-ctl windows --json | jq '.result'  # raw window list, niri-shaped (needs jq)
wiri-ctl events --types '*'             # stream events as they happen
```

## niri parity

wiri is checked against niri's main branch (snapshot of 22 October 2026). Each feature row is checked in the code, not in the docs. At the latest recount, from 30 October 2026:

- **314 of 397** applicable features are done (79.1%), **83** are partial, and **none** are missing. Rows move to done only after their live checks pass in a full desktop run.
- All **143** niri actions are recognised. The nine that are specific to Wayland compositors return an explicit error.

Row-by-row status and open items are in [docs/parity/README.md](docs/parity/README.md).

## Performance

These figures come from one Windows 11 x64 laptop (Intel Core i5-8350U, 1366×768 display at 96 DPI). Each figure is from a single run, with synthetic keyboard input.

| What | Result |
| --- | --- |
| Idle CPU over 30 seconds | 0 ms, below the counter's 15.6 ms resolution |
| Key press to window repositioned (10 keys, timed at the target window) | median 5.85 ms, max 7.54 ms |
| Launch to first tiled layout | about 64 ms (one cold start) |
| Animation frame interval | 16.7 ms (60 Hz), about 0.13 ms of CPU per frame |
| Memory at rest | about 4.4 MiB private, 17.8 MiB working set |

The key-press figure runs from the real `SendInput` call to the moved window's own UI thread receiving its new position, so it excludes only drawing the frame. The memory figures come from the same measured run ([details](docs/parity/2026-10-29-tridaris-r4.md#owned-target-acknowledgement-performance)). These are x64 numbers, and ARM64 measurements are still to come. The method and the raw numbers are in [docs/PERF.md](docs/PERF.md).

## Coming soon

These are in progress:

- **Pannable overview in the full desktop run.** The overview is now niri's fixed-zoom view of the endless grid, which you can pan; its checks pass on the desktop and are being added to the full automated run.
- **Multi-monitor and mixed-DPI checks** on real hardware.
- **ARM64 performance numbers.**

## Known limits

- Fullscreen-exclusive games cannot be tiled (no compositor can).
- Some UWP apps expose limited window control.
- Some anti-cheat tools dislike the low-level mouse hook that Alt+drag uses.
- Windows reserves some key combinations, such as `Ctrl+Alt+Tab`, so wiri cannot bind them. See [TROUBLESHOOTING](docs/TROUBLESHOOTING.md).

## Documentation

- [Quick start](docs/QUICKSTART.md): install, run, keys, config, scripting and autostart
- [Documentation](docs/DOCUMENTATION.md): every config option and the module reference
- [Architecture](docs/SPEC.md): the design and module overview
- [IPC protocol](docs/IPC_PROTOCOL.md): the protocol behind `wiri-ctl`
- [Troubleshooting](docs/TROUBLESHOOTING.md)
- [Comparison](docs/COMPARISON.md): wiri next to niri, komorebi and FancyZones
- [Performance](docs/PERF.md) and [niri parity](docs/parity/README.md)

## Contributing

Pull requests and issues are welcome. Build with `cargo build --release`, test with `cargo test --release --no-fail-fast`, and check with `cargo check --release --all-targets` (CI treats warnings as errors). [CONTRIBUTING.md](CONTRIBUTING.md) has the details, and the bug and feature templates are in `.github/ISSUE_TEMPLATE/`.

## License

wiri is MIT licensed. See [LICENSE](LICENSE).

## Acknowledgements

wiri takes its model from [niri](https://github.com/YaLTeR/niri) by Ivan Molodetskikh and its contributors, including the scrollable-tiling idea, the KDL config and much of the vocabulary. wiri is a separate Windows project, and thanks go to the niri team for the design.
