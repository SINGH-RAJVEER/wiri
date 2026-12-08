# Overview entry probe: does opening the overview flash a hidden window over the desktop?
#
# The overview shows the windows hidden on other workspaces (and a fullscreen window whose
# column is out of view) so their previews have something to mirror. Shown before the opaque
# overview host covers the monitor, such a window appears over the desktop for a moment; a
# fullscreen one fills the screen. This probe opens the overview with two such fixtures and
# records, polling continuously, when the host became visible and when each fixture did.
#
#   game     a borderless fullscreen window on workspace 2 (hidden while workspace 1 shows)
#   column   a window on workspace 1 made fullscreen by wiri, its column out of view
#
# Gate: neither fixture becomes visible before the host does.
#
# Owns the desktop: takes Global\wiri-live-test, refuses to run beside any wiri process, starts
# its own wiri with its own config and pipe, and closes everything it opened.
param(
    [string]$Out = '',
    [string]$Bin = '',
    [int]$Runs = 3,
    [int]$LockMinutes = 10
)
$ErrorActionPreference = 'Stop'
$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
if (-not $Bin) { $Bin = Join-Path $Root 'target\release' }
$wiri = Join-Path $Bin 'wiri.exe'
$ctl = Join-Path $Bin 'wiri-ctl.exe'
foreach ($need in @($wiri, $ctl)) { if (-not (Test-Path $need)) { throw "Missing build output: $need" } }
if (-not $Out) { $Out = Join-Path $Root ('.live\overview-entry-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) }
$D = [IO.Path]::GetFullPath($Out)
$testRoaming = Join-Path $D 'profile\roaming'
$testLocal = Join-Path $D 'profile\local'
$cfg = Join-Path $testRoaming 'wiri\config.kdl'
New-Item -ItemType Directory -Force (Split-Path $cfg), $testLocal | Out-Null

if (-not ('OverviewEntry' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
public static class OverviewEntry {
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int a, out int v, int size);
    public static string Title(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
    public static int Cloaked(IntPtr h) { int v; return DwmGetWindowAttribute(h, 14, out v, 4) == 0 ? v : -1; }
    public static bool Shown(IntPtr h) { return IsWindowVisible(h) && Cloaked(h) == 0; }
    public static IntPtr FindTitle(string title) {
        IntPtr found = IntPtr.Zero;
        // WinForms also owns an invisible window with the form's title.
        EnumWindows((h, l) => { if (IsWindowVisible(h) && Title(h) == title) { found = h; return false; } return true; }, IntPtr.Zero);
        return found;
    }
    // First time (ms since Start) the host and each watched window were shown; -1 = never.
    public static double HostMs, GameMs, ColumnMs;
    static Thread watcher;
    public static void Start(IntPtr game, IntPtr column, int timeoutMs) {
        HostMs = GameMs = ColumnMs = -1;
        bool gameWas = Shown(game), columnWas = Shown(column);
        var sw = Stopwatch.StartNew();
        watcher = new Thread(() => {
            while (sw.ElapsedMilliseconds < timeoutMs && (HostMs < 0 || GameMs < 0 || ColumnMs < 0)) {
                double now = sw.Elapsed.TotalMilliseconds;
                if (HostMs < 0) {
                    IntPtr host = FindWindow("WiriThumbnailOverviewHost", null);
                    if (host != IntPtr.Zero && IsWindowVisible(host)) HostMs = now;
                }
                if (GameMs < 0 && !gameWas && Shown(game)) GameMs = now;
                if (ColumnMs < 0 && !columnWas && Shown(column)) ColumnMs = now;
                Thread.SpinWait(200);
            }
        });
        watcher.IsBackground = true;
        watcher.Priority = ThreadPriority.Highest;
        watcher.Start();
    }
    public static void Join() { watcher.Join(); }
}
'@
}

$liveLock = New-Object System.Threading.Mutex($false, 'Global\wiri-live-test')
$ownsLiveLock = $false
try { $ownsLiveLock = $liveLock.WaitOne([TimeSpan]::FromMinutes($LockMinutes)) }
catch [System.Threading.AbandonedMutexException] { $ownsLiveLock = $true }
if (-not $ownsLiveLock) { throw 'The live desktop is busy; this probe refuses to run beside another run.' }
$savedEnv = @{}
foreach ($name in 'WIRI_KEYBOARD_DRY_RUN', 'WIRI_CONFIG', 'NIRI_CONFIG', 'WIRI_PIPE') { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name) }
$env:WIRI_KEYBOARD_DRY_RUN = '1'
$env:WIRI_CONFIG = ''
$env:NIRI_CONFIG = ''
$env:WIRI_PIPE = '\\.\pipe\wiri_overview_entry_' + $PID + '_' + [Guid]::NewGuid().ToString('N')
$rows = New-Object System.Collections.Generic.List[object]
$failures = New-Object 'System.Collections.Generic.List[string]'

function Ctl([string[]]$ctlArgs) {
    $p = Start-Process -FilePath $ctl -ArgumentList $ctlArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput (Join-Path $D 'ctl.stdout.log') -RedirectStandardError (Join-Path $D 'ctl.stderr.log')
    if (-not $p.WaitForExit(5000)) { try { $p.Kill() } catch { }; $failures.Add("wiri-ctl $($ctlArgs -join ' ') timed out") }
    elseif ($p.ExitCode -ne 0) { $failures.Add("wiri-ctl $($ctlArgs -join ' ') rc=$($p.ExitCode)") }
}
# A plain WinForms window in its own process; -Borderless covers the whole primary monitor.
function Open-Fixture([string]$title, [switch]$Borderless) {
    $script = @"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
`$f = New-Object Windows.Forms.Form
`$f.Text = '$title'
`$f.BackColor = [Drawing.Color]::FromArgb(230, 40, 40)
if ('$Borderless' -eq 'True') {
    `$f.FormBorderStyle = 'None'; `$f.StartPosition = 'Manual'
    `$f.Bounds = [Windows.Forms.Screen]::PrimaryScreen.Bounds
} else { `$f.Size = New-Object Drawing.Size 900, 700 }
[Windows.Forms.Application]::Run(`$f)
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    # No console, but not -WindowStyle Hidden: the form's first show would inherit SW_HIDE.
    $psi = New-Object Diagnostics.ProcessStartInfo 'powershell.exe'
    $psi.Arguments = "-NoProfile -EncodedCommand $encoded"
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $p = [Diagnostics.Process]::Start($psi)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 15000) {
        $h = [OverviewEntry]::FindTitle($title)
        if ($h -ne [IntPtr]::Zero) { return [pscustomobject]@{ title = $title; hwnd = $h; proc = $p } }
        Start-Sleep -Milliseconds 100
    }
    throw "Fixture '$title' did not appear."
}
function Wait-Host([bool]$open, [int]$ms = 6000) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $ms) {
        if (([OverviewEntry]::FindWindow('WiriThumbnailOverviewHost', $null) -ne [IntPtr]::Zero) -eq $open) { return $true }
        Start-Sleep -Milliseconds 20
    }
    return $false
}

