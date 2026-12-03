# wiri-shell: replacing the Windows shell UI

Status: in progress. All shell work lives in the `shell` jj workspace (`wiri-ws-shell`).

## Progress

| Milestone | State |
| --- | --- |
| First bar: IPC client, taskbar guard, GPUI app bar per monitor | Done |
| wiri re-lays out on work-area change; ignores `wiri-shell.exe` windows | Done |
| M0: GPUI idles at 0 CPU; shell perf script | In progress |
| M1: `shell { }` config, wiri supervises the shell, taskbar live test | In progress |
| M2: panels and providers | Not started |
| M3: tray host and launcher | Not started |
| M4: offload Windows, measured | Not started |

## Goals

1. Turn off as much of the Windows shell UI as can be turned off, and measure what that saves.
2. Ship a GPUI bar at the top of every monitor by default, with volume, Wi-Fi, Bluetooth, battery,
   media and tray panels that replace the Windows flyouts.
3. Make it one configurable system with wiri, at the lowest resource cost we can manage.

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
        center "title"
        right  "tray" "media" "network" "bluetooth" "volume" "battery" "clock"
    }
    osd { volume; brightness }      // replace the Windows OSD
    clock { format "%H:%M" }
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
| Notifications (count, list) | `UserNotificationListener` | Needs package identity: a sparse MSIX package. Deferred. |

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
