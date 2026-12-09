# Turning off the Windows shell pieces that wiri-shell replaces

Status: research (2026-12-09). Nothing in this document has been applied to any machine. It refines
the "What can be turned off" table in `wiri-shell.md`, and corrects it where noted.

Each claim below is marked with one of these tags:

- **[M]**: measured or read on the development laptop (ASUS GA605WV, Windows 11 Home Single
  Language 26H2, build 26300.10075, one 2560x1600 panel), using read-only queries only: processes,
  loaded modules, windows, registry values, ACLs and packages.
- **[S]**: from the cited sources only. Not tested here.
- **[I]**: my inference from [M] and [S] together. Needs a live test (see "Tests still to run").

## Summary

| Element | Chosen method | Where |
| --- | --- | --- |
| Taskbar | Keep the current `TaskbarGuard` (`ABM_SETSTATE` autohide, `SW_HIDE`, keeper). Add swallowing of Win+T and Win+B | Runtime |
| Volume OSD | Swallow `VK_VOLUME_UP/DOWN/MUTE` in wiri's existing `WH_KEYBOARD_LL` and apply the change through Core Audio, so Explorer never sees the key | Runtime |
| Brightness and other OSDs | No hook route exists (the change comes from firmware or a driver). Use an opt-in window guard on the Explorer OSD host window, after a live test on 26300 | Runtime, opt-in |
| Quick Settings, flyouts | Swallow Win+A and Win+Ctrl+V (and Win+K if wanted) in the hook and open wiri-shell's panel. Once nothing opens Quick Settings, `ShellHost.exe` never starts | Runtime |
| Notification centre, calendar | Not replaced yet: let Win+N through. Later, swallow it the same way | Runtime, later |
| Notification banners | Keep per-app `ShowBanner=0`. Add pre-seeding for every installed AUMID and a subkey watcher. Optional "strict" mode through Do Not Disturb | Runtime |
| Widgets | Uninstall `MicrosoftWindows.Client.WebExperience` for the current user (no admin) | Profile |
| Copilot, Phone Link, Teams, Game Bar | Per-user uninstall or Settings switches where they exist (most are not installed here) | Profile |
| Search | Keep SearchHost (Start needs it). Turn off search highlights in HKCU. Web results need an admin-written policy | Profile (partly admin) |
| Explorer as shell | Roadmap only. Replacing it breaks too much today | Not now |

The largest costs measured here are things wiri-shell cannot remove:
- TextInputHost: 117 MB private. It provides IME, emoji, clipboard history and voice typing.
- SearchHost plus its WebView2 tree: about 206 MB private, preloaded at login. Start needs it until wiri has a launcher.
- Explorer itself: 115–127 MB private.

The resident pieces wiri-shell can avoid or remove are much smaller:
- ShellHost: 36 MB. It is avoidable by never opening Quick Settings.
- Widgets: 10.5 MB.
- CrossDeviceResume: 31 MB.
- AIXHost: 35 MB. It may not be safely removable.

## Measurements on this machine [M]

Taken 2026-12-09 about 1 h after login. wiri was running and wiri-shell was not. The taskbar was
visible in autohide (`Shell_TrayWnd` at y=1598). CPU is over one 30 s window with user input
during it, so it is an upper bound.

| Process | Parent | Private MB | WS MB | Private WS MB | CPU 30 s | Threads | Handles | Started |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| explorer | (none) | 114.7–126.7 | 179–193 | 28.3 | 47 ms | 101–111 | 4222–4355 | login (09:05:09) |
| ShellExperienceHost | svchost (DcomLaunch) | 35.4–35.8 | 72–87 | 22.6 | 0 | 33–39 | 1466–1474 | 09:28:52 (not at login) |
| **ShellHost** (`System32\shellhost.exe`) | **sihost** | 36.4–36.5 | 69 | 24.8 | 0 | 31–34 | 985–991 | **10:06:54 (on demand)** |
| StartMenuExperienceHost | svchost | 66.1–82.7 | 102–142 | 6.4 | 0 | 38–42 | 1783–1969 | login |
| SearchHost | svchost | 56.3–58.0 | 102–110 | 6.5 | 0 | 35 | 1742 | login (09:05:10) |
| msedgewebview2 ×6 (all `--webview-exe-name=SearchHost.exe`) | SearchHost | **150.5 total** | 283 total | ~18 total | 0 | 165 total | 3852 total | login |
| TextInputHost | svchost | 116.7–116.8 | 117 | 9.3 | 0 | 81–82 | 2931 | login |
| WidgetBoard (WebExperience pkg) | svchost | 4.9–5.0 | 28 | 1.1 | 0 | 4–5 | 316 | login |
| WidgetService (WidgetsPlatformRuntime pkg) | svchost | 5.5 | 24 | 0.9 | 0 | 5 | 345 | login + 1 min |
| CrossDeviceResume (Client.CBS) | sihost | 30.9 | 45 | 2.1 | 0 | 30 | 1019 | login |
| AIXHost (Client.AIX, system package) | sihost | 35.4 | 50 | (n/a) | 0 | 31 | 1076 | login |
| LockApp | svchost | 36.0 | 67 | 0.1 | 0 | 36 (all suspended) | 1398 | 09:20 |
| sihost | svchost | 8.5 | 50 | 4.7 | 16 ms | 13 | 859 | login |
| ctfmon | svchost | 6.1 | 34 | 3.0 | 63 ms | 16 | 637 | login |
| Widgets.exe, PhoneExperienceHost, Copilot, ms-teams, GameBar | none of these were running | | | | | | | |

