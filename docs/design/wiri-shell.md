# wiri-shell: replacing the Windows shell UI

Status: in progress. All shell work lives in the `shell` jj workspace (`wiri-ws-shell`).

## Progress

| Milestone | State |
| --- | --- |
| First bar: IPC client, taskbar guard, GPUI app bar per monitor | Done |
| wiri re-lays out on work-area change; ignores `wiri-shell.exe` windows | Done |
| M0: GPUI idles at 0 CPU; shell perf script | Done: 0 ms CPU over 30 s idle (was ~1 s); see Performance |
| M1: `shell { }` config, wiri supervises the shell, taskbar live test | Mostly done (see below) |
| M2: panels and providers | Mostly done (see below) |
| M3: tray host and launcher | Not started |
| M4: offload Windows, measured | Not started |

### M1 status

Done: the `shell { }` section (parsed, validated, sent as `shell_config_changed` and answered by the
`shell_config` request); the bar applies modules, position, height, clock format and
`replace-taskbar` live; wiri starts the shell, restarts it with backoff, stops it with Ctrl+Break
(terminating after 3 s) and kills it with wiri through a job object; release zips ship
`wiri-shell.exe`; one shell per session (`Local\wiri-shell` mutex); the shell logs to
`%LOCALAPPDATA%\wiri\wiri-shell.log`; the taskbar hide/restore live test passed (2026-12-08).

Open:
- Not yet exercised live: wiri supervising the shell end to end (start, crash restart, Ctrl+Break
  stop), Explorer restart and monitor plug with the taskbar hidden, a real fullscreen app.
- Release CI builds the shell with warnings denied and outside the shared cache; ARM64 unverified.
- The IPC schema version stays 1.3 although a new event was added (policy says 1.4).
- Private memory is 39–40 MB, at the edge of the 40 MB budget.

The Inno Setup installer ships `wiri-shell.exe` (2026-12-09; the fixture test only runs on ARM64,
the compile was checked here).

### M2 status

Done (2026-12-09): the provider worker (`shell/core/src/providers.rs`: one thread per provider,
COM + message loop, latest-snapshot channel, commands, wakers, timers); providers for audio,
network, Bluetooth, media, brightness, power and notifications, each behind a Cargo feature, with a
read-only live example each; banner suppression (`banners.rs`, per-app `ShowBanner`, state file,
restore on exit and after a crash); the bar's service plumbing, panel window, OSD window, icon
font and the battery module and panel. The default bar has numbered workspaces on the left,
the date and time in the center, and `media network bluetooth volume battery power` on the
right. `bar { autohide }` and `notifications { on; replace-windows }` are enabled by default.

Also done (2026-12-09): the volume (wheel steps, middle-click mute, device and per-app sliders),
network, Bluetooth and media modules and panels; a shared keyboard-accessible slider, switch and
icon button (`bar/src/components.rs`); the volume and brightness OSD triggers; brightness sliders
in the battery panel (an open panel can start a provider for its own life); autohide (`ABM_NEW`
without `ABM_SETPOS`, so no space is reserved; a 1 px topmost strip; shown on pointer contact,
hidden 400 ms after it leaves unless a panel is open; gone under a full-screen app; toggled
live); the workspace flash (1.2 s on the monitor whose active workspace changed); notification
pop-ups (top right, at most 3 plus "+N more", 6 s, hover pauses, × closes, Clear removes from
Windows, a click opens `ms-actioncenter:`, nothing while Windows is in a quiet mode) and the banner
guard (`--restore-notifications`).

Open:
- **Idle CPU with Bluetooth.** With the radio on and a device connected, the Bluetooth provider's
  `DeviceWatcher`s cost 31–47 ms per 30 s on WinRT pool threads; 0 ms with the radio off. Find
  which watcher (likely the device-node battery watcher or AEP updates for the connected device)
  and filter or drop it. Every other provider idles at 0.
