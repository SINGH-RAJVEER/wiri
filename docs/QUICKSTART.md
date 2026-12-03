# wiri Quickstart — Three Minutes to Tiling

A scrollable-tiling window manager for Windows, inspired by
[niri](https://github.com/YaLTeR/niri).

This guide assumes a fresh Windows 10 or 11 machine.

---

## 1. Install Wiri

Run the `WiriSetup` EXE for your PC. Choose `x64` for Intel or AMD PCs and
`arm64` for Windows on Arm. [Wiri releases](https://github.com/jolionlands/wiri/releases)

## 2. Open Wiri Settings

Open **Wiri Settings** from Start. Wiri starts at your next sign-in by default.
Use **Start with Windows** in Settings to change that preference.

## 3. Run Wiri

To start window management immediately, open **Wiri** from Start.

A tray icon appears. Newly tiled windows fill the monitor's work area and
join the current workspace's scrollable strip. On a Precision Touchpad,
swipe left with three fingers for the next window or right for the previous one.

## 4. Default keybindings

The default Mod key is **Win**. Press `Win+Shift+/` to open the hotkey sheet
or run `wiri-ctl bindings` for your active bindings. The
[README](../README.md#default-key-bindings) lists the most common shortcuts.

## 5. Edit the config

wiri looks for `config.kdl` in this order:

1. `--config` on the command line
2. `$WIRI_CONFIG`
3. `$NIRI_CONFIG`
4. `%APPDATA%\wiri\config.kdl`

On a fresh install, Wiri creates the bundled configuration at the last path.

```powershell
notepad $env:APPDATA\wiri\config.kdl
```

The config is hot-reloaded on save (~100 ms debounce).  Or right-click
the tray icon → *Reload config*.

## 6. Drive it from scripts

`wiri-ctl` talks to the running daemon over a named pipe and returns
human-friendly output by default — pass `--json` for raw output suitable
for scripting.

```powershell
wiri-ctl state                          # summary block
wiri-ctl windows                        # the managed windows, in niri's shape
wiri-ctl window-list                    # the managed windows, in wiri's older shape
wiri-ctl workspaces                     # the workspaces, in niri's shape
wiri-ctl switch-workspace 3
wiri-ctl spawn 'wt.exe'
wiri-ctl set-column-width 1/2
wiri-ctl events --types '*'             # tail the event stream
wiri-ctl windows --json | jq '.result'  # raw JSON
```

## 7. Autostart with Windows

```powershell
wiri-ctl --help
wiri.exe --register-autostart  # Enable startup for a portable build on PATH
```

The startup helper writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
and never touches HKLM.

For an installed copy, use **Wiri Settings → Home → Start with Windows** and save your changes. [Windows setup](WINDOWS-SETUP.md) · [Native Settings](NATIVE-SETTINGS.md)

## Where to next

* [`docs/SPEC.md`](SPEC.md) — full architecture + module overview
* [`docs/COMPARISON.md`](COMPARISON.md) — wiri vs niri vs komorebi vs FancyZones
* [`docs/modules/INPUT.md`](modules/INPUT.md) — hotkey action names
* [`docs/modules/CONFIG.md`](modules/CONFIG.md) — KDL syntax reference
* [`docs/modules/IPC.md`](modules/IPC.md) — wiri-ctl protocol
