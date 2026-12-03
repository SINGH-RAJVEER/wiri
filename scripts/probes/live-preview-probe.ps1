# Live-preview probe: do applications keep rendering while the overview shows them?
#
# The overview draws live DWM thumbnails, but a thumbnail only moves while its source window
# keeps producing frames. Applications stop doing that when they believe they are hidden or
# covered. This probe measures, per placement, how many frames each fixture renders per second
# before, during and after the overview:
#
#   flip-probe  examples/flip_probe.rs, a DXGI flip-model window that stops drawing on
#               DXGI_STATUS_OCCLUDED like a game (FlipProbeFrames / FlipProbeOccluded props).
#               One normal window per workspace, one --borderless "game" on workspace 3.
#   raf-probe   scripts/live-fixtures/raf-probe.html in a Chromium --app window; the title
#               carries the requestAnimationFrame count and document.visibilityState.
#
# Placements: workspace 1 holds three 80%-wide columns (the focused one is on screen, the first
# is parked below every monitor), workspace 2 and 3 are inactive. Each hide method runs once.
#
# Owns the desktop: takes Global\wiri-live-test, refuses to run beside any wiri process, starts
# its own wiri from this checkout with its own config and pipe, and closes everything it opened.
param(
    [string]$Out = '',
    [string]$Root = '',
    [string]$Browser = '',
    [string[]]$HideMethods = @('hide', 'cloak'),
    [int]$SampleMs = 1500,
    [int]$LockMinutes = 10
)
$ErrorActionPreference = 'Stop'
if (-not $Root) { $Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..')) }
$bin = Join-Path $Root 'target\release'
$wiri = Join-Path $bin 'wiri.exe'
$ctl = Join-Path $bin 'wiri-ctl.exe'
$flip = Join-Path $bin 'examples\flip_probe.exe'
foreach ($need in @($wiri, $ctl, $flip)) { if (-not (Test-Path $need)) { throw "Missing build output: $need" } }
if (-not $Browser) {
    $key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\chrome.exe'
    $candidates = @(
        (Get-ItemProperty $key -ErrorAction SilentlyContinue).'(default)',
        "$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
        "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe",
        "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
    )
    $Browser = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
}
if (-not $Browser) { throw 'No Chromium browser found; pass -Browser <path to chrome.exe or msedge.exe>.' }
$page = [Uri]::new((Join-Path $Root 'scripts\live-fixtures\raf-probe.html')).AbsoluteUri
if (-not $Out) { $Out = Join-Path $Root ('.live\live-preview-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) }
$D = [IO.Path]::GetFullPath($Out)
New-Item -ItemType Directory -Force $D | Out-Null
$testRoaming = Join-Path $D 'profile\roaming'
$testLocal = Join-Path $D 'profile\local'
$browserProfile = Join-Path $D 'browser-profile'
New-Item -ItemType Directory -Force $testRoaming, $testLocal, $browserProfile | Out-Null
$cfg = Join-Path $testRoaming 'wiri\config.kdl'
New-Item -ItemType Directory -Force (Split-Path $cfg) | Out-Null

if (-not ('LivePreview' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class LivePreview {
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr GetProp(IntPtr h, string name);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int a, out int v, int size);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    public static string Title(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
    public static int Cloaked(IntPtr h) { int v; return DwmGetWindowAttribute(h, 14, out v, 4) == 0 ? v : -1; }
    public static IntPtr FindTitlePrefix(string prefix) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            if (Title(h).StartsWith(prefix, StringComparison.Ordinal)) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@
}

$liveLock = New-Object System.Threading.Mutex($false, 'Global\wiri-live-test')
$ownsLiveLock = $false
try { $ownsLiveLock = $liveLock.WaitOne([TimeSpan]::FromMinutes($LockMinutes)) }
catch [System.Threading.AbandonedMutexException] { $ownsLiveLock = $true }
if (-not $ownsLiveLock) { throw 'The live desktop is busy; this probe refuses to run beside another run.' }
# Restored on exit: a wiri started later from this shell must not inherit the test pipe.
$savedEnv = @{}
foreach ($name in 'WIRI_KEYBOARD_DRY_RUN', 'WIRI_CONFIG', 'NIRI_CONFIG', 'WIRI_PIPE') { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name) }
$env:WIRI_KEYBOARD_DRY_RUN = '1'
$env:WIRI_CONFIG = ''
$env:NIRI_CONFIG = ''
$env:WIRI_PIPE = '\\.\pipe\wiri_live_preview_' + $PID + '_' + [Guid]::NewGuid().ToString('N')
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
$steps = New-Object System.Collections.Generic.List[object]
$rows = New-Object System.Collections.Generic.List[object]

function Ctl([string]$name, [string[]]$ctlArgs) {
    $psi = New-Object Diagnostics.ProcessStartInfo $ctl
    $psi.Arguments = $ctlArgs -join ' '
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($psi)
    $out = $p.StandardOutput.ReadToEndAsync()
    if ($p.WaitForExit(5000)) { $rc = $p.ExitCode } else { try { $p.Kill() } catch { }; $rc = 'timeout' }
    $steps.Add([pscustomobject]@{ step = $name; args = ($ctlArgs -join ' '); rc = $rc })
    if ($out.Wait(2000)) { return $out.Result } else { return '' }
}
function Start-Wiri([string]$config, [string]$tag) {
    [IO.File]::WriteAllText($cfg, $config, (New-Object Text.UTF8Encoding($false)))
    $savedRoaming = $env:APPDATA; $savedLocal = $env:LOCALAPPDATA
    try {
        $env:APPDATA = $testRoaming; $env:LOCALAPPDATA = $testLocal
        $p = Start-Process -FilePath $wiri -ArgumentList '-v', '--no-startup-overlay' `
            -RedirectStandardError (Join-Path $D "wiri-$tag.stderr.log") `
            -RedirectStandardOutput (Join-Path $D "wiri-$tag.stdout.log") -PassThru
    } finally {
        $env:APPDATA = $savedRoaming; $env:LOCALAPPDATA = $savedLocal
    }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 20000 -and -not $p.HasExited) {
        try { if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:WIRI_PIPE) { break } } catch { break }
        Start-Sleep -Milliseconds 50
    }
    Start-Sleep -Seconds 2
    return $p
}
function Stop-Wiri($proc, [string]$tag) {
    $null = Ctl "$tag-quit" @('quit')
    $null = $proc.WaitForExit(10000)
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force }
    Start-Sleep -Milliseconds 800
}
function Wait-Window([scriptblock]$find, [int]$ms = 15000) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $ms) {
        $h = & $find
        if ($h -ne [IntPtr]::Zero) { return $h }
        Start-Sleep -Milliseconds 100
    }
    throw 'A fixture window did not appear.'
}
function Open-Flip([string]$tag, [switch]$Borderless) {
    $flipArgs = @($tag); if ($Borderless) { $flipArgs += '--borderless' }
    $p = Start-Process -FilePath $flip -ArgumentList $flipArgs -PassThru
    $h = Wait-Window { [LivePreview]::FindTitlePrefix("flip-probe $tag") }
    return [pscustomobject]@{ tag = $tag; kind = 'flip'; hwnd = $h; proc = $p }
}
function Open-Raf([string]$tag) {
    $browserArgs = @("--user-data-dir=`"$browserProfile`"", '--no-first-run', '--no-default-browser-check',
        '--new-window', "--app=$page#$tag")
    $null = Start-Process -FilePath $Browser -ArgumentList $browserArgs -PassThru
    $h = Wait-Window { [LivePreview]::FindTitlePrefix("raf-probe $tag ") }
    return [pscustomobject]@{ tag = $tag; kind = 'raf'; hwnd = $h; proc = $null }
}
function Counter($fixture) {
    if ($fixture.kind -eq 'flip') {
        return [pscustomobject]@{
            frames = [LivePreview]::GetProp($fixture.hwnd, 'FlipProbeFrames').ToInt64()
            occluded = [LivePreview]::GetProp($fixture.hwnd, 'FlipProbeOccluded').ToInt64()
            note = ''
        }
    }
    $title = [LivePreview]::Title($fixture.hwnd)
    $frames = if ($title -match ' f=(\d+)') { [int64]$Matches[1] } else { -1 }
    $vis = if ($title -match ' v=(\w+)') { $Matches[1] } else { '?' }
    return [pscustomobject]@{ frames = $frames; occluded = 0; note = "visibility=$vis" }
}
# Frames per second of every fixture over one window of $SampleMs, plus where it is.
function Sample([string]$method, [string]$phase, $fixtures) {
    $before = @{}
    foreach ($f in $fixtures) { $before[$f.tag] = Counter $f }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Milliseconds $SampleMs
    $seconds = $sw.Elapsed.TotalSeconds
    foreach ($f in $fixtures) {
        $after = Counter $f
        $r = New-Object LivePreview+RECT
        $null = [LivePreview]::GetWindowRect($f.hwnd, [ref]$r)
        $rect = '{0},{1} {2}x{3}' -f $r.L, $r.T, ($r.R - $r.L), ($r.B - $r.T)
        $rows.Add([pscustomobject]@{
            method = $method; phase = $phase; fixture = $f.tag; kind = $f.kind; workspace = $f.workspace
            fps = [Math]::Round(($after.frames - $before[$f.tag].frames) / $seconds, 1)
            occluded_presents = $after.occluded - $before[$f.tag].occluded
            visible = [LivePreview]::IsWindowVisible($f.hwnd); cloaked = [LivePreview]::Cloaked($f.hwnd)
            foreground = ([LivePreview]::GetForegroundWindow() -eq $f.hwnd)
            rect = $rect
            note = $after.note
        })
    }
}
function Shot([string]$name) {
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
    $bmp.Save((Join-Path $D "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
}
function Wait-Host([bool]$open, [int]$ms = 6000) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $ms) {
        $present = [LivePreview]::FindWindow('WiriThumbnailOverviewHost', $null) -ne [IntPtr]::Zero
        if ($present -eq $open) { return $true }
        Start-Sleep -Milliseconds 20
    }
    return $false
}
function Close-Fixtures($fixtures) {
    foreach ($f in $fixtures) {
        if ([LivePreview]::IsWindow($f.hwnd)) { $null = [LivePreview]::PostMessage($f.hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) }
    }
    Start-Sleep -Milliseconds 1500
    foreach ($f in $fixtures) { if ($f.proc -and -not $f.proc.HasExited) { Stop-Process -Id $f.proc.Id -Force } }
    # Only browser processes started on this probe's own profile.
    Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($browserProfile) } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force } catch { } }
}

$failures = New-Object 'System.Collections.Generic.List[string]'
try {
    if (@(Get-Process -Name wiri -ErrorAction SilentlyContinue).Count -ne 0) {
        throw 'A wiri daemon is already running; quit it first (this probe never stops a process it did not start).'
    }
    foreach ($method in $HideMethods) {
        $config = @"
input {
    mod-key "ctrl-alt"
}
layout {
    hide-method "$method"
    focus-ring { off; }
    border { off; }
}
window-rule {
    match title="^(flip|raf)-probe "
    default-column-width { proportion 0.8; }
}
"@
        $daemon = Start-Wiri $config $method
        $fixtures = @()
        try {
            # Workspace 1: three wide columns, so the first ends up parked off screen.
            $plan = @(
                @{ open = { Open-Flip 'ws1-flip' }; ws = 1 },
                @{ open = { Open-Raf 'ws1-raf-a' }; ws = 1 },
                @{ open = { Open-Raf 'ws1-raf-b' }; ws = 1 },
                @{ open = { Open-Flip 'ws2-flip' }; ws = 2 },
                @{ open = { Open-Raf 'ws2-raf' }; ws = 2 },
                @{ open = { Open-Flip 'ws3-game' -Borderless }; ws = 3 }
            )
            foreach ($item in $plan) {
                $f = & $item.open
                $f | Add-Member -NotePropertyName workspace -NotePropertyValue $item.ws
                $fixtures += $f
                Start-Sleep -Milliseconds 1200
                if ($item.ws -ne 1) {
                    $null = Ctl "$method-focus-$($f.tag)" @('focus-window', [string][int64]$f.hwnd)
                    Start-Sleep -Milliseconds 300
                    $null = Ctl "$method-move-$($f.tag)" @('move-window-to-workspace', [string]$item.ws)
                    Start-Sleep -Milliseconds 500
                }
            }
            $null = Ctl "$method-ws1" @('switch-workspace', '1')
            Start-Sleep -Milliseconds 600
            $null = Ctl "$method-focus-last" @('focus-window', [string][int64]$fixtures[2].hwnd)
            Start-Sleep -Seconds 2
            Sample $method 'before' $fixtures
            Shot "$method-before"

            $null = Ctl "$method-open" @('action', 'toggle-overview')
            if (-not (Wait-Host $true)) { $failures.Add("$method overview host never appeared") }
            Start-Sleep -Milliseconds 800
            Sample $method 'overview-early' $fixtures
            Shot "$method-overview"
            Start-Sleep -Seconds 2
            Sample $method 'overview-late' $fixtures

            $null = Ctl "$method-close" @('action', 'toggle-overview')
            $null = Wait-Host $false
            Start-Sleep -Seconds 1
            Sample $method 'after' $fixtures
            Shot "$method-after"

            # Gates. Live: every previewed fixture renders while the overview is open.
            # Restored: closing puts every window back exactly as it was (no cloak, no
            # staging position or visibility left behind).
            foreach ($f in $fixtures) {
                $phase = { param($name) $rows | Where-Object { $_.method -eq $method -and $_.phase -eq $name -and $_.fixture -eq $f.tag } }
                $before = & $phase 'before'; $late = & $phase 'overview-late'; $after = & $phase 'after'
                if ($late.fps -lt 20) { $failures.Add("$method live: $($f.tag) rendered $($late.fps) fps in the overview") }
                if ($after.rect -ne $before.rect) { $failures.Add("$method restored: $($f.tag) at $($after.rect), was $($before.rect)") }
                if ($after.visible -ne $before.visible) { $failures.Add("$method restored: $($f.tag) visible=$($after.visible), was $($before.visible)") }
                if ($after.cloaked -ne $before.cloaked) { $failures.Add("$method restored: $($f.tag) cloaked=$($after.cloaked), was $($before.cloaked)") }
            }
        } finally {
            Close-Fixtures $fixtures
            Stop-Wiri $daemon $method
        }
    }
} catch {
    $failures.Add("runner: $($_.Exception.Message)")
} finally {
    $rows | Export-Csv -Path (Join-Path $D 'samples.csv')
    $steps | Export-Csv -Path (Join-Path $D 'steps.csv')
    $rows | Format-Table method, phase, fixture, workspace, fps, occluded_presents, visible, cloaked, foreground, rect, note -AutoSize |
        Out-String -Width 220 | Tee-Object -FilePath (Join-Path $D 'samples.txt') | Write-Host
    Write-Host ('evidence: ' + $D)
    foreach ($name in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name]) }
    if ($ownsLiveLock) { $liveLock.ReleaseMutex() }
    $liveLock.Dispose()
}
foreach ($step in $steps) { if ([string]$step.rc -ne '0') { $failures.Add("step $($step.step) rc=$($step.rc)") } }
if ($failures.Count) { Write-Host ('PROBE FAILURES: ' + ($failures -join '; ')); exit 1 }
exit 0