- **Memory.** 39–41 MB with no providers; all modules about 44–45 MB (Bluetooth 2–3 MB, the others
  0–1 MB each). Over the 40 MB budget: look at gpui's baseline first.
- **A clean idle number for the hidden bar** with every module and notifications on (the runs so
  far had user input during them).
- Not exercised live: real volume/brightness key changes (OSD), pop-up hover-pause and body click,
  real charging changes, external DDC/CI monitors, Bluetooth battery levels.
- The slider follows a drag only while the pointer stays over it.
- The network provider failed to start once in about 15 runs (radio access requested by two
  providers at once is the guess).
- A new app's first notification still shows Windows' banner (no Settings key until it notifies).

Findings:
- Wi-Fi network names need Windows' location access for desktop apps (24H2+). Without it the
  network panel shows the connected network only and links to the privacy setting.
- `UserNotificationListener` works unpackaged, but `NotificationChanged` does not
  (`0x80070490`). The provider wakes on the per-app `LastNotificationAddedTime` registry writes
  and on notification-database writes outside its own listings: 0 wakes over 60 s idle.
- Clicking a pop-up cannot run the toast's own action (no launch arguments reach a listener); it
  opens the notification centre.
- Connecting/disconnecting Bluetooth devices has no public API; audio devices are possible later
  through `KSPROPSETID_BtAudio`.

## Goals