Notes:

- **Idle CPU is already ~0** for every shell host. The only thing to gain is memory: mainly
  commit charge (private bytes) and some working set. The "private working set" column shows how
  little of the private memory is resident in RAM for the suspended-style UWP hosts. Start
  (6.4 MB), Search (6.5 MB) and TextInputHost (9.3 MB) are mostly paged out or compressed.
- **ShellHost is on demand.** sihost started it an hour after login, presumably when Quick Settings or a
  tray flyout was first opened, and it stays resident afterwards. Its modules include
  `ControlCenter.dll` (Quick Settings).
- **ShellExperienceHost** loads `Windows.UI.ActionCenter.dll`, `NotificationControllerPS.dll`,
  `NotificationIntelligencePlatform.dll`, `Windows.UI.QuickActions.dll`, `QuickActionsDataModel.dll`,
  `NetworkUX.dll` and `audioses.dll`. That fits it still drawing toasts and the
  notification centre plus calendar [I].
- **Explorer** loads `Taskbar.dll`, `Taskbar.View.dll` (Client.Core), `twinui.pcshell.dll`,
  `SndVolSSO.dll` and the XAML runtime. No `XamlExplorerHostIslandWindow` or `NativeHWNDHost` window
  existed at the time, so the OSD host had not been created since Explorer started (it is lazy) [M].
- **SearchHost and its full WebView2 tree are preloaded at login.** This happens even though
  `SearchboxTaskbarMode=0` (no search box), `BingSearchEnabled=0`,
  `IsAADCloudSearchEnabled=0` and `IsMSACloudSearchEnabled=0` are all set.
- **`TaskbarDa=0`, yet WidgetBoard and WidgetService run.** The taskbar switch does not stop them.
- **Already set on this machine:** `HKCU\Software\Policies\Microsoft\Windows\Explorer\DisableNotificationCenter=1`.
  Who set it is unknown. See "Notification banners": it may interact with the listener.
- **`HKCU\Software\Policies` is read-only for the user.** Its ACL gives only `ReadKey` to the user,
  and Administrators/SYSTEM have full control. Every "HKCU policy" in this document therefore needs
  an elevated writer, even though it is per-user. A no-admin installer cannot set them.
- `StuckRects3\Settings` byte 8 is `0x03` (autohide bit set). No `shell-*-state.json` file exists, so
  this is the user's own autohide setting, not a leftover from wiri-shell.
- Installed: `MicrosoftWindows.Client.WebExperience` (removable), `Microsoft.WidgetsPlatformRuntime`,
  `Microsoft.YourPhone`, `MicrosoftWindows.CrossDevice`, `Microsoft.XboxGamingOverlay` (removable),
  `MicrosoftWindows.Client.AIX` (NonRemovable, system). Not installed: Copilot app, new Teams.
  Game DVR is off (`GameDVR_Enabled=0`, `AppCaptureEnabled=0`).
- wiri's hook already consumes Win+key binds in `WH_KEYBOARD_LL` and sends the `0xE8` mask key, so
  releasing Win does not open Start (`src/input/low_level_hook.rs:429`). Every "swallow the hotkey"
  recommendation below builds on that.

## Taskbar