$daemon = $null
$fixtures = @()
try {
    if (@(Get-Process -Name wiri -ErrorAction SilentlyContinue).Count -ne 0) {
        throw 'A wiri daemon is already running; quit it first (this probe never stops a process it did not start).'
    }
    $config = @"
layout {
    hide-method "hide"
    focus-ring { off; }
    border { off; }
}
"@
    [IO.File]::WriteAllText($cfg, $config, (New-Object Text.UTF8Encoding($false)))
    $savedRoaming = $env:APPDATA; $savedLocal = $env:LOCALAPPDATA
    try {
        $env:APPDATA = $testRoaming; $env:LOCALAPPDATA = $testLocal
        $daemon = Start-Process -FilePath $wiri -ArgumentList '-v', '--no-startup-overlay' -PassThru `
            -RedirectStandardError (Join-Path $D 'wiri.stderr.log') -RedirectStandardOutput (Join-Path $D 'wiri.stdout.log')
    } finally { $env:APPDATA = $savedRoaming; $env:LOCALAPPDATA = $savedLocal }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 20000 -and -not $daemon.HasExited) {
        if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:WIRI_PIPE) { break }
        Start-Sleep -Milliseconds 50
    }
    Start-Sleep -Seconds 2

    $game = Open-Fixture 'entry-probe game' -Borderless
    Start-Sleep -Milliseconds 1200
    Ctl @('focus-window', [string][int64]$game.hwnd); Start-Sleep -Milliseconds 300
    Ctl @('move-window-to-workspace', '2'); Start-Sleep -Milliseconds 600
    Ctl @('switch-workspace', '1'); Start-Sleep -Milliseconds 600
    $column = Open-Fixture 'entry-probe column'
    Start-Sleep -Milliseconds 1200
    Ctl @('focus-window', [string][int64]$column.hwnd); Start-Sleep -Milliseconds 300
    Ctl @('action', 'fullscreen-window'); Start-Sleep -Milliseconds 800
    $other = Open-Fixture 'entry-probe other'
    $fixtures = @($game, $column, $other)
    Start-Sleep -Milliseconds 1200
    Ctl @('focus-window', [string][int64]$other.hwnd); Start-Sleep -Seconds 2

    for ($run = 1; $run -le $Runs; $run++) {
        $state = { param($f) '{0}/{1}' -f [OverviewEntry]::IsWindowVisible($f.hwnd), [OverviewEntry]::Cloaked($f.hwnd) }
        $gameBefore = & $state $game; $columnBefore = & $state $column
        [OverviewEntry]::Start($game.hwnd, $column.hwnd, 3000)
        Ctl @('action', 'toggle-overview')
        [OverviewEntry]::Join()
        $rows.Add([pscustomobject]@{
            run = $run; host_ms = [Math]::Round([OverviewEntry]::HostMs, 2)
            game_ms = [Math]::Round([OverviewEntry]::GameMs, 2); column_ms = [Math]::Round([OverviewEntry]::ColumnMs, 2)
            game_before = $gameBefore; column_before = $columnBefore
        })
        foreach ($f in @(@{ n = 'game'; ms = [OverviewEntry]::GameMs }, @{ n = 'column'; ms = [OverviewEntry]::ColumnMs })) {
            if ($f.ms -ge 0 -and ([OverviewEntry]::HostMs -lt 0 -or $f.ms -lt [OverviewEntry]::HostMs)) {
                $failures.Add("run ${run}: $($f.n) shown at $([Math]::Round($f.ms, 2)) ms, before the host ($([Math]::Round([OverviewEntry]::HostMs, 2)) ms)")
            }
        }
        Start-Sleep -Milliseconds 1500
        Ctl @('action', 'toggle-overview')
        $null = Wait-Host $false
        Ctl @('focus-window', [string][int64]$other.hwnd)
        Start-Sleep -Seconds 2
    }
} catch {
    $failures.Add("runner: $($_.Exception.Message)")
} finally {
    foreach ($f in $fixtures) {
        if ([OverviewEntry]::IsWindow($f.hwnd)) { $null = [OverviewEntry]::PostMessage($f.hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) }
    }
    Start-Sleep -Milliseconds 1000
    foreach ($f in $fixtures) { if (-not $f.proc.HasExited) { Stop-Process -Id $f.proc.Id -Force } }
    if ($daemon -and -not $daemon.HasExited) {
        Ctl @('quit')
        if (-not $daemon.WaitForExit(10000)) { Stop-Process -Id $daemon.Id -Force }
    }
    $rows | Export-Csv -Path (Join-Path $D 'entry.csv')
    $rows | Format-Table -AutoSize | Out-String -Width 200 | Tee-Object -FilePath (Join-Path $D 'entry.txt') | Write-Host
    Write-Host ('evidence: ' + $D)
    foreach ($name in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name]) }
    if ($ownsLiveLock) { $liveLock.ReleaseMutex() }
    $liveLock.Dispose()
}
if ($failures.Count) { Write-Host ('PROBE FAILURES: ' + ($failures -join '; ')); exit 1 }
exit 0