1. Turn off as much of the Windows shell UI as can be turned off, and measure what that saves.
2. Ship a GPUI bar at the top of every monitor by default, with volume, Wi-Fi, Bluetooth, battery,
   media and tray panels that replace the Windows flyouts. It auto-hides by default (like the
   taskbar's setting) and flashes briefly on a workspace change.
3. Show notifications in the shell's own GPUI pop-ups, replacing Windows' banners.
4. Make it one configurable system with wiri, at the lowest resource cost we can manage.

## Resource rules

These apply to every milestone. A change that breaks one needs a measured reason.

- **Zero idle CPU.** Nothing wakes without a reason: no polling and no per-frame redraws. A widget
  wakes on an OS event (COM callback, WinRT event, window message) or once per visible clock tick.
- **Pay only for what is shown.** A provider (audio, network, Bluetooth, ...) starts only when a
  configured widget needs it, and stops when that widget is removed.
- **Panels exist only while open.** A flyout is a GPUI window created on open and destroyed on
  close, so its swapchain and text caches are freed.
- **One process.** Every bar, panel and OSD lives in the one `wiri-shell.exe`.
- **Budget.** With bars only and panels closed: idle CPU at 0 (below the 15.6 ms counter resolution
  over 30 s, as in `docs/PERF.md`) and private memory under 40 MB. Each milestone records its numbers.

## What can be turned off

Measured on the development laptop (2026-12-02, RAM in use / private):

| Windows piece | Cost | Plan | Can it go? |
| --- | --- | --- | --- |
| Taskbar (`Shell_TrayWnd`, in Explorer) | part of Explorer's 56 / 299 MB | Hidden by `TaskbarGuard` (done, not yet live-tested) | Hidden, yes. Explorer keeps running. |
| Tray icons | (in Explorer) | wiri-shell hosts them (M3) | Yes, through an undocumented but widely used technique: receive `Shell_NotifyIcon` traffic as a tray window |
| Start menu (`StartMenuExperienceHost`) | 5 / 70 MB | wiri-shell launcher (M3); `Win` opens it | Its process can be stopped once nothing opens Start. Not removable. |
| Search (`SearchHost` + WebView2) | ~32 / 260 MB | Launcher search replaces it (M3) | Same as Start. Turning off web results is a registry setting. |
| Volume / brightness OSD | (in Explorer) | wiri-shell OSD (M2), system OSD suppressed | Yes |
| Quick Settings, network/volume/battery flyouts (`ShellExperienceHost`) | 7 / 42 MB | wiri-shell panels (M2) | The flyouts are replaced. The host stays: it also draws toast notifications. |
| Widgets board | WebView2 when opened | Uninstall the Web Experience package (M4, reversible) | Yes |
| Copilot, Phone Link, Teams auto-start, Game Bar | varies | Opt-in debloat profile (M4, reversible) | Yes |
| Text input host | 18 / 118 MB | Keep | No: IME, emoji panel, touch keyboard |
| Lock screen, sign-in, UAC, Ctrl+Alt+Del, DWM | — | Keep | No |
| Explorer as the shell | 56 / 299 MB | Experiment (M4): wiri as the per-user shell | Possible, with known breakage; only after tray, launcher and panels exist |

The honest total is a few hundred MB of private memory and roughly 100–200 MB of RAM actually in
use. Idle CPU barely changes, because these processes are already idle. The bigger wins on that
machine were elsewhere (Defender scanning build folders, background apps), which is why M4 includes
a reversible debloat profile and not only shell replacement.

## Architecture

```
wiri.exe ──IPC (named pipe, event stream)──▶ wiri-shell.exe
   │  spawns and restarts it                     ├─ bars (one GPUI window per monitor, app bar)
   │  owns config.kdl                            ├─ panels / OSD / launcher (GPUI windows, on demand)
   └─ re-lays out on work-area change            └─ providers (core, UI-free, event-driven)
                                                     audio · network · bluetooth · power · media
                                                     · brightness · tray host · app index
```

- **`shell/core`**: providers with a common shape: `start()` subscribes to OS events, publishes an
  immutable snapshot through a bounded(1) channel, `drop` unsubscribes. Unit-testable without UI.
- **`shell/bar`**: views, the theme tokens and window plumbing (app bar, no-activate popups).
- **Config**: a `shell { }` section in wiri's `config.kdl`, so there is one file, one include
  system and one reload path. wiri validates and forwards it to the shell over IPC
  (`shell_config_changed`), so the shell never parses files itself and errors appear in one place.
- **Lifecycle**: wiri starts `wiri-shell.exe` when `shell { on }` is set, restarts it with backoff
  if it crashes, and stops it on exit. The taskbar is restored on every exit path, including a crash
  (state file plus restore on next start, already built).
- **Settings**: a Shell page in `wiri-settings` for the common options; KDL for the rest.

### Config sketch

```kdl
shell {
    on
    replace-taskbar                 // hide the Windows taskbar while the shell runs
    bar {
        position "top"
        height 32
        left   "workspaces"
        center "clock"
        right  "media" "network" "bluetooth" "volume" "battery" "power"
    }
    osd { volume; brightness }      // replace the Windows OSD
    clock { format "%a %d %b %H:%M" }
}
```

### Config contract

`shell/core/src/config.rs` (`ShellConfig`) is the source of truth for the shape. wiri parses the
KDL above, validates it (module names from `Module::NAMES`, height 16..=128, a non-empty clock
format) and sends it as `{"type":"shell_config_changed","data":{"config":ShellConfig}}`, after
`config_loaded` in the state-first replay and again on every reload that changes it. KDL names are
kebab-case (`replace-taskbar`), JSON names snake_case (`replace_taskbar`); module names are
kebab-case in both. Without a `shell { }` section the shell is off; the bundled default config for
new installs turns it on.

## Providers (M2)

| Provider | API | Wake source |
| --- | --- | --- |
| Audio: default device, volume, mute, per-app sessions, device switching | Core Audio (`IMMDeviceEnumerator`, `IAudioEndpointVolumeCallback`, `IAudioSessionNotification`); switching default device needs the undocumented `IPolicyConfig` | COM callbacks |
| Wi-Fi: state, SSID, signal, scan, connect | Native Wifi (`WlanRegisterNotification`, `WlanScan`, `WlanConnect`); `Windows.Networking.Connectivity` for internet status | WLAN notifications, `NetworkStatusChanged` |
| Bluetooth: radio on/off, paired devices, connect | `Windows.Devices.Radios`, `Windows.Devices.Enumeration` (`DeviceWatcher`), `Windows.Devices.Bluetooth` | WinRT events |
| Battery / power | `GetSystemPowerStatus`, `RegisterPowerSettingNotification` | Window messages |
| Media: now playing, play/pause/next | `GlobalSystemMediaTransportControlsSessionManager` | WinRT events |
| Brightness | WMI `WmiMonitorBrightness` (internal panel), DDC/CI (external) | WMI event, on demand |
| Notifications (pop-ups; banner suppression) | `UserNotificationListener` (works unpackaged; its event does not), per-app `ShowBanner` | Registry change notification on `Notifications\Settings`, notification-database directory writes |
| Power | `GetSystemPowerStatus` | `RegisterPowerSettingNotification`, `WM_POWERBROADCAST` (hidden top-level window: broadcasts skip message-only windows) |

## Milestones

**M0: foundation.** The bar idles at about 2.5% of a core because GPUI 0.2.2 redraws every
window on every vblank. Patch GPUI (a `[patch.crates-io]` fork, or a newer upstream revision if it
is fixed there) so a window presents only when invalidated. Add a shell perf script modeled on
`docs/PERF.md` (idle CPU over 30 s, private bytes, working set) and record the baseline. Exit
criterion: idle CPU at 0 with three bars open.

**M1: integration.** `shell { }` config section, validated by wiri and pushed over IPC with hot
reload. wiri supervises the shell process. Live-test `replace-taskbar` (Explorer restart, monitor
plug, fullscreen app, Win key). Bar layout driven by config. Package `wiri-shell.exe` in releases.

**M2: panels and providers.** The provider pattern and the panel window (anchored popup, created on
open, closes on outside click or Esc, keyboard navigable). Volume widget, panel and OSD (replacing
wiri's current "show the Windows volume flyout"), Wi-Fi, Bluetooth, battery, media, brightness.
Providers are independent of one another, so they can be built in parallel.

**M3: tray and launcher.** Tray host (icons, tooltips, clicks and context menus forwarded to their
owners, `TaskbarCreated` re-broadcast so apps re-add icons). Launcher with an app index from Start
menu shortcuts and the AppsFolder (packaged apps), fuzzy search, bound to `Win`.

**M4: offload Windows.** Reversible profile, applied from Settings with a restore point: suppress
the system OSD, stop Start/Search hosts while the launcher replaces them, Widgets/Copilot removal,
web search off, background-app defaults. Then the shell-replacement experiment (wiri-shell as the
per-user `Winlogon\Shell`), with a documented escape hatch and a list of what breaks. Before/after
measurements for each step, recorded like `docs/PERF.md`.

## Risks

- **GPUI is pre-1.0.** Pin it exactly; keep GPUI types out of `core`, so the renderer could be
  swapped later.
- **Tray hosting and `IPolicyConfig` are undocumented.** Both are widely used by other shells, but
  can break with a Windows update. Isolate each behind its provider and fail soft (hide the widget).
- **Explorer re-showing its UI.** The taskbar keeper re-hides on Explorer restart, display change
  and show events; it must be live-tested on 24H2+ builds before it is the default.
- **Accessibility.** GPUI's screen-reader support on Windows is limited. Panels must be keyboard
  navigable, and the Windows flyouts remain reachable (`ms-settings:` links) for users who need them.

## Performance

### Idle GPUI (M0)

gpui 0.2.2's Windows vsync thread waits on `DwmFlush` every vblank and invalidates every window,
so each window's UI thread handles a `WM_PAINT` 160-240 times a second and draws nothing. The fix
is vendored as `shell/vendor/gpui` with `shell/vendor/gpui-idle-vsync.patch`, applied through
`[patch.crates-io]` (see `shell/vendor/README.md`). Neither crates.io (newest 0.2.2) nor Zed `main`
(Windows backend now `crates/gpui_windows`) has a fix yet.

The patch adds a `VSyncGate`: an atomic request mask, a `parked` flag and an auto-reset event,
shared by the vsync thread and every window. The thread ticks for 100 ms after a frame request
and for 1.25 s after input, which outlasts gpui's 1 s of presenting after input. Then it parks
with no timeout. It also waits on the D3D11 device-removed event while parked, and checks for
device loss before it resumes. Wake sources:

- **gpui core.** Through `PlatformWindow::frame_waker()`, stored on the window invalidator:
  - window creation
  - every `notify` (`invalidate_view`)
  - `set_dirty(true)` (`Window::refresh`, `refresh_windows`, bounds, activation and hover changes)
  - `on_next_frame` and `request_animation_frame`
  - the end of any `draw`, so a draw outside a frame still gets presented
- **Windows backend.** `open_window`, plus these messages:
  - mouse, keyboard, IME and non-client mouse messages, mouse-leave
  - `WM_ACTIVATE`, `WM_SIZE`, `WM_DPICHANGED`, `WM_DISPLAYCHANGE`, `WM_SHOWWINDOW`

### Measuring

`scripts/shell-perf.ps1 [-Exe path] [-Json]` starts the bar with `--exit-after`, waits 5 s, then
takes one 30 s sleep with nothing in between. It reports kernel+user CPU (`TotalProcessorTime`,
15.625 ms steps), `QueryProcessCycleTime`, per-thread cycles by thread name, private bytes, working
set, threads, handles and GDI/USER objects. It also says whether wiri was running, whether there
was user input, and the primary work area after exit. It never passes `--hide-taskbar`.

### Numbers

Development laptop: 2560x1600 panel at 240 Hz, AMD 890M (gpui's device), one bar, release
builds of the same bar code, installed wiri daemon running and connected. Taken 2026-12-08 while
the machine was in use, so each row is one run.

| 30 s idle | CPU | Cycles | VSyncProvider / main thread cycles | Private | Working set | Threads | Handles |
| --- | --- | --- | --- | --- | --- | --- | --- |
| gpui 0.2.2 | 953 ms (3.2%) | 1.74 G | 548 M / 1.19 G | 39.6 MB | 50.1 MB | 36 | 1124 |
| gpui 0.2.2 | 1391 ms (4.6%) | 1.65 G | 453 M / 1.20 G | 39.4 MB | 60.0 MB | 36 | 1124 |
| gpui 0.2.2, bar hidden by a full-screen app | 31 ms | 399 M | 397 M / 0.9 M | 39.1 MB | 59.5 MB | 37 | 1129 |
| patched | **0 ms** | 1.15 M | 0 / 0 | 40.2 MB | 58.8 MB | 36 | 1125 |
| patched, minute tick inside the interval | 15.6 ms (one step) | 11.9 M | 3.0 M / 6.4 M | 39.1 MB | 48.8 MB | 37 | 1127 |

An earlier set of runs (2026-12-04, older bar code) gave the same picture: 750 ms and 1.31 G
cycles before, and 0 ms with 2.4-2.8 M cycles after. Each clock tick wakes the bar for one frame
plus the 100 ms grace. Memory, threads and handles do not change.

Correctness was checked with `ZED_MEASUREMENTS=1`, which makes gpui log each drawn frame:

- While idle: 0 frames, and 0 cycles on the vsync and main threads.
- A posted `WM_MOUSEMOVE` over the workspace pills: 3 frames within 0.4 s.
- 1.25 s later: parked again, 0 cycles.
- On the minute boundary: exactly 1 frame, and screenshots show the clock moving on.
- After `--exit-after`: the primary work area is back to `0,0,2560,1600`.

Private bytes are about 39-40 MB, at the edge of the 40 MB budget. That is the next thing to look
at, and it is independent of this patch.