| Method | Complete? | Saves | Admin | Restore | Risk | Live |
| --- | --- | --- | --- | --- | --- | --- |
| **A. Current: `ABM_SETSTATE` autohide + `SW_HIDE` on `Shell_TrayWnd`/`Shell_SecondaryTrayWnd` + keeper** (re-hide on `TaskbarCreated`, `WM_DISPLAYCHANGE`, `EVENT_OBJECT_SHOW`) | Yes for the visible bar on every monitor, including after an Explorer restart and when a monitor is added (a new secondary bar's show event is caught). Gaps: Win+T and Win+B move focus into the hidden taskbar. Win+1..9 still launch pinned apps (harmless). | Nothing. Explorer, the XAML taskbar view and the tray host keep running. Hidden windows are not composited, so GPU and CPU cost is ~0. | No | State file → `SW_SHOWNA` + old autohide state. Already built. | Low. The APIs are documented; only the class names are implementation detail. Live hide/restore passed 2026-12-08. | Immediate |
| B. Write `StuckRects3\Settings` byte 8 | Only sets autohide; does not hide the bar | Nothing | No | Old bytes | Medium. Explorer rewrites the value on restart, and one Insider build reverted edits ([techcommunity](https://techcommunity.microsoft.com/t5/windows-insider-program/windows-11-22533-breaks-taskbar-positioning/td-p/3062953)). Scripts still toggle it ([GitHub](https://github.com/FreelanceProgrammingServices/Toggle-Taskbar-Autohide)). | Explorer restart |
| C. Inject into Explorer (Windhawk, ExplorerPatcher style) | Can remove the bar for real | A little | No | Unload | High. Needs DLL injection and symbol-dependent hooks; ExplorerPatcher broke on 24H2 ([Neowin](https://www.neowin.net/news/windows-11-24h2-build-26052-breaks-explorerpatcher/)) | Immediate |
| D. No Explorer shell (`Winlogon\Shell`) | Yes | Explorer's tray parts | No (HKCU) | Delete the value, sign out | High (see "Explorer as a whole") | Sign-out |

**Choice: keep A.**
- `ABM_SETSTATE` is the documented live form of B: it writes the same value, so B adds nothing.
- Add `Win+T` and `Win+B` to the hook while the guard is active, so the shell bar shows and takes
  focus instead of the invisible taskbar.
- A known Windows issue: an autohidden taskbar's hover strip can end up below maximized windows on
  25H2 ([Microsoft Q&A](https://learn.microsoft.com/en-us/answers/questions/5848835/taskbar-auto-hide-hover-trigger-buried-by-maximize)).
  This matters only when the bar is restored, not while it is hidden.

**What hiding keeps running.** Explorer stays at 115–127 MB private and ~100 threads, and every tray
icon still talks to `Shell_TrayWnd`. The taskbar's share of that cannot be split out with read-only
tools. The full saving only comes from D.

## Volume and brightness OSD

**Where it is drawn (24H2+).** Explorer draws it in a `XamlExplorerHostIslandWindow` with the chain
`Windows.UI.Composition.DesktopWindowContentBridge` → `DesktopWindowXamlSource`. The window has an
empty title and the extended styles `WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`. The
older `NativeHWNDHost` → `DirectUIHWND` host is Windows 10 only, so HideVolumeOSD-style tools that
look for `NativeHWNDHost` do nothing on Windows 11
([HideVolumeOverlay](https://github.com/Xellly/HideVolumeOverlay),
[hide-volume-brightness-osd](https://github.com/louis141414/hide-volume-brightness-osd)) [S].

- The window is created lazily on the first OSD. None existed here at the time of measurement [M].
- The newest Windhawk mod (v1.9, tested on 25H2 26200) also injects into `ShellHost.exe` and
  `ShellExperienceHost.exe` besides Explorer. Part of the OSD family (media, airplane mode) may
  therefore have moved out of Explorer on newer builds. Which process draws the volume OSD on 26300 is
  **not verified** [S/I].

**Documented switches.** None turns the OSD off. 24H2/25H2 add only "Position of on-screen
indicators", which offers bottom centre, top centre or top left
([Insider blog 26120.4452](https://blogs.windows.com/windows-insider/2025/06/23/announcing-windows-11-insider-preview-build-26120-4452-beta-channel/),
[Windows Latest](https://www.windowslatest.com/2025/06/20/windows-11-will-let-you-change-on-screen-indicators-position-like-volume-flyout/))
[S].

**How tools do it today [S]:**

| Tool | Method | Notes |
| --- | --- | --- |
| `hide-volume-brightness-osd` (Windhawk) | Runs in Explorer, ShellHost and ShellExperienceHost. A 250 ms `SetTimer` loop finds the host with `FindWindowExW` and keeps it `SW_MINIMIZE`. If the host is missing, it sends `VK_VOLUME_MUTE` twice to create it. Restores with `SW_RESTORE`. | Polling. Needs an Explorer restart on install. The double mute is visible to apps. |
| HideVolumeOverlay | Out of process. Empty `SetWindowRgn` plus `SW_SHOWMINNOACTIVE`, and a WinEvent hook re-hides the window when it is shown | The authors say "minimizing alone isn't enough, because Explorer keeps the minimized window at its on-screen position." Tested on 23H2; 24H2+ "should work but is not yet confirmed". |
| win10-volume-brightness-osd (Windhawk) | Hooks `ShowWindow`/`SetWindowPos` inside Explorer for small `XamlExplorerHostIslandWindow`s | ([windhawk.net](https://windhawk.net/mods/win10-volume-brightness-osd)) |
| ModernFlyouts | Was the reference app; unmaintained, with open 24H2 issues | ([GitHub](https://github.com/ShankarBUS/ModernFlyouts)) |

**Methods for wiri:**

| Method | Complete? | Saves | Admin | Restore | Risk | Live |
| --- | --- | --- | --- | --- | --- | --- |
| **A. Hook: swallow `VK_VOLUME_UP/DOWN/MUTE` in wiri's `WH_KEYBOARD_LL`, apply ±2 % / mute through `IAudioEndpointVolume`, show wiri-shell's OSD** | Volume keys and HID consumer volume buttons (they reach LL hooks as `VK_VOLUME_*`). Explorer never sees the key, so the OSD host is never even created, including on the first press after login or after an Explorer restart. Not covered: volume changed by other routes (a Bluetooth headset's absolute volume, apps) and the media OSD from media keys. | Nothing resident (the host is never created) | No | Stop swallowing (wiri exits or the option is off) | Low. Documented APIs only. If wiri's hook stalls past `LowLevelHooksTimeout`, Windows removes it silently and keys fall back to Explorer, which is safe. | Immediate |
| B. Window guard on the OSD host: out of process, empty region plus minimize, re-hidden by `EVENT_OBJECT_SHOW`, like HideVolumeOverlay | Every OSD drawn in that window, including brightness, airplane mode and media. Gap: the first appearance before the guard finds the window (unless it is pre-created). Must tell the OSD window apart from other small Explorer XAML islands (context menus, previews) by style, size and owner. | Nothing (hidden only) | No | `SetWindowRgn(NULL)` + `SW_RESTORE` | Medium. Class and style matching is undocumented, and the window may move to ShellHost on newer builds. | Immediate |
| C. Inject into Explorer (Windhawk) | Best | Nothing | No | Unload | High (injection into Explorer) | Explorer restart |
| D. Registry switch | None exists | | | | | |

**Choice:**
- Use A for volume, now. wiri already owns the hook and wiri-shell already owns the volume
  provider and the OSD window.
- For brightness: on this ASUS the brightness keys are handled by firmware or the ATK driver, and the
  OSD follows the brightness change, not a key, so A cannot help. Use B, opt-in, only after a live test on
  26300 that records which process and window draws the OSD (see the tests below).
- Do **not** swallow the media keys: apps such as Spotify and browsers listen for them directly.

## Quick Settings, flyouts, notification centre and calendar

**Hosts on 26xxx:**

| Surface | Process | Evidence |
| --- | --- | --- |
| Quick Settings (Win+A) and the network, volume, battery, Bluetooth, cast and media pages that the tray icons open on 24H2 | `ShellHost.exe` (`System32`), a child of sihost, started on demand | [M]: parent, start time, `ControlCenter.dll` loaded. [S]: Windhawk Quick Settings mods target "Windows 11 24H2 or later (Quick Settings hosted by ShellHost)" ([Refined Quick Settings](https://github.com/HeyOkay/Refined-Quick-Settings-and-Sound), [windhawk-mods #6438](https://github.com/ramensoftware/windhawk-mods/pull/6438)) |
| Notification centre and calendar (Win+N), toast banners | `ShellExperienceHost.exe` | [M]: modules only. [I]: one AI-triaged issue claims ShellHost hosts the notification centre too ([gameframe #111](https://github.com/ranarn/gameframe/issues/111)). Not confirmed. |
| Clipboard history, emoji, IME candidates, voice typing (Win+V, Win+., Win+H) | `TextInputHost.exe` | [M]: the `Windows Input Experience` window |

**Hotkeys: hook, not `DisabledHotkeys`.**
- `DisabledHotkeys` (a REG_SZ of letters in `Explorer\Advanced`) only stops hotkeys that Explorer
  registers itself. It is read when Explorer starts, so it needs an Explorer restart and
  persists after wiri exits.
- Reports on Windows 11 are mixed: Win+F still worked for users who set it
  ([Geoff Chappell](https://geoffchappell.com/notes/windows/shell/explorer/globalhotkeys.htm),
  [voidtools forum](https://ftp.voidtools.com/forum/viewtopic.php?p=56413),
  [winhelponline](https://www.winhelponline.com/blog/winkey-shortcuts-not-working-enable-all-hotkeys/)) [S].
- One user found it also blocked another program's own hotkey ([elevenforum](https://www.elevenforum.com/t/disable-certain-hotkeys-hotkey-functions-screen-capture.32425/latest)).

The hook is runtime-only by nature, needs no restart and redirects instead of only blocking. A
mask key keeps Start from opening on Win release
([AutoHotkey `A_MenuMaskKey`](https://www.autohotkey.com/docs/v2/lib/A_MenuMaskKey.htm)), and wiri
already does this. Win+L and Ctrl+Alt+Del cannot be hooked; they are not needed.

Proposed default binds, active only while wiri-shell runs:

| Keys | Windows opens | wiri-shell action |
| --- | --- | --- |
| Win+A | Quick Settings | A quick panel (until one exists: the volume or network panel) |
| Win+Ctrl+V | Quick Settings sound output page | Volume panel, device list |
| Win+K | Cast page | Pass through (wiri-shell has no cast) |
| Win+N | Notification centre + calendar | Pass through until wiri-shell has a notification list |
| Win+Alt+D | Date/time flyout | Pass through until a clock panel exists |
| Win+T / Win+B | Focus the taskbar or tray | Show the bar and focus it |
| Win+W | Widgets | Swallow if Widgets is removed (otherwise the protocol may prompt) |
| Win+V, Win+., Win+H, Win+S, Win+Q, Win+G | TextInputHost, Search, Game Bar | Always pass through |

Also, wiri's own "show the Windows volume flyout" action must open wiri-shell's panel while the
shell runs. Otherwise it starts ShellHost.

**Keeping the host from starting.**
- ShellHost has no documented switch. It starts only when something opens Quick Settings [M/I].
  With the taskbar hidden (no tray icons to click) and the hotkeys redirected, nothing opens it,
  so it never starts in that session. That saves ~36 MB private and ~990 handles.
- Once started, it stays resident. Ending it is possible: it is the user's own process, and sihost
  starts it again on demand [I]. Still, killing Windows processes should not be a default.
- Do not use IFEO `Debugger` blocks: they need admin and break Settings' and accessibility's own
  ways of opening Quick Settings.
- Keep ShellExperienceHost. It draws toasts, which wiri's banner design and the notification centre
  still use.
- Never touch TextInputHost or ctfmon: they provide IME, clipboard history and the touch keyboard.

## Notification banners

| Switch | Banners | Notification centre and `UserNotificationListener` | Admin | Notes |
| --- | --- | --- | --- | --- |
| **Per-app `Notifications\Settings\<AUMID>\ShowBanner=0`** (current) | Off for that app | Kept ([M] in wiri-shell's M2 work) | No | Read per toast, so it applies live. Gap: an app's first toast, before its key exists. |
| `PushNotifications\ToastEnabled=0` (the master "Notifications" switch) | Off | **Off.** The master switch stops delivery, so nothing reaches the centre ([appuals](https://appuals.com/disable-notifications-windows-11)) [S/I] | No | Unusable: the listener goes empty |
| `Notifications\Settings\NOC_GLOBAL_SETTING_TOASTS_ENABLED=0` | Off | Unclear. Sources disagree on whether it means "all off" or DND, and some restart `WpnUserService` to apply it ([elevenforum](https://www.elevenforum.com/t/help-to-find-registry-key-that-turns-off-notification-on-w11-24h2.25353/post-467550), [NinjaOne](https://www.ninjaone.com/blog/windows-do-not-disturb-notifications/)) [S] | No | Undocumented, inconsistent. Not recommended. |
| **Do Not Disturb** (QuietHours profile `PriorityOnly`) | Off, except alarms, reminders, calls and "priority" apps | **Kept:** "other notifications are sent directly to the notification center" ([Microsoft Support](https://support.microsoft.com/en-us/windows/experience/notifications-and-do-not-disturb-in-windows)) [S] | No | Global, covers new apps. But priority senders still show banners, and Windows' own automatic rules (full screen, games) toggle it. |
| `HKCU\Software\Policies\...\Explorer\DisableNotificationCenter=1` (set here) | Still on ([MS Q&A](https://learn.microsoft.com/en-us/answers/a/12428433), [Policy CSP](https://learn.microsoft.com/nb-no/windows/client-management/mdm/policy-csp-notifications)) | Removes the centre UI. Whether toasts with banners off are then still kept for the listener is **unverified** | Yes (policy key ACL [M]) | Check whether wiri-shell's listener still sees `ShowBanner=0` toasts with this set |

**Setting DND from code.**
- There is no public API.
  - Write: the undocumented COM class `QuietHoursSettings` / `IQuietHoursSettings`, calling
    `put_UserSelectedProfile("Microsoft.QuietHoursProfile.PriorityOnly" | "…Unrestricted")`.
    Projects use it on 26200, and it moves Windows' own toggle
    ([bitdisaster/windows-focus-assist](https://github.com/bitdisaster/windows-focus-assist/blob/master/lib/quiethours_h.h),
    [traywise #10](https://github.com/SA-Kathir/traywise/pull/10),
    [python-win32 thread](https://www.mail-archive.com/python-win32@python.org/msg11979.html)) [S].
    The GUIDs are in that header.
  - Read: the state is published through the WNF name `WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED`
    (undocumented). No source documents writing it.
- **wiri-shell banner ownership.** There is no API that lets a third-party process own
  or replace toast rendering. The listener is read and remove only
  ([Microsoft Learn: notification listener](https://learn.microsoft.com/en-us/windows/apps/develop/notifications/app-notifications/notification-listener)).

**Choice: keep per-app `ShowBanner`, and close its gap without going global.**
1. **Pre-seed.** When the guard starts, write `ShowBanner=0` for every AUMID in `shell:AppsFolder`.
   M3's launcher enumerates these anyway; they cover packaged apps and every Start shortcut with
   an AUMID. Record each one as "absent before" in the existing state file, so restore deletes it.
   The value is read when a toast arrives, so a pre-created key works for the very first toast [I].
2. **Watch.** `RegNotifyChangeKeyValue(REG_NOTIFY_CHANGE_NAME, subtree)` on `Notifications\Settings`
   catches the key Windows creates for an unknown sender and suppresses it at once. Only the
   rare sender with no shortcut leaks a single banner.
3. **Optional "strict" mode** with DND through `IQuietHoursSettings`. Off by default, because:
   - it is undocumented COM;
   - priority senders still show banners;
   - wiri-shell currently shows nothing while Windows is in a quiet mode. It would have to tell its own DND apart
     from the user's (record "we turned it on" in the state file and restore only that).

## Widgets board

| Method | Effect | Saves | Admin | Restore | Risk | Live |
| --- | --- | --- | --- | --- | --- | --- |
| `Explorer\Advanced\TaskbarDa=0` | Button only. Win+W still works. **WidgetBoard and WidgetService still run** [M] | 0 | No, but direct registry writes are blocked ("access denied", UCPD-protected); only the Settings toggle works ([elevenforum](https://www.elevenforum.com/t/add-or-remove-widgets-button-on-taskbar-in-windows-11.32/latest), [MS Q&A](https://learn.microsoft.com/en-us/answers/questions/5638954/protected-registry-keys)) [S] | Settings | Low | Immediate |
| `HKLM\SOFTWARE\Policies\Microsoft\Dsh\AllowNewsAndInterests=0` | Turns off the whole Widgets experience, including Win+W ([Policy CSP](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-newsandinterests)) | Board. Whether the board and service processes still start is not documented | **Yes** (HKLM) | Delete value | Low, documented | Sign-out/restart |
| **`Get-AppxPackage MicrosoftWindows.Client.WebExperience \| Remove-AppxPackage`** (current user) | Removes `WidgetBoard.exe` (it lives in that package [M]) and the board | ~5 MB resident now, plus Widgets.exe and its WebView2 whenever the board opens. `WidgetService.exe` belongs to `Microsoft.WidgetsPlatformRuntime` [M]: a COM server that should no longer be activated [I] | No (package is `NonRemovable=False` [M]) | Microsoft Store "Windows Web Experience Pack" (`winget install 9MSSGKG348SP -s msstore`) | Medium. The pack also feeds lock-screen widgets and weather, and may come back after feature updates ([elevenforum](https://www.elevenforum.com/t/uninstall-and-reinstall-widgets-in-windows-11.13723/post-290961), [MS Q&A](https://learn.microsoft.com/en-us/answers/a/666615)) | Immediate |

**Choice:** a profile step that uninstalls per user, and records the package's full name and version so
it can be reinstalled. Also swallow Win+W while it is uninstalled.

## Copilot, Phone Link, Teams, Game Bar, background apps

| Item | State here [M] | Per-user switch that stops processes | Admin | Notes |
| --- | --- | --- | --- | --- |
| Copilot app | Not installed | Uninstall `Microsoft.Copilot` per user if present. `TurnOffWindowsCopilot` (user policy) is **deprecated and does not affect the new app** ([Policy CSP WindowsAI](https://learn.microsoft.com/en-gb/windows/client-management/mdm/policy-csp-windowsai), [techcommunity](https://techcommunity.microsoft.com/discussions/windows11/windows-11-24h2---copilot-removal/4275592/replies/4358678)) [S] | No | The policy key is admin-only anyway [M] |
| AIXHost (Client.AIX) | Running, 35 MB | None found; system package, `NonRemovable` | n/a | Probably the Copilot+ AI actions host (this is a Ryzen AI laptop) [I]. Leave it. |
| CrossDeviceResume | Running, 31 MB, started by sihost | `HKCU\Software\Microsoft\Windows\CurrentVersion\CrossDeviceResume\Configuration\IsResumeAllowed=0`, but users report it still runs. Unpairing under Settings > Mobile devices stops all phone features ([elevenforum](https://www.elevenforum.com/t/enable-or-disable-resume-app-from-device-and-continue-on-windows-11-pc.29671/post-530243), [techcommunity 2026](https://techcommunity.microsoft.com/discussions/windowsinsiderprogram/crossdeviceresume-has-reappeared-after-the-insider-preview-update-kb5089573/4523323)) [S] | No | Unreliable; offer it, measure it |
| Phone Link (`Microsoft.YourPhone`) | Installed, not running | Per-user uninstall | No | Restore from Store |
| Teams (new) | Not installed | Settings > Apps > Startup (the packaged `StartupTask` state) | No | |
| Game Bar (`Microsoft.XboxGamingOverlay`) | Installed, not running; DVR off | Already as off as it gets without uninstalling. Uninstalling makes Win+G and games' `ms-gamingoverlay:` links prompt "you'll need a new app" [I] | No | Leave it |
| Background apps | `GlobalUserDisabled` unset | `HKCU\...\BackgroundAccessApplications\GlobalUserDisabled=1` still exists in 2025 guides ([winaero](https://winaero.com/windows-11-disable-background-apps)), but only affects packaged apps' background tasks. It can stop packaged apps' notifications and background sync | No | Not in the default profile. The policy `LetAppsRunInBackground` is HKLM. |

## Search

- Start's search box needs SearchHost, so it stays. The preload cannot be turned off: sources agree
  there is no supported switch ([MS Q&A](https://learn.microsoft.com/en-us/answers/a/12737586),
  [elevenforum](https://www.elevenforum.com/t/stop-searchhost-exe-from-running.35311/post-586829)) [S].
  Killing it only delays the next Start search.
- Already set here: `BingSearchEnabled=0`, cloud search off. Yet the WebView2 tree (150 MB private)
  is still preloaded [M].
- **`HKCU\Software\Policies\Microsoft\Windows\Explorer\DisableSearchBoxSuggestions=1`**: some users
  report that SearchHost then stops loading web content in WebView2. Others on 24H2 saw no change
  ([elevenforum thread](https://www.elevenforum.com/t/searchhost-exe-still-running-with-microsoft-edge-webview2-sub-tasks-despite-windows-search-service-being-disabled.50968/))
  [S]. It **needs an elevated writer** (policy ACL [M]) and Explorer restart or sign-out.
- **Search highlights:** `HKCU\Software\Microsoft\Windows\CurrentVersion\SearchSettings\IsDynamicSearchBoxEnabled=0`.
  This is the Settings toggle: no admin, and it applies when Search next opens [I].

**Choice:**
- Profile: search highlights off (no admin).
- Optional profile step, behind one UAC prompt: `DisableSearchBoxSuggestions=1`. Measure the
  WebView2 tree before and after; up to ~150 MB is at stake.
- The real saving comes with M3: once wiri-shell's launcher replaces Start and Search, nothing
  opens them. They would still be preloaded at login, though.

## Explorer as a whole (roadmap)

`HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` is unset here, and HKLM
holds `explorer.exe` [M]. Setting a per-user shell value is honoured, but on 24H2 there is
little current evidence about what breaks. One report ran an old shell on 24H2 and advised against
daily use ([Windows Report](https://windowsreport.com/?p=1380172)). Kiosk-style replace mode
crashed Explorer on 24H2 ([MS Q&A](https://learn.microsoft.com/en-us/answers/a/8153857)) [S].

Expected breakage [I, from how these pieces depend on Explorer]:
- No Start or Search UI: their hosts are launched through Explorer's shell broker.
- No desktop icons, `Progman`/`WorkerW` or wallpaper slideshow.
- Explorer-hosted hotkeys (Win+E, Win+R, Win+X, Win+number) stop working.
- No OSD, no tray: apps' `Shell_NotifyIcon` fails until wiri-shell owns `Shell_TrayWnd`.
- Snap layouts and parts of Alt+Tab and Task View are hosted in Explorer and may go too.

KB5072911 ([Microsoft Support](https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/11/kb5072911-explorer-the-start-menu-and-other-xaml-dependent-apps-might-not-start-or-close-unexpectedl))
shows that XAML shell components depend on sihost and Client.Core registration, which a custom shell
must not disturb. An escape hatch must exist before any trial: Ctrl+Alt+Del → Task Manager → run
`explorer.exe`, plus a scheduled "restore Shell value" task.

## Runtime vs. profile

**Runtime** (wiri-shell or wiri does these only while the shell runs; each has a state file and
restores on exit, on `WM_ENDSESSION` and after a crash):

1. Taskbar guard (exists). Add Win+T/Win+B redirection.
2. Volume key interception in wiri's hook, plus the Core Audio step and wiri-shell's OSD. Restoring
   means the hook stops swallowing; no state file is needed.
3. Win+A and Win+Ctrl+V redirection (and later Win+N and Win+Alt+D); the wiri volume-flyout
   action is rerouted.
4. Banner guard (exists). Add AUMID pre-seeding and the subkey watcher.
5. Opt-in: the OSD window guard for brightness and other OSDs, after the live test.
6. Opt-in "strict banners": DND through `IQuietHoursSettings`. Record whether we turned it on, and
   restore only our own change.

**Profile** (a reversible opt-in "Windows offload profile", applied once from the installer or
settings, with `%LOCALAPPDATA%\wiri\offload-profile.json`):
- Each step records what it replaced: value or absent; package full name and version.
- Each step is undone step by step from that file.
- Before and after measurements use the script described in "Tests still to run".

| Step | Admin | Applies | Restore |
| --- | --- | --- | --- |
| Uninstall Web Experience Pack (Widgets) | No | Immediately | Store / winget `9MSSGKG348SP` |
| Search highlights off (`IsDynamicSearchBoxEnabled=0`) | No | Next Search open | Old value |
| Uninstall Phone Link / Copilot / Teams if present (each a separate checkbox) | No | Immediately | Store |
| `IsResumeAllowed=0` (CrossDeviceResume) | No | Sign-out | Old value. Measure whether the process still runs. |
| `DisableSearchBoxSuggestions=1` | **Yes** (one UAC prompt) | Explorer restart | Delete value |
| `AllowNewsAndInterests=0` (instead of uninstalling) | **Yes** | Sign-out | Delete value |

Not in either list:
- `ToastEnabled` and `NOC_GLOBAL_SETTING_TOASTS_ENABLED`: they kill delivery or are unclear.
- `DisabledHotkeys`: the hook does this better.
- `StuckRects3`: `ABM_SETSTATE` covers it.
- `GlobalUserDisabled`: too broad.
- Killing ShellHost, SearchHost or ShellExperienceHost.
- IFEO blocks: admin, and they break other ways into those features.
- Changing `Winlogon\Shell`: roadmap only.

## What each step could save (from the measurements)

| Step | Private MB | Working set MB | Threads / handles |
| --- | --- | --- | --- |
| ShellHost never started (hotkeys and flyout action redirected) | ~36 | ~69 | ~33 / ~990 |
| Widgets uninstalled | ~10.5 resident (board + service), more when the board would open | ~52 | ~10 / ~660 |
| CrossDeviceResume stopped (if `IsResumeAllowed` works) | ~31 | ~45 | 30 / ~1020 |
| SearchHost's WebView2 tree, if `DisableSearchBoxSuggestions` stops it | up to ~150 | up to ~283 | ~165 / ~3850 |
| Taskbar hidden | 0 | ~0 | 0 |
| OSD by hook | ~0 (the host window is never created) | small | |

The total realistic without admin is ~80 MB private. With the one admin step and a launcher that
removes the need for Search, it could reach ~230 MB. Idle CPU does not change: all of these idle at 0
already [M].

## Corrections to `wiri-shell.md`'s table

- Quick Settings and the flyouts are in **ShellHost.exe** on 24H2+ (on demand), not
  ShellExperienceHost. ShellExperienceHost keeps toasts and the notification centre.
- Volume OSD: "suppressed" should say how. Use the hook for keys; brightness needs a window guard.
- Search: the measured cost is ~206 MB private with WebView2, and it is preloaded even with the search box
  hidden and Bing off. "Turning off web results is a registry setting" is a policy that needs admin.
- Widgets: `TaskbarDa` is protected, and the board and service run anyway.

## Tests still to run (all need a live session; none was done here)

1. **OSD host on 26300.**
   - Run a window logger (EnumWindows plus `EVENT_OBJECT_SHOW` across all processes).
   - Press volume up then down, and brightness up then down.
   - Record the owning process, class chain, styles and size.
   - Then try out-of-process region plus minimize (method B) on it.
2. **Hook coverage.** With wiri swallowing `VK_VOLUME_*`, check the keyboard keys, the Fn keys and
   a Bluetooth headset's buttons. Confirm no Windows OSD appears and the volume steps match Windows'
   own.
3. **Win+A, Win+Ctrl+V, Win+N swallowed by wiri's hook.** Confirm that Quick Settings does not open
   and Start does not open on release. Over a session with the taskbar hidden, check that ShellHost
   never starts.
4. **Banners plus `DisableNotificationCenter=1`.** With the policy present (as now), toasts from an app with
   `ShowBanner=0` must still be listed by `UserNotificationListener`. Repeat without it (it needs
   an elevated delete; ask the user first).
5. **Pre-seeded `ShowBanner=0`** for an app that never notified: its first toast must show no banner.
6. **Widgets removal.** After a per-user uninstall and a sign-out, check whether WidgetService.exe still
   starts.
7. **`DisableSearchBoxSuggestions=1`.** After sign-out, compare the WebView2 tree's size and whether
   it starts at login at all.
8. **`IsResumeAllowed=0`.** After sign-out, check whether CrossDeviceResume.exe still starts.

## Sources

- HideVolumeOverlay: https://github.com/Xellly/HideVolumeOverlay
- hide-volume-brightness-osd (Windhawk, v1.9): https://github.com/louis141414/hide-volume-brightness-osd
- Windows 8/10 Style Volume & Brightness OSD (Windhawk): https://windhawk.net/mods/win10-volume-brightness-osd
- ModernFlyouts: https://github.com/ShankarBUS/ModernFlyouts
- On-screen indicator position (Insider 26120.4452): https://blogs.windows.com/windows-insider/2025/06/23/announcing-windows-11-insider-preview-build-26120-4452-beta-channel/
- Windows Latest on the OSD position: https://www.windowslatest.com/2025/06/20/windows-11-will-let-you-change-on-screen-indicators-position-like-volume-flyout/
- Refined Quick Settings and Sound (ShellHost on 24H2): https://github.com/HeyOkay/Refined-Quick-Settings-and-Sound
- windhawk-mods PR 6438: https://github.com/ramensoftware/windhawk-mods/pull/6438
- gameframe issue 111 (ShellHost): https://github.com/ranarn/gameframe/issues/111
- Geoff Chappell, Explorer global hotkeys: https://geoffchappell.com/notes/windows/shell/explorer/globalhotkeys.htm
- voidtools forum on `DisabledHotkeys` on Windows 11: https://ftp.voidtools.com/forum/viewtopic.php?p=56413
- winhelponline on `DisabledHotkeys`: https://www.winhelponline.com/blog/winkey-shortcuts-not-working-enable-all-hotkeys/
- elevenforum, `DisabledHotkeys` side effect: https://www.elevenforum.com/t/disable-certain-hotkeys-hotkey-functions-screen-capture.32425/latest
- AutoHotkey `A_MenuMaskKey`: https://www.autohotkey.com/docs/v2/lib/A_MenuMaskKey.htm
- Microsoft Support, notifications and Do Not Disturb: https://support.microsoft.com/en-us/windows/experience/notifications-and-do-not-disturb-in-windows
- Microsoft Learn, notification listener: https://learn.microsoft.com/en-us/windows/apps/develop/notifications/app-notifications/notification-listener
- bitdisaster/windows-focus-assist (`IQuietHoursSettings`): https://github.com/bitdisaster/windows-focus-assist/blob/master/lib/quiethours_h.h
- traywise PR 10 (DND on 26200): https://github.com/SA-Kathir/traywise/pull/10
- python-win32 thread on Focus Assist COM: https://www.mail-archive.com/python-win32@python.org/msg11979.html
- `ToastEnabled`: https://appuals.com/disable-notifications-windows-11
- `NOC_GLOBAL_SETTING_TOASTS_ENABLED` reports: https://www.elevenforum.com/t/help-to-find-registry-key-that-turns-off-notification-on-w11-24h2.25353/post-467550 and https://www.ninjaone.com/blog/windows-do-not-disturb-notifications/
- `DisableNotificationCenter`: https://learn.microsoft.com/nb-no/windows/client-management/mdm/policy-csp-notifications and https://learn.microsoft.com/en-us/answers/a/12428433
- Policy CSP NewsAndInterests: https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-newsandinterests
- `TaskbarDa` protected: https://www.elevenforum.com/t/add-or-remove-widgets-button-on-taskbar-in-windows-11.32/latest and https://learn.microsoft.com/en-us/answers/questions/5638954/protected-registry-keys
- UCPD background: https://oofhours.com/2025/05/02/what-is-windows-11s-new-ucpd-feature/
- Widgets uninstall and reinstall: https://www.elevenforum.com/t/uninstall-and-reinstall-widgets-in-windows-11.13723/post-290961 and https://learn.microsoft.com/en-us/answers/a/666615
- Policy CSP WindowsAI (`TurnOffWindowsCopilot` deprecated): https://learn.microsoft.com/en-gb/windows/client-management/mdm/policy-csp-windowsai
- Copilot removal on 24H2: https://techcommunity.microsoft.com/discussions/windows11/windows-11-24h2---copilot-removal/4275592/replies/4358678
- CrossDeviceResume: https://www.elevenforum.com/t/enable-or-disable-resume-app-from-device-and-continue-on-windows-11-pc.29671/post-530243 and https://techcommunity.microsoft.com/discussions/windowsinsiderprogram/crossdeviceresume-has-reappeared-after-the-insider-preview-update-kb5089573/4523323
- Background apps: https://winaero.com/windows-11-disable-background-apps
- SearchHost and WebView2: https://www.elevenforum.com/t/searchhost-exe-still-running-with-microsoft-edge-webview2-sub-tasks-despite-windows-search-service-being-disabled.50968/, https://www.elevenforum.com/t/stop-searchhost-exe-from-running.35311/post-586829 and https://learn.microsoft.com/en-us/answers/a/12737586
- StuckRects3 reverting: https://techcommunity.microsoft.com/t5/windows-insider-program/windows-11-22533-breaks-taskbar-positioning/td-p/3062953
- StuckRects3 toggle script: https://github.com/FreelanceProgrammingServices/Toggle-Taskbar-Autohide
- Autohide hover strip below maximized windows: https://learn.microsoft.com/en-us/answers/questions/5848835/taskbar-auto-hide-hover-trigger-buried-by-maximize
- ExplorerPatcher broken by 24H2: https://www.neowin.net/news/windows-11-24h2-build-26052-breaks-explorerpatcher/
- Old shell on 24H2: https://windowsreport.com/?p=1380172
- Kiosk replace mode on 24H2: https://learn.microsoft.com/en-us/answers/a/8153857
- KB5072911: https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/11/kb5072911-explorer-the-start-menu-and-other-xaml-dependent-apps-might-not-start-or-close-unexpectedl

Not reachable: `justdiegocom/explorer-lite` (PR 11, "so ShellHost.exe can go") returned 404.
